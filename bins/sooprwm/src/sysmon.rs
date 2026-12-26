//! One calloop timer owns the counter baselines. Only the history is shared
//! with IPC. Sampling never queues damage, frame callbacks or change events.
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use smithay::reexports::calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use soopr_ipc::SysmonSample;

use crate::state::State;

const CAPACITY: usize = 300;
const INTERVAL: Duration = Duration::from_secs(1);
// Bound per-core storage on large hosts. The aggregate covers every CPU.
const MAX_CPUS: usize = 96;
const MAX_DEVICES: usize = 32;
const READ_BUFFER: usize = 4096;

pub struct History(VecDeque<SysmonSample>);

impl Default for History {
    fn default() -> Self {
        Self(VecDeque::with_capacity(CAPACITY))
    }
}

impl History {
    fn push(&mut self, sample: SysmonSample) {
        if self.0.len() == CAPACITY {
            self.0.pop_front();
        }
        self.0.push_back(sample);
    }

    pub fn latest(&self) -> Option<&SysmonSample> {
        self.0.back()
    }

    pub fn snapshot(&self) -> Vec<SysmonSample> {
        self.0.iter().cloned().collect()
    }
}

pub fn start(handle: &LoopHandle<'static, State>) -> Result<(), String> {
    let mut sampler = Sampler::default();
    // Prime cumulative counters without reporting since-boot totals as rates.
    let mut last = Instant::now();
    sampler.sample(INTERVAL);
    handle
        .insert_source(
            Timer::from_duration(INTERVAL),
            move |deadline, (), state| {
                let now = Instant::now();
                state
                    .core
                    .sysmon
                    .push(sampler.sample(now.duration_since(last)));
                // Reuse this tick only while the pointer owns the logo. No
                // polling Waybar command, additional timer or output damage.
                if let Some(id) = &state.core.logo_hover {
                    use smithay::reexports::wayland_server::Resource;
                    if !state.is_session_locked()
                        && state.pointer_focus_surface().is_some_and(|s| s.id() == *id)
                    {
                        state.refresh_logo();
                    } else {
                        state.core.logo_hover = None;
                    }
                }
                last = now;
                // Don't replay missed ticks after a stall.
                let next = deadline + INTERVAL;
                TimeoutAction::ToInstant(if next > now { next } else { now + INTERVAL })
            },
        )
        .map_err(|err| format!("failed to install system telemetry timer: {err}"))?;
    Ok(())
}

#[derive(Default)]
struct Sampler {
    cpu: Cpu,
    disks: Flow,
    network: Flow,
    sensors: Sensors,
}

fn proc_file(path: &str) -> Option<BufReader<File>> {
    Some(BufReader::with_capacity(
        READ_BUFFER,
        File::open(path).ok()?,
    ))
}

impl Sampler {
    fn sample(&mut self, elapsed: Duration) -> SysmonSample {
        let mut sample = SysmonSample {
            timestamp_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            ..Default::default()
        };
        if let Some(stat) = proc_file("/proc/stat") {
            self.cpu.update(stat, &mut sample);
        }
        if let Some(mem) = proc_file("/proc/meminfo") {
            memory(mem, &mut sample);
        }
        if let Some(stats) = proc_file("/proc/diskstats") {
            (
                sample.disk_read_bytes_per_sec,
                sample.disk_write_bytes_per_sec,
            ) = self.disks.rates(stats, elapsed, |line| {
                let (name, read, written) = disk_counters(line)?;
                // /sys/block only lists whole drives. Requiring a device
                // excludes virtual copies such as dm, loop and zram.
                Path::new("/sys/block")
                    .join(name)
                    .join("device")
                    .exists()
                    .then_some((name, read, written))
            });
        }
        if let Some(net) = proc_file("/proc/net/dev") {
            (sample.net_rx_bytes_per_sec, sample.net_tx_bytes_per_sec) =
                self.network.rates(net, elapsed, network_counters);
        }
        self.sensors.read(&mut sample);
        sample
    }
}

#[derive(Clone, Copy, Default)]
struct Ticks {
    total: u64,
    idle: u64,
}

impl Ticks {
    fn update(&mut self, current: Self) -> u8 {
        let old = std::mem::replace(self, current);
        let total = current.total.saturating_sub(old.total);
        if old.total == 0 || total == 0 {
            return 0;
        }
        let idle = current.idle.saturating_sub(old.idle);
        (100. * total.saturating_sub(idle) as f64 / total as f64).round() as u8
    }
}

struct Cpu {
    all: Ticks,
    cores: [Ticks; MAX_CPUS],
}

impl Default for Cpu {
    fn default() -> Self {
        Self {
            all: Ticks::default(),
            cores: [Ticks::default(); MAX_CPUS],
        }
    }
}

impl Cpu {
    fn update(&mut self, mut stat: impl BufRead, sample: &mut SysmonSample) {
        let mut usage = [0; MAX_CPUS];
        let mut count = 0;
        let mut line = String::with_capacity(128);
        // Stop before the potentially very long interrupt counters.
        while stat.fill_buf().is_ok_and(|buf| buf.first() == Some(&b'c')) {
            line.clear();
            if stat.read_line(&mut line).is_err() {
                break;
            }
            let mut fields = line.split_ascii_whitespace();
            let Some(id) = fields.next().and_then(|name| name.strip_prefix("cpu")) else {
                break;
            };
            let mut ticks = Ticks::default();
            // guest and guest_nice are included in user and nice.
            for (index, value) in fields.take(8).enumerate() {
                let n = value.parse::<u64>().unwrap_or_default();
                ticks.total = ticks.total.saturating_add(n);
                if matches!(index, 3 | 4) {
                    ticks.idle = ticks.idle.saturating_add(n);
                }
            }
            if id.is_empty() {
                sample.cpu_percent = self.all.update(ticks);
            } else if let Ok(index) = id.parse::<usize>()
                && let Some(core) = self.cores.get_mut(index)
                && let Some(percent) = usage.get_mut(index)
            {
                *percent = core.update(ticks);
                count = index + 1;
            }
        }
        sample.per_core_percent = usage.get(..count).unwrap_or_default().into();
    }
}

fn memory(mem: impl BufRead, sample: &mut SysmonSample) {
    let (mut total, mut available, mut free, mut cached, mut swap_free) = (0, None, 0, 0_u64, 0);
    for line in mem.lines().map_while(Result::ok) {
        let mut fields = line.split_ascii_whitespace();
        let (Some(key), Some(kib)) = (
            fields.next(),
            fields.next().and_then(|v| v.parse::<u64>().ok()),
        ) else {
            continue;
        };
        let bytes = kib.saturating_mul(1024);
        match key {
            "MemTotal:" => total = bytes,
            "MemAvailable:" => available = Some(bytes),
            "MemFree:" => free = bytes,
            "Cached:" | "Buffers:" | "SReclaimable:" => cached = cached.saturating_add(bytes),
            "Shmem:" => cached = cached.saturating_sub(bytes),
            "SwapTotal:" => sample.swap_total_bytes = bytes,
            "SwapFree:" => swap_free = bytes,
            _ => {}
        }
    }
    // Same non-overlapping breakdown as soopr-monitor.
    let available = available
        .unwrap_or_else(|| free.saturating_add(cached))
        .min(total);
    sample.ram_used_bytes = total - available;
    sample.ram_free_bytes = free.min(available);
    sample.ram_cached_bytes = available - sample.ram_free_bytes;
    sample.swap_used_bytes = sample.swap_total_bytes.saturating_sub(swap_free);
}

fn disk_counters(line: &str) -> Option<(&str, u64, u64)> {
    let mut fields = line.split_ascii_whitespace();
    let name = fields.nth(2)?;
    let read = fields.nth(2)?.parse::<u64>().ok()?;
    let written = fields.nth(3)?.parse::<u64>().ok()?;
    Some((name, read.saturating_mul(512), written.saturating_mul(512)))
}

fn network_counters(line: &str) -> Option<(&str, u64, u64)> {
    let (name, data) = line.split_once(':')?;
    let name = name.trim();
    let mut fields = data.split_ascii_whitespace();
    let rx = fields.next()?.parse().ok()?;
    let tx = fields.nth(7)?.parse().ok()?;
    (name != "lo").then_some((name, rx, tx))
}

#[derive(Default)]
struct Flow(Vec<(String, u64, u64)>);

impl Flow {
    fn rates(
        &mut self,
        input: impl BufRead,
        elapsed: Duration,
        parse: impl Fn(&str) -> Option<(&str, u64, u64)>,
    ) -> (u64, u64) {
        let mut next = Vec::with_capacity(self.0.len());
        let (mut received, mut sent) = (0_u64, 0_u64);
        for line in input.lines().map_while(Result::ok) {
            let Some((name, rx, tx)) = parse(&line) else {
                continue;
            };
            // A new device or a reset must not produce a spike.
            if let Some((_, old_rx, old_tx)) = self.0.iter().find(|(dev, ..)| dev == name) {
                received = received.saturating_add(rx.saturating_sub(*old_rx));
                sent = sent.saturating_add(tx.saturating_sub(*old_tx));
            }
            next.push((name.to_owned(), rx, tx));
            if next.len() == MAX_DEVICES {
                break;
            }
        }
        self.0 = next;
        let seconds = elapsed.as_secs_f64();
        (
            (received as f64 / seconds).round() as u64,
            (sent as f64 / seconds).round() as u64,
        )
    }
}

struct Sensors {
    cpu_temp: Option<PathBuf>,
    gpu: Option<PathBuf>,
    gpu_temp: Option<PathBuf>,
}

fn directories(root: impl AsRef<Path>) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
}

fn value<T: std::str::FromStr>(path: impl AsRef<Path>) -> Option<T> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn temperature(path: &Path) -> Option<f32> {
    let raw: i32 = value(path)?;
    (-40_000..=150_000)
        .contains(&raw)
        .then_some(raw as f32 / 1000.)
}

impl Default for Sensors {
    fn default() -> Self {
        let cpu_temp = directories("/sys/class/hwmon")
            .find_map(|path| {
                let name = fs::read_to_string(path.join("name")).ok()?;
                matches!(
                    name.trim(),
                    "k10temp" | "zenpower" | "coretemp" | "cpu_thermal"
                )
                .then(|| path.join("temp1_input"))
            })
            .or_else(|| {
                directories("/sys/class/thermal").find_map(|path| {
                    let name = fs::read_to_string(path.join("type")).ok()?;
                    matches!(name.trim(), "x86_pkg_temp" | "cpu-thermal" | "soc_thermal")
                        .then(|| path.join("temp"))
                })
            });
        let gpu = directories("/sys/class/drm")
            .filter(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix("card")?.parse::<u32>().ok())
                    .is_some()
            })
            .map(|path| path.join("device"))
            .max_by_key(|path| {
                (
                    path.join("gpu_busy_percent").exists(),
                    path.join("mem_info_vram_total").exists(),
                    path.join("hwmon").exists(),
                )
            });
        let gpu_temp = gpu.as_ref().and_then(|dev| {
            directories(dev.join("hwmon"))
                .map(|path| path.join("temp1_input"))
                .find(|path| path.exists())
        });
        Self {
            cpu_temp,
            gpu,
            gpu_temp,
        }
    }
}

impl Sensors {
    fn read(&self, sample: &mut SysmonSample) {
        sample.cpu_temp_c = self.cpu_temp.as_deref().and_then(temperature);
        sample.cpu_freq_mhz = value::<u32>("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq")
            .map(|khz| khz / 1000);
        if let Some(dev) = &self.gpu {
            // Avoid waking a runtime-suspended discrete card just to poll it.
            if fs::read_to_string(dev.join("power/runtime_status"))
                .is_ok_and(|s| s.trim() == "suspended")
            {
                return;
            }
            sample.gpu_busy_percent =
                value::<u8>(dev.join("gpu_busy_percent")).filter(|v| *v <= 100);
            sample.gpu_vram_used_bytes = value(dev.join("mem_info_vram_used"));
            sample.gpu_vram_total_bytes = value(dev.join("mem_info_vram_total"));
            sample.gpu_temp_c = self.gpu_temp.as_deref().and_then(temperature);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soopr_ipc::{Reply, Response, encode_ndjson_line};

    #[test]
    fn sampler_storage_fits_the_background_budget() {
        // Allow for allocation headers/alignment per core slice, all three
        // device lists (previous disk + network, next), paths and line scratch.
        let ring = CAPACITY * (size_of::<SysmonSample>() + MAX_CPUS + 16);
        let devices = 3 * MAX_DEVICES * (size_of::<(String, u64, u64)>() + 32 + 16);
        let bytes =
            size_of::<History>() + size_of::<Sampler>() + ring + devices + READ_BUFFER + 2048;
        assert!(
            bytes < 100_000,
            "estimated background storage {bytes} bytes"
        );
    }

    #[test]
    fn history_rolls_over_in_time_order_and_round_trips() -> Result<(), serde_json::Error> {
        let mut history = History::default();
        assert_eq!(serde_json::to_string(&history.snapshot())?, "[]");
        for timestamp_ms in 1..=605 {
            history.push(SysmonSample {
                timestamp_ms,
                cpu_percent: 50,
                per_core_percent: [25, 75].into(),
                disk_read_bytes_per_sec: 5_000_000_000,
                ..Default::default()
            });
        }
        assert_eq!(history.0.capacity(), CAPACITY);
        let samples = history.snapshot();
        assert_eq!(samples.len(), CAPACITY);
        assert!(samples.iter().map(|s| s.timestamp_ms).eq(306..=605));
        let reply: Reply = Ok(Response::SysmonHistory(samples));
        let line = encode_ndjson_line(&reply)?;
        assert_eq!(serde_json::from_slice::<Reply>(&line)?, reply);
        let data: serde_json::Value = serde_json::from_slice(&line)?;
        let first = data.pointer("/Ok/data/0");
        assert_eq!(
            first.and_then(|s| s.get("per_core_percent")),
            Some(&serde_json::json!([25, 75]))
        );
        assert!(
            first
                .and_then(|s| s.get("gpu_busy_percent"))
                .is_some_and(serde_json::Value::is_null)
        );
        Ok(())
    }

    #[test]
    fn cpu_ignores_guest_and_counts_iowait_as_idle() {
        let mut cpu = Cpu::default();
        let mut point = SysmonSample::default();
        cpu.update(
            "cpu 10 0 0 10 0\ncpu0 5 0 0 5 0\ncpu1 5 0 0 5 0\nintr 0".as_bytes(),
            &mut point,
        );
        cpu.update(
            "cpu 20 0 0 18 2 0 0 0 9 1\ncpu0 7 0 0 11 2\ncpu1 13 0 0 7 0\nintr 0".as_bytes(),
            &mut point,
        );
        assert_eq!(point.cpu_percent, 50);
        assert_eq!(point.per_core_percent.as_ref(), &[20, 80]);
    }

    #[test]
    fn memory_and_device_rates_use_bytes_and_elapsed_time() {
        let mut point = SysmonSample::default();
        memory(
            "MemTotal: 20 kB\nMemFree: 3 kB\nMemAvailable: 7 kB\nSwapTotal: 8 kB\nSwapFree: 6 kB"
                .as_bytes(),
            &mut point,
        );
        assert_eq!(
            (
                point.ram_used_bytes,
                point.ram_cached_bytes,
                point.ram_free_bytes
            ),
            (13 * 1024, 4 * 1024, 3 * 1024)
        );
        assert_eq!(
            (point.swap_used_bytes, point.swap_total_bytes),
            (2048, 8192)
        );
        let mut flow = Flow::default();
        let dt = Duration::from_secs(2);
        assert_eq!(
            flow.rates("8 0 sda 1 2 10 4 5 6 20".as_bytes(), dt, disk_counters),
            (0, 0)
        );
        assert_eq!(
            flow.rates("8 0 sda 1 2 14 4 5 6 28".as_bytes(), dt, disk_counters),
            (1024, 2048)
        );
        assert_eq!(network_counters("lo: 32 1 2 3 4 5 6 7 32"), None);
        assert_eq!(
            flow.rates(
                " wlan0: 100 1 2 3 4 5 6 7 20".as_bytes(),
                dt,
                network_counters
            ),
            (0, 0)
        );
        assert_eq!(
            flow.rates(
                " wlan0: 200 1 2 3 4 5 6 7 40".as_bytes(),
                dt,
                network_counters
            ),
            (50, 10)
        );
        assert_eq!(
            flow.rates(" wlan0: 1 1 2 3 4 5 6 7 2".as_bytes(), dt, network_counters),
            (0, 0)
        );
    }
}
