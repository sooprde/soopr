//! Session activation and BlueZ connection events. No render timer or polling.
use crate::state::State;
use smithay::reexports::calloop::channel::{Event, Sender, channel};
use std::{collections::HashMap, process::Command, thread};
use zbus::{
    MatchRule,
    blocking::{Connection, MessageIterator},
    message::Type,
    zvariant::OwnedValue,
};

fn device_address(path: &str) -> Option<String> {
    let address = path.rsplit_once("/dev_")?.1;
    let valid = address
        .split('_')
        .all(|octet| octet.len() == 2 && octet.bytes().all(|b| b.is_ascii_hexdigit()));
    (valid && address.len() == 17).then(|| address.replace('_', ":"))
}

fn monitor(tx: Sender<Option<String>>) -> zbus::Result<()> {
    let conn = Connection::system()?;
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender("org.bluez")?
        .interface("org.freedesktop.DBus.Properties")?
        .member("PropertiesChanged")?
        .add_arg("org.bluez.Device1")?
        .build();
    let signals = MessageIterator::for_match_rule(rule, &conn, Some(32))?;
    for msg in signals {
        let msg = msg?;
        let Ok((_, changes, _)) = msg
            .body()
            .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
        else {
            continue;
        };
        if changes
            .get("Connected")
            .and_then(|v| bool::try_from(v).ok())
            == Some(true)
            && let Some(address) = msg.header().path().and_then(|p| device_address(p.as_str()))
            && tx.send(Some(address)).is_err()
        {
            break;
        }
    }
    Ok(())
}

pub fn autostart(state: &mut State) {
    for argv in &state.core.config.autostart.commands.clone() {
        state.spawn_command(argv);
    }
}

/// The real display name is only known once ListeningSocketSource has bound.
/// Defer desktop clients until activation completes, keeping calloop responsive.
pub fn start(state: &mut State, launcher: String) -> Result<(), String> {
    let mut command = Command::new("sh");
    command.args([&launcher, "--session-ready"]);
    state.apply_session_env(&mut command);
    let (tx, rx) = channel();
    state
        .core
        .loop_handle
        .insert_source(rx, move |event, (), state| match event {
            Event::Msg(None) => {
                state.spawn_command(&["sh".into(), launcher.clone(), "--session".into()]);
                autostart(state);
            }
            Event::Msg(Some(mac)) => {
                state.spawn_command(&["sh".into(), launcher.clone(), "--bluetooth".into(), mac])
            }
            Event::Closed => (),
        })
        .map_err(|e| e.to_string())?;
    thread::Builder::new()
        .name("soopr-bluez".into())
        .spawn(move || {
            if !command.status().is_ok_and(|s| s.success()) {
                tracing::warn!("Could not publish desktop audio environment");
            }
            if tx.send(None).is_ok()
                && let Err(err) = monitor(tx)
            {
                tracing::warn!(%err, "Bluetooth connection monitor unavailable");
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn bluez_device_paths_only() {
        assert_eq!(
            super::device_address("/org/bluez/hci1/dev_00_A1_22_B3_44_C5").as_deref(),
            Some("00:A1:22:B3:44:C5")
        );
        assert_eq!(
            super::device_address("/org/bluez/hci0/dev_00_A1_22_B3_44_C5/sep1"),
            None
        );
        assert_eq!(
            super::device_address("/org/bluez/hci0/dev_00_A1_22_B3_44_XX"),
            None
        );
    }
}
