//! **(Round 4)** Auto-update contract (Sparkle 2). Implemented by
//! `rumomail-platform::updater` (`SparkleUpdater`, plus a recording fake);
//! consumed by the app (menu "Check for Updates…", palette, Settings >
//! General). See `docs/RELEASE.md`.
//!
//! Rules: updates are verified by Sparkle's EdDSA signature (public key
//! `SUPublicEDKey` in Info.plist) and the Developer ID signature; the
//! private key never leaves the user's login Keychain. An update never
//! interrupts the user mid-compose: it installs on quit or when the user
//! chooses "Install and Relaunch", and drafts and the outbox are flushed
//! first ([`UpdateHooks::prepare_to_install`]).

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};

/// The production appcast, also written into Info.plist (`SUFeedURL`) by
/// `scripts/bundle.sh`. Served over HTTPS from the repository's default
/// branch; every enclosure points at an archive attached to a GitHub
/// release and carries an EdDSA signature.
pub const PRODUCTION_FEED_URL: &str =
    "https://raw.githubusercontent.com/PandelisZ/rumomail/main/appcast.xml";

/// Environment variable that overrides the feed for local testing (same
/// rules as [`UpdateConfig::feed_url_override`]; see
/// [`validate_feed_override`]).
pub const FEED_URL_ENV: &str = "RUMOMAIL_UPDATE_FEED_URL";

/// Longest feed URL accepted as an override.
pub const MAX_FEED_URL_BYTES: usize = 2048;

/// Check a feed-URL override: `https://<host>/...`, or `http://` only to a
/// loopback host (`127.0.0.1`, `[::1]`, `localhost`) for local tests. No
/// user info, no whitespace or control characters, at most
/// [`MAX_FEED_URL_BYTES`]. Returns the URL unchanged when it is acceptable.
///
/// A bad override is never fatal: the updater logs it and falls back to
/// Info.plist `SUFeedURL`. Even an accepted override cannot install
/// anything not signed with the EdDSA key in Info.plist.
pub fn validate_feed_override(url: &str) -> Result<&str> {
    let bad = |why: &str| Error::invalid(format!("update feed override: {why}"));
    if url.is_empty() || url.len() > MAX_FEED_URL_BYTES {
        return Err(bad("empty or too long"));
    }
    if url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(bad("contains whitespace or control characters"));
    }
    let (scheme, rest) = url.split_once("://").ok_or_else(|| bad("not a URL"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return Err(bad("no host"));
    }
    if authority.contains('@') {
        return Err(bad("user info is not allowed"));
    }
    // Strip the port (IPv6 literals keep their brackets).
    let host = if let Some(end) = authority.strip_prefix('[').and_then(|a| a.find(']')) {
        &authority[..end + 2]
    } else {
        authority.rsplit_once(':').map_or(authority, |(h, _)| h)
    };
    if host.is_empty() {
        return Err(bad("no host"));
    }
    match scheme.to_ascii_lowercase().as_str() {
        "https" => Ok(url),
        "http" if is_loopback_host(host) => Ok(url),
        "http" => Err(bad("plain http is allowed only to a loopback host")),
        _ => Err(bad("only https (or http to loopback) is allowed")),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host == "localhost" || host == "[::1]" || {
        let parts: Vec<&str> = host.split('.').collect();
        parts.len() == 4
            && parts[0] == "127"
            && parts.iter().all(|p| {
                !p.is_empty()
                    && p.len() <= 3
                    && p.bytes().all(|b| b.is_ascii_digit())
                    && p.parse::<u16>().is_ok_and(|n| n <= 255)
            })
    }
}

/// The feed override to use, if any: the environment variable
/// [`FEED_URL_ENV`] wins over the config; invalid values are dropped (the
/// caller logs the error and uses Info.plist `SUFeedURL`).
pub fn effective_feed_override(
    config: &UpdateConfig,
    env_value: Option<&str>,
) -> (Option<String>, Option<Error>) {
    let candidate = env_value.filter(|v| !v.is_empty()).or(config
        .feed_url_override
        .as_deref()
        .filter(|v| !v.is_empty()));
    match candidate.map(validate_feed_override) {
        None => (None, None),
        Some(Ok(url)) => (Some(url.to_owned()), None),
        Some(Err(e)) => (None, Some(e)),
    }
}

/// `[updates]` in `config.toml`; mirrored into Sparkle's own defaults
/// (`SUAutomaticallyUpdate`, `SUEnableAutomaticChecks`) by the updater.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    /// Check for updates in the background (Sparkle's schedule, daily).
    pub automatically_check: bool,
    /// Download updates in the background; they still install only on quit
    /// or "Install and Relaunch".
    pub automatically_download: bool,
    /// Override of the appcast URL for testing a local appcast served from
    /// 127.0.0.1 (never written by the UI; Info.plist `SUFeedURL` is the
    /// default). `https` only, except loopback.
    pub feed_url_override: Option<String>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            automatically_check: true,
            automatically_download: false,
            feed_url_override: None,
        }
    }
}

/// What the updater can report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdaterStatus {
    /// Not running from a signed bundle with Sparkle embedded (`cargo run`,
    /// tests): "Check for Updates…" is disabled with this reason.
    Unavailable {
        reason: String,
    },
    Idle {
        last_check: Option<crate::time::Timestamp>,
    },
    Checking,
    /// An update was found; Sparkle shows its own window.
    UpdateAvailable {
        version: String,
    },
    /// Downloaded and verified; installs on quit or "Install and Relaunch".
    ReadyToInstall {
        version: String,
    },
    Failed {
        message: String,
    },
}

/// The app's side of an install: flush drafts and the outbox and say
/// whether now is a good moment (no composer with unsaved edits).
pub trait UpdateHooks: Send + Sync + 'static {
    /// Called on the main thread before Sparkle relaunches. Return `false`
    /// to postpone to the next quit.
    fn prepare_to_install(&self) -> bool;
}

/// The updater facade. Methods are cheap and non-blocking; Sparkle's UI is
/// its own.
pub trait Updater: Send + Sync + 'static {
    fn status(&self) -> UpdaterStatus;
    /// "Check for Updates…" (user-initiated: Sparkle shows the result).
    fn check_now(&self) -> Result<()>;
    /// Apply [`UpdateConfig`] changes.
    fn configure(&self, config: &UpdateConfig) -> Result<()>;
    /// "Install and Relaunch" for an update that is
    /// [`UpdaterStatus::ReadyToInstall`] (downloaded in the background):
    /// calls [`UpdateHooks::prepare_to_install`] first and does nothing if
    /// it says no. Without a ready update this is an error; the update
    /// still installs on quit either way.
    fn install_and_relaunch(&self) -> Result<()> {
        Err(Error::invalid("no update is ready to install"))
    }
    /// Whether the menu item should be enabled.
    fn can_check(&self) -> bool {
        matches!(
            self.status(),
            UpdaterStatus::Idle { .. } | UpdaterStatus::Failed { .. }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feed_override_accepts_https_and_loopback_http_only() {
        for ok in [
            "https://example.org/appcast.xml",
            "HTTPS://example.org:8443/a?b#c",
            "http://127.0.0.1:8123/appcast.xml",
            "http://localhost/appcast.xml",
            "http://[::1]:9000/appcast.xml",
            "http://127.255.0.1/x",
        ] {
            assert_eq!(validate_feed_override(ok).unwrap(), ok, "{ok}");
        }
        for bad in [
            "",
            "http://example.org/appcast.xml",
            "http://127.0.0.1.evil.com/appcast.xml",
            "http://128.0.0.1/appcast.xml",
            "http://127.0.0.1@evil.com/appcast.xml",
            "https://user:pw@example.org/appcast.xml",
            "file:///etc/passwd",
            "ftp://example.org/a",
            "https:///nohost",
            "https://exa mple.org/",
            "https://example.org/\n",
            "example.org/appcast.xml",
            "http://[::2]/x",
            "http://127.0.0.256/x",
        ] {
            assert!(
                validate_feed_override(bad).is_err(),
                "{bad:?} must be refused"
            );
        }
        let long = format!("https://example.org/{}", "a".repeat(MAX_FEED_URL_BYTES));
        assert!(validate_feed_override(&long).is_err());
    }

    #[test]
    fn env_override_wins_and_bad_values_fall_back_to_the_plist_feed() {
        let mut config = UpdateConfig::default();
        let (url, err) = effective_feed_override(&config, None);
        assert!(url.is_none() && err.is_none());
        config.feed_url_override = Some("http://127.0.0.1:9/a.xml".into());
        assert_eq!(
            effective_feed_override(&config, None).0.as_deref(),
            Some("http://127.0.0.1:9/a.xml")
        );
        assert_eq!(
            effective_feed_override(&config, Some("https://e.org/b.xml"))
                .0
                .as_deref(),
            Some("https://e.org/b.xml")
        );
        assert_eq!(
            effective_feed_override(&config, Some("")).0.as_deref(),
            Some("http://127.0.0.1:9/a.xml"),
            "an empty variable is ignored"
        );
        let (url, err) = effective_feed_override(&config, Some("http://evil.example/a.xml"));
        assert!(url.is_none() && err.is_some());
    }

    #[test]
    fn defaults_check_automatically_but_never_download_silently() {
        let config: UpdateConfig = toml::from_str("").unwrap();
        assert!(config.automatically_check);
        assert!(!config.automatically_download);
        assert!(config.feed_url_override.is_none());
        assert!(PRODUCTION_FEED_URL.starts_with("https://"));
        assert!(validate_feed_override(PRODUCTION_FEED_URL).is_ok());
    }

    #[test]
    fn status_round_trips_as_tagged_json() {
        let status = UpdaterStatus::ReadyToInstall {
            version: "0.2.1".into(),
        };
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.contains(r#""state":"ready_to_install""#), "{json}");
        assert_eq!(
            serde_json::from_str::<UpdaterStatus>(&json).unwrap(),
            status
        );
    }
}
