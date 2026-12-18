//! One snapshot for Quick Settings and Waybar. Only the Rust Waybar child
//! stays alive, blocked on D-Bus between changes.
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    path::Path,
};
use zbus::{
    MatchRule,
    blocking::{Connection, MessageIterator},
    message::Type,
    zvariant::{OwnedObjectPath, OwnedValue},
};

const UPOWER: &str = "org.freedesktop.UPower";
const DISPLAY: &str = "/org/freedesktop/UPower/devices/DisplayDevice";
type Properties = HashMap<String, OwnedValue>;

fn properties(bus: &Connection, path: &str) -> zbus::Result<Properties> {
    bus.call_method(
        Some(UPOWER),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "GetAll",
        &("org.freedesktop.UPower.Device",),
    )?
    .body()
    .deserialize()
}

// DisplayDevice usually omits design energy and cycles. Query only system
// batteries, never a mouse or headset, for the detailed popup.
fn physical_battery(bus: &Connection) -> Option<Properties> {
    let paths: Vec<OwnedObjectPath> = bus
        .call_method(
            Some(UPOWER),
            "/org/freedesktop/UPower",
            Some(UPOWER),
            "EnumerateDevices",
            &(),
        )
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    paths
        .iter()
        .filter(|p| p.as_str().contains("/battery_"))
        .filter_map(|path| properties(bus, path.as_str()).ok())
        .find(|props| {
            ["PowerSupply", "IsPresent"].iter().all(|key| {
                props
                    .get(*key)
                    .is_some_and(|v| bool::try_from(v) == Ok(true))
            })
        })
}

fn changes(bus: &Connection) -> zbus::Result<MessageIterator> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(UPOWER)?
        .path_namespace("/org/freedesktop/UPower")?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .build();
    MessageIterator::for_match_rule(rule, bus, Some(32))
}

#[derive(Default)]
struct Supply {
    online: Option<bool>,
    battery: HashMap<String, String>,
}

fn supplies(root: &Path) -> Supply {
    let mut result = Supply::default();
    let Ok(entries) = fs::read_dir(root) else {
        return result;
    };
    for entry in entries.flatten() {
        let Ok(source) = fs::read_to_string(entry.path().join("uevent")) else {
            continue;
        };
        let fields: HashMap<_, _> = source
            .lines()
            .filter_map(|line| line.strip_prefix("POWER_SUPPLY_")?.split_once('='))
            .collect();
        if fields.get("SCOPE") == Some(&"Device") {
            continue;
        }
        if fields.get("TYPE") == Some(&"Battery") {
            if fields.get("PRESENT") != Some(&"0") && result.battery.is_empty() {
                result.battery = fields
                    .into_iter()
                    .map(|(k, v)| (k.into(), v.into()))
                    .collect();
            }
        } else if let Some(value) = fields.get("ONLINE") {
            result.online = Some(result.online == Some(true) || *value == "1");
        }
    }
    result
}

// UPower DeviceState 4 and 5 cover fully charged and pending charge
// (including a charge threshold). Never infer AC from percentage alone.
fn state(status: &str, upower: u32, online: Option<bool>) -> &'static str {
    match status {
        "Charging" => "Charging",
        "Discharging" => "Discharging",
        "Full" | "Not charging" if online != Some(false) => "Plugged in",
        _ => match upower {
            1 => "Charging",
            2 | 3 => "Discharging",
            4 | 5 if online != Some(false) => "Plugged in",
            _ if online == Some(true) => "Plugged in",
            _ => "Discharging",
        },
    }
}

#[derive(Default, serde::Serialize)]
struct Reading {
    status: &'static str,
    percent: Option<f64>,
    health: Option<f64>,
    watts: Option<f64>,
    cycles: Option<u32>,
    seconds: Option<f64>,
}

fn snapshot(supply: &Supply, device: &Properties) -> Reading {
    let fields = &supply.battery;
    let present = device.get("IsPresent").and_then(|v| bool::try_from(v).ok());
    if fields.is_empty() && present != Some(true) {
        return Reading {
            status: "No battery",
            ..Reading::default()
        };
    }
    let number = |key: &str| {
        fields
            .get(key)?
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
    };
    let metric = |key: &str| {
        f64::try_from(device.get(key)?)
            .ok()
            .filter(|n| n.is_finite())
    };
    let status = state(
        fields.get("STATUS").map_or("", String::as_str),
        device
            .get("State")
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or_default(),
        supply.online,
    );
    let ratio = |now: Option<f64>, full: Option<f64>| Some(100. * now? / full.filter(|n| *n > 0.)?);
    let percent = metric("Percentage")
        .or_else(|| number("CAPACITY"))
        .or_else(|| ratio(number("ENERGY_NOW"), number("ENERGY_FULL")))
        .or_else(|| ratio(number("CHARGE_NOW"), number("CHARGE_FULL")))
        .map(|v| v.clamp(0., 100.));
    let health = ratio(number("ENERGY_FULL"), number("ENERGY_FULL_DESIGN"))
        .or_else(|| ratio(number("CHARGE_FULL"), number("CHARGE_FULL_DESIGN")))
        .or_else(|| ratio(metric("EnergyFull"), metric("EnergyFullDesign")));
    let watts = number("POWER_NOW")
        .map(|p| p / 1e6)
        .or_else(|| Some(number("CURRENT_NOW")? * number("VOLTAGE_NOW")? / 1e12))
        .map(f64::abs)
        .or_else(|| metric("EnergyRate").filter(|n| *n > 0.));
    let cycles = fields
        .get("CYCLE_COUNT")
        .and_then(|s| s.parse::<u32>().ok())
        .or_else(|| u32::try_from(i32::try_from(device.get("ChargeCycles")?).ok()?).ok());
    let charging = status == "Charging";
    let time_key = if charging {
        "TimeToFull"
    } else {
        "TimeToEmpty"
    };
    let estimate = |now: Option<f64>, full: Option<f64>, rate: Option<f64>| {
        let left = if charging { full? - now? } else { now? };
        Some(3600. * left / rate.filter(|n| *n != 0.)?.abs())
    };
    let seconds = device
        .get(time_key)
        .and_then(|v| i64::try_from(v).ok())
        .filter(|t| *t > 0)
        .map(|t| t as f64)
        .or_else(|| {
            estimate(
                number("ENERGY_NOW"),
                number("ENERGY_FULL"),
                watts.map(|w| w * 1e6),
            )
        })
        .or_else(|| {
            estimate(
                number("CHARGE_NOW"),
                number("CHARGE_FULL"),
                number("CURRENT_NOW"),
            )
        })
        .or_else(|| estimate(metric("Energy"), metric("EnergyFull"), watts))
        .filter(|t| *t > 0. && status != "Plugged in");
    Reading {
        status,
        percent,
        health,
        watts,
        cycles,
        seconds,
    }
}

fn waybar(data: &Reading) -> Value {
    let status = data.status;
    let percent = data.percent;
    let (icon, class) = match status {
        "Charging" => ("󰂄", "charging"),
        "Discharging" => match percent.unwrap_or(100.) as u8 {
            0..=10 => ("󰁺", "critical"),
            11..=20 => ("󰁻", "warning"),
            21..=40 => ("󰁽", "discharging"),
            41..=60 => ("󰁿", "discharging"),
            61..=80 => ("󰂁", "discharging"),
            _ => ("󰁹", "discharging"),
        },
        _ => ("󰚥", "plugged"),
    };
    let tooltip = percent.map_or_else(
        || "Quick Settings".into(),
        |p| format!("{status} · {p:.0}%"),
    );
    json!({"text":icon, "class":class, "tooltip":tooltip})
}

pub fn run(stream: bool) -> io::Result<()> {
    let bus = Connection::system().ok();
    // Subscribe before taking the first reading to avoid missing a transition.
    let mut events = bus
        .as_ref()
        .filter(|_| stream)
        .and_then(|b| changes(b).ok());
    let mut previous = None;
    let mut out = io::stdout().lock();
    loop {
        let device = bus.as_ref().and_then(|b| properties(b, DISPLAY).ok());
        let supply = supplies(Path::new("/sys/class/power_supply"));
        let physical = bus
            .as_ref()
            .filter(|_| !stream && device.is_some())
            .and_then(physical_battery);
        let data = snapshot(
            &supply,
            physical
                .as_ref()
                .or(device.as_ref())
                .unwrap_or(&Properties::new()),
        );
        if !stream {
            return writeln!(out, "{}", serde_json::to_string(&data)?);
        }
        let icon = waybar(&data);
        if previous.as_ref() != Some(&icon) {
            writeln!(out, "{icon}")?;
            out.flush()?;
            previous = Some(icon);
        }
        // On bus/service failure Waybar's relaxed restart interval retries sysfs.
        if device.is_none() || !matches!(events.as_mut().and_then(Iterator::next), Some(Ok(_))) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_distinguishes_charging_conservation_and_discharge() {
        for (status, code, online, expected) in [
            ("Discharging", 2, false, "discharging"),
            ("Charging", 1, true, "charging"),
            ("Full", 4, true, "plugged"),
            ("Not charging", 2, true, "plugged"),
            ("", 5, true, "plugged"),
            ("Unknown", 0, true, "plugged"),
            ("", 1, true, "charging"),
            ("Full", 4, false, "discharging"),
        ] {
            let data = Reading {
                status: state(status, code, Some(online)),
                percent: Some(73.),
                ..Reading::default()
            };
            let item = waybar(&data);
            assert_eq!(item.get("class").and_then(Value::as_str), Some(expected));
            assert_eq!(
                item.get("text")
                    .and_then(Value::as_str)
                    .map(|t| t.chars().count()),
                Some(1)
            );
        }
    }

    #[test]
    fn energy_and_charge_units_produce_the_same_estimate() {
        for fields in [
            [
                ("ENERGY_NOW", "18000000"),
                ("ENERGY_FULL", "36000000"),
                ("ENERGY_FULL_DESIGN", "40000000"),
                ("POWER_NOW", "9000000"),
            ],
            [
                ("CHARGE_NOW", "1500000"),
                ("CHARGE_FULL", "3000000"),
                ("CHARGE_FULL_DESIGN", "3333333"),
                ("CURRENT_NOW", "750000"),
            ],
        ] {
            let mut s = Supply::default();
            for (k, v) in fields.into_iter().chain([
                ("VOLTAGE_NOW", "12000000"),
                ("STATUS", "Discharging"),
                ("CYCLE_COUNT", "12"),
            ]) {
                s.battery.insert(k.into(), v.into());
            }
            let reading = snapshot(&s, &Properties::new());
            assert_eq!(reading.percent, Some(50.));
            assert_eq!(reading.watts, Some(9.));
            assert_eq!(reading.seconds, Some(7200.));
            assert_eq!(reading.cycles, Some(12));
            assert_eq!(reading.health.map(f64::round), Some(90.));
        }
    }

    #[test]
    fn desktop_and_missing_metrics_do_not_invent_values() {
        let s = Supply::default();
        assert_eq!(snapshot(&s, &Properties::new()).status, "No battery");
        let mut props = Properties::from([
            ("IsPresent".into(), true.into()),
            ("State".into(), 1_u32.into()),
            ("ChargeCycles".into(), (-1_i32).into()),
            ("EnergyFullDesign".into(), 0_f64.into()),
            ("EnergyFull".into(), 42_f64.into()),
            ("TimeToFull".into(), 300_i64.into()),
        ]);
        let data = snapshot(&s, &props);
        assert_eq!(data.status, "Charging");
        assert_eq!(data.seconds, Some(300.));
        assert_eq!(
            (data.health, data.watts, data.cycles, data.percent),
            (None, None, None, None)
        );
        props.insert("EnergyFullDesign".into(), 50_f64.into());
        assert_eq!(snapshot(&s, &props).health, Some(84.));
    }
}
