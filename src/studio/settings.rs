//! What the settings dialog edits.
//!
//! Each setting is saved in config.json (the HTTP password in credentials.env)
//! and can be pinned for one run by a start option or an environment variable.
//! That then wins, and the dialog says so. The device settings are read by
//! every command (`device::Config`), so `funkuino sync` talks to the box set up
//! here.

use anyhow::{bail, ensure, Result};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::device::{clean_host, Device, DEFAULT_HOST, DEFAULT_REMOTE_ROOT};
use crate::paths;

pub const DEFAULT_PORT: u16 = 8800;
pub const PASSWORD_KEY: &str = "ESPUINO_HTTP_PASSWORD";

pub struct Setting {
    pub key: &'static str,
    /// Pins it for one run.
    pub env: Option<&'static str>,
    default: fn() -> Value,
}

pub const SETTINGS: &[Setting] = &[
    Setting { key: "remote_root", env: Some("ESPUINO_REMOTE_ROOT"), default: || DEFAULT_REMOTE_ROOT.into() },
    Setting { key: "http_user", env: Some("ESPUINO_HTTP_USER"), default: || "".into() },
    Setting { key: "http_password", env: Some(PASSWORD_KEY), default: || "".into() },
    Setting { key: "cards_enabled", env: None, default: || true.into() },
    Setting { key: "agent_enabled", env: None, default: || true.into() },
    Setting { key: "port", env: None, default: || DEFAULT_PORT.into() },
    Setting { key: "open_browser", env: None, default: || true.into() },
];

impl Setting {
    /// About the box, so a change means reconnecting.
    pub fn is_device(&self) -> bool {
        self.env.is_some()
    }

    /// The saved value or the default. A value of the wrong type, in a file
    /// edited by hand, counts as not set.
    pub fn saved(&self) -> Value {
        if self.key == "http_password" {
            return paths::credential(PASSWORD_KEY).unwrap_or_default().into();
        }
        let default = (self.default)();
        let same_type = |value: &Value| match &default {
            Value::Bool(_) => value.is_boolean(),
            Value::Number(_) => value.as_u64().is_some_and(|port| u16::try_from(port).is_ok()),
            _ => value.as_str().is_some_and(|text| !text.is_empty()),
        };
        paths::read_config().get(self.key).filter(|value| same_type(value)).cloned().unwrap_or(default)
    }

    /// A value from the dialog, normalised.
    pub fn validate(&self, value: &Value) -> Result<Value> {
        match (self.key, value) {
            ("cards_enabled" | "agent_enabled" | "open_browser", Value::Bool(_)) => Ok(value.clone()),
            ("cards_enabled" | "agent_enabled" | "open_browser", _) => {
                bail!("{}: ja oder nein erwartet", self.key)
            }
            ("port", _) => {
                let port = value.as_i64().or_else(|| value.as_str()?.trim().parse().ok());
                let Some(port) = port else { bail!("Der Port muss eine Zahl sein.") };
                ensure!((1024..=65535).contains(&port), "Der Port muss zwischen 1024 und 65535 liegen.");
                Ok(port.into())
            }
            // As typed: spaces may belong to it. Empty removes it.
            ("http_password", Value::String(_)) => Ok(value.clone()),
            ("remote_root", Value::String(text)) => Ok(format!("/{}", text.trim().trim_matches('/')).into()),
            (_, Value::String(text)) => Ok(text.trim().into()),
            _ => bail!("{}: Text erwartet", self.key),
        }
    }

    /// The value for config.json, where a default is not written at all.
    pub fn stored(&self, value: Value) -> Value {
        if value == (self.default)() {
            Value::Null
        } else {
            value
        }
    }
}

/// The device list from the dialog. An entry without a known id is new. Names
/// and addresses must be unique: the switcher and `sync --device` go by them.
pub fn validate_devices(value: &Value, saved: &[Device]) -> Result<Vec<Device>> {
    let entries = value.as_array().filter(|entries| !entries.is_empty());
    let Some(entries) = entries else { bail!("Mindestens ein Gerät muss eingerichtet sein.") };
    let mut devices: Vec<Device> = Vec::new();
    for entry in entries {
        ensure!(entry.is_object(), "Ungültiger Geräteeintrag.");
        let name = entry["name"].as_str().unwrap_or_default().trim().to_string();
        let host = clean_host(entry["host"].as_str().unwrap_or_default())?;
        let known = entry["id"].as_str().filter(|id| saved.iter().any(|d| d.id == *id));
        let id = known
            .filter(|id| devices.iter().all(|d| d.id != *id))
            .map_or_else(|| Uuid::new_v4().simple().to_string()[..8].to_string(), str::to_string);
        ensure!(
            devices.iter().all(|d| !d.host.eq_ignore_ascii_case(&host)),
            "Die Adresse {host} steht zweimal in der Liste."
        );
        ensure!(
            name.is_empty() || devices.iter().all(|d| d.name.to_lowercase() != name.to_lowercase()),
            "Der Name {name} steht zweimal in der Liste."
        );
        devices.push(Device { id, name, host });
    }
    ensure!(
        devices.len() == 1 || devices.iter().all(|d| !d.name.is_empty()),
        "Bei mehreren Geräten braucht jedes einen Namen."
    );
    Ok(devices)
}

/// config.json's keys for a device list. `host` repeats the active box's
/// address for whatever reads only that (the macOS app's setup screen), and a
/// single box without a name is written the old way, as just `host`.
pub fn devices_config(devices: &[Device], active: Option<&str>) -> Map<String, Value> {
    let chosen = devices.iter().find(|d| Some(d.id.as_str()) == active).unwrap_or(&devices[0]);
    let host = if chosen.host == DEFAULT_HOST { Value::Null } else { chosen.host.clone().into() };
    let several = devices.len() > 1 || !devices[0].name.is_empty();
    Map::from_iter([
        ("devices".into(), if several { json!(devices) } else { Value::Null }),
        ("active_device".into(), if several { chosen.id.clone().into() } else { Value::Null }),
        ("host".into(), host),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setting(key: &str) -> &'static Setting {
        SETTINGS.iter().find(|s| s.key == key).unwrap()
    }

    #[test]
    fn values_from_the_dialog_are_normalised() {
        assert_eq!(setting("port").validate(&json!("8900")).unwrap(), 8900);
        assert!(setting("port").validate(&json!(80)).is_err());
        assert_eq!(setting("remote_root").validate(&json!(" mp3/ ")).unwrap(), "/mp3");
        assert_eq!(setting("remote_root").validate(&json!("")).unwrap(), "/");
        assert!(setting("open_browser").validate(&json!("yes")).is_err());
        assert_eq!(setting("http_password").validate(&json!(" x ")).unwrap(), " x ");
        assert!(setting("http_user").stored("".into()).is_null());
    }

    #[test]
    fn device_lists_must_be_unambiguous() {
        let saved = [Device::unnamed("espuino.local")];
        let check = |value: Value| validate_devices(&value, &saved);
        let one = check(json!([{"id": "default", "name": "", "host": "http://10.0.0.5/"}])).unwrap();
        assert_eq!((one[0].id.as_str(), one[0].host.as_str()), ("default", "10.0.0.5"));
        assert_eq!(devices_config(&one, None)["host"], "10.0.0.5");
        assert!(devices_config(&one, None)["devices"].is_null());

        let two =
            check(json!([{"id": "default", "name": "A", "host": "a"}, {"name": "B", "host": "b"}])).unwrap();
        assert_eq!(two[1].id.len(), 8);
        assert_eq!(devices_config(&two, Some(&two[1].id))["host"], "b");

        for bad in [
            json!([]),
            json!([{"name": "A", "host": ""}]),
            json!([{"name": "A", "host": "a"}, {"name": "", "host": "b"}]),
            json!([{"name": "A", "host": "a"}, {"name": "a", "host": "b"}]),
            json!([{"name": "A", "host": "a"}, {"name": "B", "host": "A"}]),
        ] {
            assert!(check(bad.clone()).is_err(), "{bad}");
        }
    }
}
