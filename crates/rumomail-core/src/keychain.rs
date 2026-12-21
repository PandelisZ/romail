//! Reading secrets that Romail 0.2.x stored, after the rename to RumoMail.
//!
//! Romail kept its secrets as generic passwords in the login Keychain under
//! the service `sh.roder.romail` ([`crate::config::LEGACY_KEYCHAIN_SERVICE`]).
//! Their access lists trust Romail's code signature. RumoMail has a new
//! bundle identifier, so its designated requirement no longer matches and
//! macOS asks the user ("RumoMail wants to use your confidential information
//! stored in "sh.roder.romail" in your keychain") once per item it reads.
//!
//! [`LayeredKeychain`] keeps that to **one question per item, ever**:
//!
//! 1. Read the item under the current service
//!    ([`crate::config::KEYCHAIN_SERVICE`]). RumoMail created it, so there
//!    is never a question.
//! 2. Only if there is none, read the old item (the one question), and copy
//!    the value to the current service. Whatever the user answered
//!    ("Allow" or "Always Allow"), the next read is step 1.
//! 3. A denied read is remembered for the rest of the process: the caller
//!    gets [`Error::AuthRequired`] ("enter the password again" / "sign in
//!    again") and the Keychain is not asked again until the next launch, so
//!    a sync loop cannot stack up dialogs. Re-entering the secret writes the
//!    current service only, which never asks.
//!
//! Writes go to the current service only; deleting removes both. The old
//! items are otherwise left as they are (Romail 0.2.x, if the user goes
//! back to it, still finds them).
//!
//! The Keychain itself is behind [`RawKeychain`], so this logic is tested
//! without touching the user's Keychain.

use crate::error::{Error, Result};
use parking_lot::Mutex;
use std::collections::HashSet;

/// What one Keychain read returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RawRead {
    Found(Vec<u8>),
    NotFound,
    /// The user (or the access list) refused: `errSecAuthFailed`,
    /// `errSecUserCanceled`, `errSecNoAccessForItem`.
    Denied(i32),
    /// Anything else (locked Keychain, no UI to ask with, ...): not
    /// remembered, the next read tries again.
    Failed(i32),
}

/// `errSecAuthFailed`: the user chose "Deny" (or typed no password).
pub const ERR_SEC_AUTH_FAILED: i32 = -25293;
/// `errSecUserCanceled`.
pub const ERR_SEC_USER_CANCELED: i32 = -128;
/// `errSecNoAccessForItem`.
pub const ERR_SEC_NO_ACCESS_FOR_ITEM: i32 = -25243;
/// `errSecItemNotFound`.
pub const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

impl RawRead {
    /// Classify an `OSStatus` from a failed read.
    pub fn from_status(status: i32) -> RawRead {
        match status {
            ERR_SEC_ITEM_NOT_FOUND => RawRead::NotFound,
            ERR_SEC_AUTH_FAILED | ERR_SEC_USER_CANCELED | ERR_SEC_NO_ACCESS_FOR_ITEM => {
                RawRead::Denied(status)
            }
            other => RawRead::Failed(other),
        }
    }
}

/// Generic-password items: `(service, account) -> bytes`.
pub trait RawKeychain: Send + Sync {
    fn read(&self, service: &str, account: &str) -> RawRead;
    /// Add or replace. `Err(OSStatus)` on failure.
    fn write(&self, service: &str, account: &str, value: &[u8]) -> std::result::Result<(), i32>;
    /// `Ok` also when there was no such item.
    fn delete(&self, service: &str, account: &str) -> std::result::Result<(), i32>;
}

/// The current service, falling back once per item to the legacy one.
pub struct LayeredKeychain<R> {
    raw: R,
    service: String,
    legacy: Option<String>,
    /// Accounts whose legacy item the user refused in this process.
    denied: Mutex<HashSet<String>>,
}

impl<R: RawKeychain> LayeredKeychain<R> {
    /// `legacy`: the service Romail 0.2.x used for the same items, if any.
    pub fn new(raw: R, service: impl Into<String>, legacy: Option<String>) -> Self {
        let service = service.into();
        Self {
            raw,
            legacy: legacy.filter(|l| *l != service),
            service,
            denied: Mutex::new(HashSet::new()),
        }
    }

    pub fn service(&self) -> &str {
        &self.service
    }

    pub fn legacy_service(&self) -> Option<&str> {
        self.legacy.as_deref()
    }

    pub fn raw(&self) -> &R {
        &self.raw
    }

    /// The secret named `account`, from the current service or (once) from
    /// the legacy one. `what` names the secret in error messages ("the app
    /// password", "the sign-in"); the value never appears in one.
    pub fn read(&self, account: &str, what: &str) -> Result<Option<Vec<u8>>> {
        match self.raw.read(&self.service, account) {
            RawRead::Found(bytes) => return Ok(Some(bytes)),
            RawRead::NotFound => {}
            RawRead::Denied(status) | RawRead::Failed(status) => {
                return Err(Error::Io(format!(
                    "Keychain read failed (OSStatus {status})"
                )));
            }
        }
        let Some(legacy) = self.legacy.as_deref() else {
            return Ok(None);
        };
        if self.denied.lock().contains(account) {
            return Err(denied_error(what));
        }
        match self.raw.read(legacy, account) {
            RawRead::Found(bytes) => {
                // The copy is RumoMail's own item: never asked about again.
                // If it cannot be written the value is still returned; the
                // next launch asks about the old item once more.
                if let Err(status) = self.raw.write(&self.service, account, &bytes) {
                    tracing::warn!(
                        status,
                        "could not copy a Romail 0.2 Keychain item to RumoMail's service"
                    );
                }
                Ok(Some(bytes))
            }
            RawRead::NotFound => Ok(None),
            RawRead::Denied(_) => {
                self.denied.lock().insert(account.to_owned());
                Err(denied_error(what))
            }
            RawRead::Failed(status) => Err(Error::Io(format!(
                "Keychain read failed (OSStatus {status})"
            ))),
        }
    }

    /// Store under the current service. Clears a remembered denial (the
    /// user entered the secret again).
    pub fn write(&self, account: &str, value: &[u8]) -> Result<()> {
        self.raw
            .write(&self.service, account, value)
            .map_err(|status| Error::Io(format!("Keychain write failed (OSStatus {status})")))?;
        self.denied.lock().remove(account);
        Ok(())
    }

    /// Delete from both services. The legacy item is removed best-effort
    /// (macOS may ask, and may be told no): the current one decides.
    pub fn delete(&self, account: &str) -> Result<()> {
        let current = self.raw.delete(&self.service, account);
        if let Some(legacy) = self.legacy.as_deref()
            && let Err(status) = self.raw.delete(legacy, account)
        {
            tracing::warn!(status, "could not delete a Romail 0.2 Keychain item");
        }
        self.denied.lock().remove(account);
        current.map_err(|status| Error::Io(format!("Keychain delete failed (OSStatus {status})")))
    }
}

fn denied_error(what: &str) -> Error {
    Error::AuthRequired {
        account_id: None,
        message: format!(
            "RumoMail was not allowed to read {what} that Romail saved in the Keychain. \
             Enter it again (or quit and reopen RumoMail and choose \"Always Allow\")."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// An in-memory Keychain whose legacy items answer as configured.
    #[derive(Default)]
    struct Fake {
        items: Mutex<HashMap<(String, String), Vec<u8>>>,
        /// `(service, account)` whose read is refused.
        refuse: Mutex<HashSet<(String, String)>>,
        reads: Mutex<Vec<(String, String)>>,
    }

    impl Fake {
        fn put(&self, service: &str, account: &str, value: &str) {
            self.items
                .lock()
                .insert((service.into(), account.into()), value.as_bytes().to_vec());
        }
        fn has(&self, service: &str, account: &str) -> bool {
            self.items
                .lock()
                .contains_key(&(service.into(), account.into()))
        }
        fn reads_of(&self, service: &str) -> usize {
            self.reads
                .lock()
                .iter()
                .filter(|(s, _)| s == service)
                .count()
        }
    }

    impl RawKeychain for &Fake {
        fn read(&self, service: &str, account: &str) -> RawRead {
            let key = (service.to_owned(), account.to_owned());
            self.reads.lock().push(key.clone());
            if self.refuse.lock().contains(&key) {
                return RawRead::Denied(ERR_SEC_AUTH_FAILED);
            }
            match self.items.lock().get(&key) {
                Some(v) => RawRead::Found(v.clone()),
                None => RawRead::NotFound,
            }
        }
        fn write(
            &self,
            service: &str,
            account: &str,
            value: &[u8],
        ) -> std::result::Result<(), i32> {
            self.items
                .lock()
                .insert((service.into(), account.into()), value.to_vec());
            Ok(())
        }
        fn delete(&self, service: &str, account: &str) -> std::result::Result<(), i32> {
            self.items.lock().remove(&(service.into(), account.into()));
            Ok(())
        }
    }

    const NEW: &str = "com.rumomail.app";
    const OLD: &str = "sh.roder.romail";

    #[test]
    fn an_old_item_is_read_once_and_copied() {
        let fake = Fake::default();
        fake.put(OLD, "imap-password:ada@example.com", "secret");
        let keychain = LayeredKeychain::new(&fake, NEW, Some(OLD.into()));
        let first = keychain.read("imap-password:ada@example.com", "the app password");
        assert_eq!(first.unwrap().as_deref(), Some(&b"secret"[..]));
        assert!(fake.has(NEW, "imap-password:ada@example.com"));
        // Later reads never touch the old item (no second question).
        for _ in 0..3 {
            keychain.read("imap-password:ada@example.com", "x").unwrap();
        }
        assert_eq!(fake.reads_of(OLD), 1);
        // The old item is left alone.
        assert!(fake.has(OLD, "imap-password:ada@example.com"));
    }

    #[test]
    fn a_refused_read_asks_again_only_after_a_relaunch() {
        let fake = Fake::default();
        fake.put(OLD, "ada@example.com", "tokens");
        fake.refuse
            .lock()
            .insert((OLD.into(), "ada@example.com".into()));
        let keychain = LayeredKeychain::new(&fake, NEW, Some(OLD.into()));
        for _ in 0..5 {
            let err = keychain.read("ada@example.com", "the sign-in").unwrap_err();
            assert!(err.needs_reauth(), "{err}");
            assert!(err.to_string().contains("Enter it again"), "{err}");
        }
        assert_eq!(
            fake.reads_of(OLD),
            1,
            "one dialog, not one per sync attempt"
        );
        // Entering it again writes RumoMail's own item, which reads back.
        keychain.write("ada@example.com", b"fresh").unwrap();
        assert_eq!(
            keychain.read("ada@example.com", "x").unwrap().as_deref(),
            Some(&b"fresh"[..])
        );
        // A new process (relaunch) has forgotten the refusal.
        let fake2 = Fake::default();
        fake2.put(OLD, "ada@example.com", "tokens");
        let relaunched = LayeredKeychain::new(&fake2, NEW, Some(OLD.into()));
        assert!(relaunched.read("ada@example.com", "x").unwrap().is_some());
    }

    #[test]
    fn missing_everywhere_is_none_and_delete_removes_both() {
        let fake = Fake::default();
        let keychain = LayeredKeychain::new(&fake, NEW, Some(OLD.into()));
        assert_eq!(keychain.read("mcp-bearer-token", "x").unwrap(), None);
        fake.put(OLD, "mcp-bearer-token", "t");
        fake.put(NEW, "mcp-bearer-token", "t");
        keychain.delete("mcp-bearer-token").unwrap();
        assert!(!fake.has(OLD, "mcp-bearer-token") && !fake.has(NEW, "mcp-bearer-token"));
    }

    #[test]
    fn the_current_item_wins_and_no_legacy_means_no_fallback() {
        let fake = Fake::default();
        fake.put(OLD, "a", "old");
        fake.put(NEW, "a", "new");
        let keychain = LayeredKeychain::new(&fake, NEW, Some(OLD.into()));
        assert_eq!(
            keychain.read("a", "x").unwrap().as_deref(),
            Some(&b"new"[..])
        );
        let plain = LayeredKeychain::new(&fake, "other", None);
        assert_eq!(plain.read("a", "x").unwrap(), None);
        assert_eq!(fake.reads_of(OLD), 0);
    }

    #[test]
    fn statuses_are_classified() {
        assert_eq!(RawRead::from_status(-25300), RawRead::NotFound);
        assert_eq!(RawRead::from_status(-25293), RawRead::Denied(-25293));
        assert_eq!(RawRead::from_status(-128), RawRead::Denied(-128));
        // Locked / no UI: not remembered as a refusal.
        assert_eq!(RawRead::from_status(-25308), RawRead::Failed(-25308));
    }
}
