//! **(Round 4, audit A2)** "Open at login" via `SMAppService.mainApp`
//! (macOS 13+). Owner: **engine-items**. Contract: ARCHITECTURE.md
//! section 21.7.
//!
//! STUB (engine-items): reports `Unavailable`; `set_enabled` refuses.

use romail_core::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoginItemStatus {
    Enabled,
    Disabled,
    /// macOS wants the user to approve it in System Settings > General >
    /// Login Items.
    RequiresApproval,
    /// Not running from an installed bundle, or the API is missing.
    Unavailable {
        reason: String,
    },
}

pub fn status() -> LoginItemStatus {
    LoginItemStatus::Unavailable {
        reason: "Open at login is not available yet".into(),
    }
}

pub fn set_enabled(enabled: bool) -> Result<LoginItemStatus> {
    let _ = enabled;
    Err(Error::unimplemented("login item"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn stub_never_panics() {
        assert!(matches!(
            super::status(),
            super::LoginItemStatus::Unavailable { .. }
        ));
        assert!(super::set_enabled(true).is_err());
    }
}
