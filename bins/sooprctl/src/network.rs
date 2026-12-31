//! Event-driven NetworkManager and standalone iwd monitor. SSID probes
//! only read existing associations and never initiate a Wi-Fi scan.
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    path::Path,
    process::Command,
};
use zbus::{
    MatchRule,
    blocking::{Connection, MessageIterator},
    message::Type,
    zvariant::{OwnedObjectPath, OwnedValue},
};

const NM_BUS: &str = "org.freedesktop.NetworkManager";
const NM_ROOT: &str = "/org/freedesktop/NetworkManager";
type Properties = HashMap<String, OwnedValue>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NetState {
    Ethernet,
    Wifi,
    Hotspot,
    Connecting,
    Disconnected,
    Disabled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NetworkReading {
    pub state: NetState,
    pub name: Option<String>,
    pub strength: Option<u8>,
    pub wifi_enabled: bool,
}

#[derive(Debug, Clone)]
struct ActiveEntry {
    path: String,
    id: String,
    conn_type: String,
    state: u32,
    ssid: Option<String>,
    strength: Option<u8>,
    is_ap: bool,
}

fn get_all(bus: &Connection, path: &str, iface: &str) -> zbus::Result<Properties> {
    bus.call_method(
        Some(NM_BUS),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "GetAll",
        &(iface,),
    )?
    .body()
    .deserialize()
}

fn prop_str(props: &Properties, key: &str) -> Option<String> {
    let val = props.get(key)?;
    <&str>::try_from(val)
        .ok()
        .map(str::to_owned)
        .or_else(|| String::try_from(val.clone()).ok())
}

fn prop_u32(props: &Properties, key: &str) -> Option<u32> {
    u32::try_from(props.get(key)?).ok()
}

fn prop_u8(props: &Properties, key: &str) -> Option<u8> {
    u8::try_from(props.get(key)?).ok()
}

fn prop_bool(props: &Properties, key: &str) -> Option<bool> {
    bool::try_from(props.get(key)?).ok()
}

fn prop_path(props: &Properties, key: &str) -> Option<String> {
    let val = props.get(key)?;
    OwnedObjectPath::try_from(val.clone())
        .ok()
        .map(|p| p.to_string())
        .or_else(|| prop_str(props, key))
}

fn prop_paths(props: &Properties, key: &str) -> Vec<String> {
    let Some(val) = props.get(key) else {
        return Vec::new();
    };
    Vec::<OwnedObjectPath>::try_from(val.clone())
        .map(|v| v.into_iter().map(|p| p.to_string()).collect())
        .unwrap_or_default()
}

fn prop_bytes(props: &Properties, key: &str) -> Option<Vec<u8>> {
    let val = props.get(key)?;
    Vec::<u8>::try_from(val.clone()).ok()
}

fn changes() -> zbus::Result<MessageIterator> {
    // Keep the signal queue separate from the connection used for GetAll.
    let bus = Connection::system()?;
    let proxy = zbus::blocking::fdo::DBusProxy::new(&bus)?;
    let events = MessageIterator::from(&bus);
    for (service, path) in [(NM_BUS, NM_ROOT), ("net.connman.iwd", "/net/connman/iwd")] {
        proxy.add_match_rule(
            MatchRule::builder()
                .msg_type(Type::Signal)
                .sender(service)?
                .path_namespace(path)?
                .interface("org.freedesktop.DBus.Properties")?
                .member("PropertiesChanged")?
                .build(),
        )?;
    }
    Ok(events)
}

// Ignore scan bookkeeping and statistics. They can arrive in large
// bursts without any association or signal-strength change.
fn affects_connectivity(msg: &zbus::Message) -> bool {
    if !msg
        .header()
        .member()
        .is_some_and(|m| m.as_str() == "PropertiesChanged")
    {
        return false;
    }
    let Ok((_, changes, invalidated)) = msg
        .body()
        .deserialize::<(String, Properties, Vec<String>)>()
    else {
        return false;
    };
    changes.keys().chain(&invalidated).any(|name| {
        matches!(
            name.as_str(),
            "ActiveConnections"
                | "PrimaryConnection"
                | "State"
                | "SpecificObject"
                | "ActiveAccessPoint"
                | "ConnectedNetwork"
                | "Ssid"
                | "Strength"
                | "WirelessEnabled"
                | "WirelessHardwareEnabled"
                | "Powered"
                | "Carrier"
                | "Ip4Config"
                | "Ip6Config"
        )
    })
}

fn evaluate_entries(
    wifi_enabled: bool,
    primary_path: Option<&str>,
    entries: &[ActiveEntry],
) -> NetworkReading {
    // 1. Active Wi-Fi Hotspot (`NM_802_11_MODE_AP == 3` or profile `Hotspot`).
    if let Some(ap) = entries
        .iter()
        .find(|e| e.state == 2 && e.conn_type == "802-11-wireless" && e.is_ap)
    {
        return NetworkReading {
            state: NetState::Hotspot,
            name: ap.ssid.clone().or_else(|| Some(ap.id.clone())),
            strength: None,
            wifi_enabled,
        };
    }

    // Prefer NetworkManager's `PrimaryConnection` when activated, otherwise scan activated links.
    let primary = primary_path
        .filter(|p| !p.is_empty() && *p != "/")
        .and_then(|p| entries.iter().find(|e| e.path == p && e.state == 2));

    if let Some(eth) = primary
        .filter(|e| e.conn_type == "802-3-ethernet")
        .or_else(|| {
            entries
                .iter()
                .find(|e| e.state == 2 && e.conn_type == "802-3-ethernet")
        })
    {
        return NetworkReading {
            state: NetState::Ethernet,
            name: (!eth.id.is_empty()).then(|| eth.id.clone()),
            strength: None,
            wifi_enabled,
        };
    }

    if let Some(wifi) = primary
        .filter(|e| e.conn_type == "802-11-wireless")
        .or_else(|| {
            entries
                .iter()
                .find(|e| e.state == 2 && e.conn_type == "802-11-wireless")
        })
    {
        let label = wifi
            .ssid
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| (!wifi.id.is_empty()).then(|| wifi.id.clone()));
        return NetworkReading {
            state: NetState::Wifi,
            name: label,
            strength: wifi.strength,
            wifi_enabled,
        };
    }

    if let Some(activating) = entries.iter().find(|e| {
        e.state == 1 && matches!(e.conn_type.as_str(), "802-11-wireless" | "802-3-ethernet")
    }) {
        return NetworkReading {
            state: NetState::Connecting,
            name: (!activating.id.is_empty()).then(|| activating.id.clone()),
            strength: None,
            wifi_enabled,
        };
    }

    NetworkReading {
        state: if wifi_enabled {
            NetState::Disconnected
        } else {
            NetState::Disabled
        },
        name: None,
        strength: None,
        wifi_enabled,
    }
}

fn query_nm(bus: &Connection) -> Option<NetworkReading> {
    let nm = get_all(bus, NM_ROOT, NM_BUS).ok()?;
    let wifi_hw = prop_bool(&nm, "WirelessHardwareEnabled").unwrap_or(true);
    let wifi_sw = prop_bool(&nm, "WirelessEnabled").unwrap_or(true);
    let wifi_enabled = wifi_hw && wifi_sw;
    let primary_path = prop_path(&nm, "PrimaryConnection");
    let active_paths = prop_paths(&nm, "ActiveConnections");

    let mut entries = Vec::with_capacity(active_paths.len());
    for path in active_paths {
        if path.is_empty() || path == "/" {
            continue;
        }
        let Ok(ac) = get_all(
            bus,
            &path,
            "org.freedesktop.NetworkManager.Connection.Active",
        ) else {
            continue;
        };
        let id = prop_str(&ac, "Id").unwrap_or_default();
        let conn_type = prop_str(&ac, "Type").unwrap_or_default();
        let state = prop_u32(&ac, "State").unwrap_or(0);
        let mut ssid = None;
        let mut strength = None;
        let mut is_ap = id.eq_ignore_ascii_case("hotspot");

        if conn_type == "802-11-wireless"
            && let Some(spec) = prop_path(&ac, "SpecificObject")
            && !spec.is_empty()
            && spec != "/"
            && let Ok(ap) = get_all(bus, &spec, "org.freedesktop.NetworkManager.AccessPoint")
        {
            if let Some(raw) = prop_bytes(&ap, "Ssid") {
                let decoded = String::from_utf8_lossy(&raw).trim().to_owned();
                if !decoded.is_empty() {
                    ssid = Some(decoded);
                }
            }
            strength = prop_u8(&ap, "Strength");
            // `NM_802_11_MODE_AP == 3`
            if prop_u32(&ap, "Mode") == Some(3) {
                is_ap = true;
            }
        }

        entries.push(ActiveEntry {
            path,
            id,
            conn_type,
            state,
            ssid,
            strength,
            is_ap,
        });
    }

    Some(evaluate_entries(
        wifi_enabled,
        primary_path.as_deref(),
        &entries,
    ))
}

fn ssid(value: &str) -> Option<String> {
    let name = value.trim();
    (!name.is_empty() && name != "--" && !name.chars().any(char::is_control))
        .then(|| name.to_owned())
}

fn nmcli_ssid(text: &str) -> Option<String> {
    // Only two fields requested. A colon inside the final field is data.
    text.lines().find_map(|line| {
        let (active, raw) = line.split_once(':')?;
        if !matches!(active.trim(), "yes" | "*") {
            return None;
        }
        let mut name = String::new();
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' && matches!(chars.peek(), Some(':' | '\\')) {
                name.push(chars.next()?);
            } else {
                name.push(c);
            }
        }
        ssid(&name)
    })
}

fn iwctl_ssid(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let mut plain = String::new();
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.next_if_eq(&'[').is_some() {
                chars.find(|ch| ('@'..='~').contains(ch));
            } else {
                plain.push(c);
            }
        }
        let value = plain.trim_start().strip_prefix("Connected network")?;
        ssid(value.strip_prefix(char::is_whitespace)?)
    })
}

fn iw_ssid(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| ssid(line.trim_start().strip_prefix("SSID:")?))
}

fn probe(args: &[&str]) -> Option<String> {
    // iwctl can otherwise wait indefinitely for a missing daemon.
    let out = Command::new("timeout")
        .args(["-k", "1s", "2s"])
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn active_ssid(
    devices: &[String],
    mut run: impl FnMut(&[&str]) -> Option<String>,
) -> Option<String> {
    run(&[
        "nmcli",
        "-t",
        "-f",
        "ACTIVE,SSID",
        "device",
        "wifi",
        "list",
        "--rescan",
        "no",
    ])
    .as_deref()
    .and_then(nmcli_ssid)
    .or_else(|| {
        devices.iter().find_map(|dev| {
            run(&["iwctl", "station", dev, "show"])
                .as_deref()
                .and_then(iwctl_ssid)
        })
    })
    .or_else(|| {
        devices.iter().find_map(|dev| {
            run(&["iw", "dev", dev, "link"])
                .as_deref()
                .and_then(iw_ssid)
        })
    })
}

fn resolve(
    nm: Option<NetworkReading>,
    net_root: &Path,
    run: impl FnMut(&[&str]) -> Option<String>,
) -> NetworkReading {
    if let Some(reading) = &nm
        && (matches!(reading.state, NetState::Hotspot | NetState::Ethernet)
            || (reading.state == NetState::Wifi
                && reading.name.is_some()
                && reading.strength.is_some()))
    {
        return reading.clone();
    }
    let mut devices = Vec::new();
    let mut wireless = None;
    let mut wired = None;
    for entry in fs::read_dir(net_root).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if ["lo", "veth", "docker", "br-", "virbr", "tun", "tap", "wg"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        let path = entry.path();
        let wifi = path.join("wireless").is_dir()
            || path.join("phy80211").exists()
            || name.starts_with("wl");
        let up = fs::read_to_string(path.join("carrier")).is_ok_and(|s| s.trim() == "1")
            || fs::read_to_string(path.join("operstate")).is_ok_and(|s| s.trim() == "up");
        if wifi {
            if up {
                wireless = Some(name.clone());
            }
            devices.push(name);
        } else if up {
            wired = Some(name);
        }
    }
    let wifi_enabled = !devices.is_empty();
    if let Some(name) = wired
        && nm.is_none()
    {
        return NetworkReading {
            state: NetState::Ethernet,
            name: Some(name),
            strength: None,
            wifi_enabled,
        };
    }
    let name = active_ssid(&devices, run);
    if name.is_some() || wireless.is_some() {
        let wifi = nm.filter(|r| r.state == NetState::Wifi);
        return NetworkReading {
            state: NetState::Wifi,
            strength: wifi.as_ref().and_then(|r| r.strength),
            name: name.or_else(|| wifi.and_then(|r| r.name)).or(wireless),
            wifi_enabled: true,
        };
    }
    nm.unwrap_or(NetworkReading {
        state: NetState::Disconnected,
        name: None,
        strength: None,
        wifi_enabled,
    })
}

fn wifi_icon(strength: Option<u8>) -> &'static str {
    match strength.unwrap_or(75) {
        0..=20 => "󰤯",
        21..=40 => "󰤟",
        41..=60 => "󰤢",
        61..=80 => "󰤥",
        _ => "󰤨",
    }
}

#[must_use]
pub fn waybar(reading: &NetworkReading) -> Value {
    let (icon, class, tooltip) = match reading.state {
        NetState::Hotspot => (
            "󰀃",
            "hotspot",
            reading.name.as_deref().map_or_else(
                || String::from("Hotspot active"),
                |n| format!("Hotspot · {n}"),
            ),
        ),
        NetState::Ethernet => (
            "󰈀",
            "ethernet",
            reading
                .name
                .as_deref()
                .map_or_else(|| String::from("Ethernet"), |n| format!("Ethernet · {n}")),
        ),
        NetState::Wifi => {
            let ssid = reading.name.as_deref().unwrap_or("Wi-Fi");
            let tip = match reading.strength {
                Some(pct) => format!("{ssid} · {pct}%"),
                None => ssid.to_owned(),
            };
            (wifi_icon(reading.strength), "wifi", tip)
        }
        NetState::Connecting => (
            "󰤩",
            "connecting",
            reading.name.as_deref().map_or_else(
                || String::from("Connecting…"),
                |n| format!("Connecting · {n}"),
            ),
        ),
        NetState::Disconnected => ("󰤯", "disconnected", String::from("Wi-Fi · Disconnected")),
        NetState::Disabled => ("󰤭", "disabled", String::from("Wi-Fi Off")),
    };
    json!({
        "text": icon,
        "class": class,
        "tooltip": tooltip,
    })
}

pub fn run(stream: bool) -> io::Result<()> {
    let bus = Connection::system().ok();
    let mut events = stream.then(changes).and_then(Result::ok);
    let mut previous = None;
    let mut out = io::stdout().lock();
    loop {
        let nm_reading = bus.as_ref().and_then(query_nm);
        let reading = resolve(nm_reading, Path::new("/sys/class/net"), probe);
        if !stream {
            return writeln!(out, "{}", serde_json::to_string(&reading)?);
        }
        let payload = waybar(&reading);
        if previous.as_ref() != Some(&payload) {
            writeln!(out, "{payload}")?;
            out.flush()?;
            previous = Some(payload);
        }
        loop {
            let Some(Ok(msg)) = events.as_mut().and_then(Iterator::next) else {
                return Ok(());
            };
            if affects_connectivity(&msg) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_wifi_ethernet_and_hotspot_resolve_without_interface_assumptions() {
        let wifi_iwd = ActiveEntry {
            path: "/org/freedesktop/NetworkManager/ActiveConnection/3".into(),
            id: "Example Lab - 5G".into(),
            conn_type: "802-11-wireless".into(),
            state: 2,
            // Simulate transient iwd SpecificObject "/" where SSID falls back cleanly to profile Id.
            ssid: None,
            strength: Some(68),
            is_ap: false,
        };
        let r_wifi = evaluate_entries(true, Some(&wifi_iwd.path), std::slice::from_ref(&wifi_iwd));
        assert_eq!(r_wifi.state, NetState::Wifi);
        assert_eq!(r_wifi.name.as_deref(), Some("Example Lab - 5G"));
        let wb_wifi = waybar(&r_wifi);
        assert_eq!(wb_wifi.get("class").and_then(Value::as_str), Some("wifi"));
        assert_eq!(wb_wifi.get("text").and_then(Value::as_str), Some("󰤥"));
        assert_eq!(
            wb_wifi.get("tooltip").and_then(Value::as_str),
            Some("Example Lab - 5G · 68%")
        );

        let eth = ActiveEntry {
            path: "/org/freedesktop/NetworkManager/ActiveConnection/1".into(),
            id: "Wired connection 1".into(),
            conn_type: "802-3-ethernet".into(),
            state: 2,
            ssid: None,
            strength: None,
            is_ap: false,
        };
        let r_eth = evaluate_entries(true, Some(&eth.path), &[wifi_iwd.clone(), eth.clone()]);
        assert_eq!(r_eth.state, NetState::Ethernet);
        assert_eq!(
            waybar(&r_eth).get("class").and_then(Value::as_str),
            Some("ethernet")
        );

        let hotspot = ActiveEntry {
            path: "/org/freedesktop/NetworkManager/ActiveConnection/9".into(),
            id: "Hotspot".into(),
            conn_type: "802-11-wireless".into(),
            state: 2,
            ssid: Some("soopr-arch".into()),
            strength: None,
            is_ap: true,
        };
        let eth_path = eth.path.clone();
        let r_ap = evaluate_entries(true, Some(&eth_path), &[eth, hotspot]);
        assert_eq!(r_ap.state, NetState::Hotspot);
        assert_eq!(
            waybar(&r_ap).get("tooltip").and_then(Value::as_str),
            Some("Hotspot · soopr-arch")
        );

        let r_off = evaluate_entries(false, None, &[]);
        assert_eq!(r_off.state, NetState::Disabled);
        assert_eq!(
            waybar(&r_off).get("class").and_then(Value::as_str),
            Some("disabled")
        );
    }

    #[test]
    fn active_ssid_parsers_keep_spaces_and_escaped_punctuation() {
        assert_eq!(
            nmcli_ssid("no:Guest\nyes:Café\\: Lab\\\\5G").as_deref(),
            Some("Café: Lab\\5G")
        );
        assert_eq!(nmcli_ssid("*:Home").as_deref(), Some("Home"));
        assert_eq!(nmcli_ssid("no:Other\nyes:--\nyes:"), None);
        assert_eq!(iwctl_ssid(" State   connected\n  \x1b[1;32mConnected network\x1b[0m   Office Wi-Fi\x1b[0m   \n").as_deref(), Some("Office Wi-Fi"));
        assert_eq!(iwctl_ssid("State disconnected\nConnected networks 2"), None);
        assert_eq!(
            iw_ssid("Connected to 00:aa\n\tSSID: Lab: Guest\n\tsignal: -53 dBm").as_deref(),
            Some("Lab: Guest")
        );
        assert_eq!(iw_ssid("Not connected.\n BSSID: example"), None);
    }

    #[test]
    fn waybar_reads_cached_associations_only() {
        let reading = NetworkReading {
            state: NetState::Wifi,
            name: Some("Home".into()),
            strength: Some(80),
            wifi_enabled: true,
        };
        let mut probes = 0;
        let resolved = resolve(Some(reading.clone()), Path::new("/sys/class/net"), |_| {
            probes += 1;
            None
        });
        assert_eq!(resolved, reading);
        assert_eq!(probes, 0);
        for _ in 0..3 {
            active_ssid(&["wlan0".into()], |args| {
                assert!(matches!(
                    args,
                    [
                        "nmcli",
                        "-t",
                        "-f",
                        "ACTIVE,SSID",
                        "device",
                        "wifi",
                        "list",
                        "--rescan",
                        "no"
                    ] | ["iwctl", "station", "wlan0", "show"]
                        | ["iw", "dev", "wlan0", "link"]
                ));
                probes += 1;
                None
            });
        }
        assert_eq!(probes, 9);
    }

    #[test]
    fn unmanaged_station_overrides_stale_nm_in_priority_order() -> io::Result<()> {
        let root = std::env::temp_dir().join(format!("soopr-iwd-{}", std::process::id()));
        let dev = root.join("radio2");
        fs::create_dir_all(dev.join("phy80211"))?;
        for (expected, count) in [("NM", 1), ("iwd", 2), ("iw", 3)] {
            let mut calls = 0;
            let reading = resolve(Some(evaluate_entries(true, None, &[])), &root, |args| {
                calls += 1;
                match args {
                    ["nmcli", .., "--rescan", "no"] if count == 1 => Some("yes:NM".into()),
                    ["iwctl", "station", "radio2", "show"] if count == 2 => {
                        Some("Connected network   iwd".into())
                    }
                    ["iw", "dev", "radio2", "link"] => Some("SSID: iw".into()),
                    _ => None,
                }
            });
            assert_eq!(calls, count);
            assert_eq!(reading.state, NetState::Wifi);
            assert_eq!(reading.name.as_deref(), Some(expected));
            assert_eq!(
                waybar(&reading).get("tooltip").and_then(Value::as_str),
                Some(expected)
            );
        }
        let offline = resolve(Some(evaluate_entries(true, None, &[])), &root, |_| None);
        assert_eq!(offline.state, NetState::Disconnected);
        fs::write(dev.join("carrier"), "1\n")?;
        let connected = resolve(Some(evaluate_entries(false, None, &[])), &root, |_| None);
        assert_eq!(connected.state, NetState::Wifi);
        assert!(connected.wifi_enabled);
        fs::remove_dir_all(root)
    }

    #[test]
    fn sysfs_fallback_detects_up_ethernet_and_wireless_links()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("soopr-net-sysfs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("lo"))?;
        fs::write(root.join("lo/operstate"), "unknown\n")?;
        fs::create_dir_all(root.join("wlp4s0/wireless"))?;
        fs::write(root.join("wlp4s0/operstate"), "up\n")?;

        let reading = resolve(None, &root, |_| None);
        assert_eq!(reading.state, NetState::Wifi);
        assert_eq!(reading.name.as_deref(), Some("wlp4s0"));

        fs::create_dir_all(root.join("enp3s0"))?;
        fs::write(root.join("enp3s0/operstate"), "up\n")?;
        let eth_reading = resolve(None, &root, |_| None);
        assert_eq!(eth_reading.state, NetState::Ethernet);
        assert_eq!(eth_reading.name.as_deref(), Some("enp3s0"));

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
