//! **(Round 4, audit A3)** Default mail app: register Romail as the
//! `mailto:` handler (`LSSetDefaultHandlerForURLScheme` /
//! `NSWorkspace setDefaultApplicationAtURL:toOpenURLsWithScheme:`) and
//! report whether it is. Owner: **app-items** (composer/settings). The
//! `mailto:` parser is `romail_core::deeplink::DeepLink::parse_mailto`
//! (same owner); the URL arrives through `urls::dispatch`.
//!
//! STUB (app-items): `is_default` is `false`; `make_default` refuses.

use romail_core::{Error, Result};

/// Whether Romail is the system's `mailto:` handler.
pub fn is_default() -> bool {
    false
}

/// Ask macOS to make Romail the default mail app (macOS may show its own
/// confirmation).
pub fn make_default() -> Result<()> {
    Err(Error::unimplemented("default mail app"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn stub_never_panics() {
        assert!(!super::is_default());
        assert!(super::make_default().is_err());
    }
}
