//! The parts of the configuration that follow the user.

use rumomail_core::config::AppConfig;
use rumomail_core::{Error, Result};
use serde_json::Value;
use std::collections::BTreeMap;

/// Sections of `config.toml` that sync. Left out on purpose: `google` (OAuth
/// client secret), `mcp` and `canvas` (what agents may do on this computer)
/// and `updates`.
const SECTIONS: [&str; 15] = [
    "ai",
    "avatars",
    "channels",
    "heartbeat",
    "keymap",
    "learning",
    "list",
    "notch",
    "notifications",
    "otp",
    "reading",
    "sidebar",
    "snooze",
    "sync",
    "ui",
];

/// What the app remembers outside `config.toml` and that syncs all the same:
/// `{ density, send_later }`.
pub const PREFERENCES: &str = "preferences";

pub type Sections = BTreeMap<String, Value>;

/// The app's settings, wherever they live.
pub trait Settings: Send + Sync {
    /// Every synced section.
    fn read(&self) -> Result<Sections>;
    /// Take these over, and return only once they are saved. `was` is what
    /// they were made from: a section the user changed since is left alone.
    /// Returns them as they are now; one that was not taken over is missing.
    fn write(&self, sections: &Sections, was: &Sections) -> Result<Sections>;
}

/// The synced sections of `config`.
pub fn sections(config: &AppConfig) -> Result<Sections> {
    let mut all = serde_json::to_value(config).map_err(Error::internal)?;
    if let Some(ai) = all["ai"].as_object_mut() {
        // Names a program on this computer.
        ai.remove("roder_path");
    }
    Ok(SECTIONS
        .iter()
        .map(|name| ((*name).to_owned(), all[*name].take()))
        .collect())
}

/// Put one section into `config`. An error (a value only a newer version
/// knows) leaves it unchanged.
pub fn set_section(config: &mut AppConfig, name: &str, value: &Value) -> Result<()> {
    if !SECTIONS.contains(&name) {
        return Err(Error::Invalid(format!(
            "{name} is not a section that syncs"
        )));
    }
    let mut one = serde_json::Map::new();
    one.insert(name.to_owned(), value.clone());
    let mut parsed: AppConfig = serde_json::from_value(Value::Object(one))
        .map_err(|e| Error::Invalid(format!("settings of {name}: {e}")))?;
    parsed.ai.roder_path = config.ai.roder_path.clone();
    match name {
        "ai" => config.ai = parsed.ai,
        "avatars" => config.avatars = parsed.avatars,
        "channels" => config.channels = parsed.channels,
        "heartbeat" => config.heartbeat = parsed.heartbeat,
        "keymap" => config.keymap = parsed.keymap,
        "learning" => config.learning = parsed.learning,
        "list" => config.list = parsed.list,
        "notch" => config.notch = parsed.notch,
        "notifications" => config.notifications = parsed.notifications,
        "otp" => config.otp = parsed.otp,
        "reading" => config.reading = parsed.reading,
        "sidebar" => config.sidebar = parsed.sidebar,
        "snooze" => config.snooze = parsed.snooze,
        "sync" => config.sync = parsed.sync,
        "ui" => config.ui = parsed.ui,
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_section_round_trips_and_nothing_private_is_in_them() {
        let mut from = AppConfig::default();
        from.google.client_secret = Some("GOCSPX-hush".into());
        from.ai.roder_path = Some("/usr/local/bin/roder".into());
        from.ai.model = Some("roder/codex/gpt-6-luna".into());
        from.ui.font_size = 17;
        from.channels.enabled = true;
        from.sidebar.hidden = vec!["snoozed".into()];
        let sections = sections(&from).unwrap();
        assert_eq!(sections.len(), SECTIONS.len());
        let text = serde_json::to_string(&sections).unwrap();
        assert!(
            !text.contains("hush") && !text.contains("/usr/local"),
            "{text}"
        );
        assert!(sections.values().all(Value::is_object), "{text}");

        let mut to = AppConfig::default();
        to.ai.roder_path = Some("/opt/roder".into());
        to.mcp.enabled = true;
        for (name, value) in &sections {
            set_section(&mut to, name, value).unwrap();
        }
        let mut expected = from.clone();
        expected.google = to.google.clone();
        expected.ai.roder_path = Some("/opt/roder".into());
        expected.mcp.enabled = true;
        assert_eq!(to, expected);
    }

    #[test]
    fn a_section_of_a_newer_version_is_refused_whole() {
        let mut config = AppConfig::default();
        config.ai.roder_path = Some("/opt/roder".into());
        let before = config.clone();
        assert!(set_section(&mut config, "otp", &json!({"post_action": "teleport"})).is_err());
        assert!(set_section(&mut config, "mcp", &json!({"enabled": true})).is_err());
        assert_eq!(config, before);
        // Unknown and missing fields are fine.
        set_section(&mut config, "ui", &json!({"font_size": 15, "hologram": 1})).unwrap();
        assert_eq!(config.ui.font_size, 15);
    }

    /// The server refuses fields that look like credentials.
    #[test]
    fn no_field_is_named_like_a_secret() {
        fn check(value: &Value) {
            if let Value::Object(map) = value {
                for (key, value) in map {
                    for word in [
                        "passw",
                        "secret",
                        "token",
                        "credential",
                        "api_key",
                        "apikey",
                    ] {
                        assert!(!key.to_lowercase().contains(word), "{key}");
                    }
                    check(value);
                }
            }
        }
        let sections = sections(&AppConfig::default()).unwrap();
        for value in sections.values() {
            check(value);
        }
    }
}
