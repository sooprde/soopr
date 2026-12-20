//! Probe the active renderer once. Keep user animation settings intact across switches.
use crate::{backend::Backend, state::State};
use smithay::backend::renderer::gles::{GlesRenderer, ffi};
use soopr_config::{SooprConfig, schema::AnimationsConfig};
use soopr_ipc::PerformanceStatus;
use std::{
    ffi::CStr,
    fs,
    process::{Command, Stdio},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Tier {
    PowerSaver,
    #[default]
    Balanced,
    Performance,
    Ultra,
}

impl Tier {
    fn name(self) -> &'static str {
        match self {
            Self::PowerSaver => "power_saver",
            Self::Balanced => "balanced",
            Self::Performance => "performance",
            Self::Ultra => "ultra",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        [
            Self::PowerSaver,
            Self::Balanced,
            Self::Performance,
            Self::Ultra,
        ]
        .into_iter()
        .find(|tier| tier.name() == value)
    }

    fn settings(self) -> (u8, u8, &'static str) {
        match self {
            Self::PowerSaver => (1, 4, "power-saver"),
            Self::Balanced => (3, 4, "balanced"),
            Self::Performance => (4, 2, "performance"),
            Self::Ultra => (5, 1, "performance"),
        }
    }
}

fn classify(cpu: &str, renderer: &str) -> Tier {
    let cpu = cpu.to_ascii_lowercase();
    let gpu = renderer.to_ascii_lowercase();
    let has = |tokens: &[&str]| tokens.iter().any(|t| gpu.contains(t));
    if has(&[
        "llvmpipe",
        "softpipe",
        "swrast",
        "software rasterizer",
        "swiftshader",
        "lavapipe",
    ]) || ["celeron", "pentium", "atom"]
        .iter()
        .any(|t| cpu.contains(t))
    {
        Tier::PowerSaver
    } else if has(&[
        "780m",
        "880m",
        "890m",
        "radeon rx",
        "rtx",
        "1002:15bf",
        "1002:1900",
    ]) {
        Tier::Ultra
    } else if has(&["intel"])
        && has(&[
            "uhd",
            "hd graphics",
            "gen9",
            "gen 9",
            "skylake",
            "kabylake",
            "broadwell",
        ])
    {
        Tier::Balanced
    } else if cpu.contains("ryzen 7") || cpu.contains("ryzen 9") {
        Tier::Ultra
    } else if has(&[
        "radeon",
        "nvidia",
        "gtx",
        "iris",
        "intel arc",
        "1002:",
        "10de:",
    ]) || cpu.contains("ryzen")
    {
        Tier::Performance
    } else {
        Tier::Balanced
    }
}

fn gl_renderer(renderer: &mut GlesRenderer) -> Option<String> {
    renderer
        .with_context(|gl| {
            // SAFETY: Smithay makes the context current. The non-null GL string is
            // NUL terminated and copied before the context is released.
            let ptr = unsafe { gl.GetString(ffi::RENDERER) };
            (!ptr.is_null()).then(|| {
                unsafe { CStr::from_ptr(ptr.cast()) }
                    .to_string_lossy()
                    .into_owned()
            })
        })
        .ok()
        .flatten()
        .filter(|s| !s.is_empty())
}

fn drm_renderer() -> Option<String> {
    fs::read_dir("/sys/class/drm")
        .ok()?
        .flatten()
        .find_map(|entry| {
            entry
                .file_name()
                .to_str()?
                .strip_prefix("card")?
                .parse::<u32>()
                .ok()?;
            let read = |name| {
                fs::read_to_string(entry.path().join("device").join(name))
                    .ok()
                    .map(|value| value.trim().trim_start_matches("0x").to_owned())
            };
            Some(format!("DRM PCI {}:{}", read("vendor")?, read("device")?))
        })
}

#[derive(Default)]
pub struct Performance {
    cpu: String,
    gpu: String,
    detected: Tier,
    effective: Tier,
    pub factor: u8,
    original: AnimationsConfig,
    pass_limit: u8,
}

impl Performance {
    pub fn detect(backend: &mut Backend) -> Self {
        let cpu = fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|info| {
                info.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    matches!(k.trim(), "model name" | "Hardware" | "Processor")
                        .then(|| v.trim().to_owned())
                })
            })
            .unwrap_or_default();
        let gpu = match backend {
            Backend::Winit(wb) => gl_renderer(wb.graphics.renderer()),
            Backend::Tty(tty) => tty
                .gpus
                .single_renderer(&tty.render_gpu)
                .ok()
                .and_then(|mut r| gl_renderer(r.as_mut())),
            #[cfg(test)]
            Backend::Headless => None,
        }
        .or_else(drm_renderer)
        .unwrap_or_default();
        let detected = classify(&cpu, &gpu);
        tracing::info!(%cpu, %gpu, tier = detected.name(), "Detected hardware tier");
        Self {
            cpu,
            gpu,
            detected,
            ..Self::default()
        }
    }

    pub fn configure(&mut self, config: &mut Arc<SooprConfig>) {
        self.original = config.animations.clone();
        self.pass_limit = config.decoration.blur.passes;
        let cfg = Arc::make_mut(config);
        if self.cpu.is_empty() && self.gpu.is_empty() {
            self.detected = Tier::parse(&cfg.performance.detected_tier).unwrap_or_default();
        }
        if Tier::parse(&cfg.performance.profile).is_none() {
            cfg.performance.profile = "auto".into();
        }
        self.apply(cfg);
    }

    fn apply(&mut self, cfg: &mut SooprConfig) {
        cfg.performance.detected_tier = self.detected.name().into();
        self.effective = Tier::parse(&cfg.performance.profile).unwrap_or(self.detected);
        let (passes, factor, _) = self.effective.settings();
        self.factor = match self.effective {
            // Always keep the low-power path at quarter resolution.
            Tier::PowerSaver => 4,
            _ => cfg.performance.blur_downsample_factor.unwrap_or(factor),
        };
        cfg.decoration.blur.passes = passes.min(self.pass_limit);
        let a = &mut cfg.animations;
        a.clone_from(&self.original);
        for track in [
            &mut a.window_open,
            &mut a.window_close,
            &mut a.window_move,
            &mut a.workspace,
            &mut a.fade,
        ] {
            match self.effective {
                Tier::PowerSaver => track.duration_ms = track.duration_ms.min(80),
                Tier::Performance => track.duration_ms = track.duration_ms.saturating_mul(3) / 4,
                Tier::Balanced | Tier::Ultra => {}
            }
        }
        if self.effective == Tier::PowerSaver {
            a.workspace.duration_ms = 0;
            a.window_move.duration_ms = 0;
        }
    }

    pub fn power_saver(&self) -> bool {
        self.effective == Tier::PowerSaver
    }

    pub fn liquid_level(&self, cfg: &SooprConfig) -> soopr_config::schema::LiquidLevel {
        use soopr_config::schema::LiquidLevel;
        let cap = match self.effective {
            Tier::PowerSaver => LiquidLevel::Off,
            Tier::Balanced => LiquidLevel::Subtle,
            Tier::Performance | Tier::Ultra => LiquidLevel::Full,
        };
        cfg.dock.liquid_fluid_level.min(cap)
    }

    pub fn status(&self, cfg: &SooprConfig) -> PerformanceStatus {
        PerformanceStatus {
            profile: cfg.performance.profile.clone(),
            effective_profile: self.effective.name().into(),
            detected_tier: self.detected.name().into(),
            cpu_model: self.cpu.clone(),
            gpu_renderer: self.gpu.clone(),
            blur_passes: if cfg.decoration.blur.enabled {
                cfg.decoration.blur.passes
            } else {
                0
            },
            blur_scale: self.factor,
        }
    }
}

impl State {
    pub fn set_profile(&mut self, profile: String, persist: bool) -> Result<(), String> {
        if profile != "auto" && Tier::parse(&profile).is_none() {
            return Err("unknown performance profile".into());
        }
        if persist {
            self.persist_settings(&[("performance.profile", &format!("'{profile}'"))])?;
        }
        if self.core.config.performance.profile == profile {
            return Ok(());
        }
        let cfg = Arc::make_mut(&mut self.core.config);
        cfg.performance.profile = profile;
        self.core.performance.apply(cfg);
        for rt in self.core.outputs.values_mut() {
            rt.blur_state.invalidate_profile();
            if cfg.animations.workspace.duration_ms == 0 {
                rt.workspace_anim = None;
            }
        }
        self.sync_layout_and_focus();

        // Nested sessions must not change the host laptop's power policy.
        if matches!(self.backend, Backend::Tty(_)) {
            let (_, _, hint) = self.core.performance.effective.settings();
            let mut cmd = Command::new("powerprofilesctl");
            cmd.args(["set", hint])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::xwayland::reset_child_signal_mask(&mut cmd);
            if let Ok(child) = cmd.spawn() {
                self.core.spawned_children.push(child);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn software_and_entry_level_cpus_take_priority() {
        assert_eq!(classify("Ryzen 9", "llvmpipe (LLVM 20)"), Tier::PowerSaver);
        for cpu in ["Intel(R) Celeron(R) N4020", "Pentium", "Atom x5"] {
            assert_eq!(classify(cpu, "Mesa Intel UHD 600"), Tier::PowerSaver);
        }
        assert_eq!(classify("Core i5", "Intel UHD Graphics"), Tier::Balanced);
        assert_eq!(classify("", ""), Tier::Balanced);
    }

    #[test]
    fn fast_gpus_and_ryzen() {
        for renderer in ["AMD Radeon 780M", "GeForce RTX 4060", "Radeon RX 7900 XT"] {
            assert_eq!(classify("", renderer), Tier::Ultra);
        }
        assert_eq!(classify("Ryzen 7 7840U", ""), Tier::Ultra);
        assert_eq!(classify("Ryzen 5", "Radeon Graphics"), Tier::Performance);
        assert_eq!(classify("", "GeForce GTX 1650"), Tier::Performance);
    }

    #[test]
    fn live_changes_restore_configured_timings() {
        let mut perf = Performance {
            gpu: "AMD Radeon 780M".into(),
            detected: Tier::Ultra,
            ..Performance::default()
        };
        let mut cfg = Arc::new(SooprConfig::default());
        let original = cfg.animations.clone();
        perf.configure(&mut cfg);
        for (name, passes, scale) in [
            ("power_saver", 1, 4),
            ("balanced", 3, 4),
            ("performance", 4, 2),
            ("auto", 5, 1),
        ] {
            let c = Arc::make_mut(&mut cfg);
            c.performance.profile = name.into();
            perf.apply(c);
            assert_eq!((c.decoration.blur.passes, perf.factor), (passes, scale));
        }
        assert_eq!(cfg.animations, original);
    }
}
