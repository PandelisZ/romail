//! One-time codes (2FA / verification / login codes) found in mail.
//!
//! The detector itself lives in `rumomail-platform` (`otp` module, pure Rust,
//! table-tested); this module holds the types that cross crates, the
//! settings, the freshness rule and code redaction.
//!
//! ## Handling rules (binding for every crate)
//!
//! * Detection is **local only**. A code, or text known to contain one, is
//!   never sent to Roder and never returned over MCP unless the user turned
//!   on `McpConfig::expose_one_time_codes`; callers use [`redact_code`].
//! * Codes are **never logged** and never written to the widget snapshot or
//!   the audit trail. [`OneTimeCode`] deliberately has a redacting `Debug`
//!   and does not implement `Serialize`.
//! * The automatic reaction (clipboard, notch, notification, post-action)
//!   happens only for mail that **just arrived** ([`OtpConfig::should_act`]),
//!   never for old mail seen during the initial sync or a backfill.

use crate::ids::{AccountId, MessageId, ThreadId, ThreadKey};
use crate::time::Timestamp;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::Duration;

/// A detected code.
///
/// `Debug` prints `code: "<redacted>"`. There is intentionally no
/// `Serialize`: a code can only leave the process through code that
/// explicitly reads [`OneTimeCode::code`].
#[derive(Clone, PartialEq, Eq)]
pub struct OneTimeCode {
    /// The code as it should be pasted: separators of grouped forms removed
    /// (`"123 456"` and `"123-456"` -> `"123456"`), case preserved for
    /// alphanumeric codes.
    pub code: String,
    /// The code as written in the message (`"123 456"`), for display and for
    /// redaction.
    pub display: String,
    /// The service that sent it ("GitHub"), from the sender/subject/body.
    pub service: Option<String>,
    /// 0..=100. See [`OtpConfig::min_confidence`].
    pub confidence: u8,
}

impl fmt::Debug for OneTimeCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OneTimeCode")
            .field("code", &"<redacted>")
            .field("service", &self.service)
            .field("confidence", &self.confidence)
            .finish()
    }
}

/// What the detector looks at. All fields are untrusted text.
#[derive(Clone, Copy, Debug, Default)]
pub struct OtpInput<'a> {
    /// Sender display name, if any.
    pub from_name: Option<&'a str>,
    /// Sender address.
    pub from_email: &'a str,
    pub subject: &'a str,
    /// The `text/plain` part, if any.
    pub plain: Option<&'a str>,
    /// Text derived from the `text/html` part by the safe HTML-to-text
    /// conversion (never raw HTML), if any.
    pub html_text: Option<&'a str>,
    /// Gmail's snippet; used when no body is cached yet.
    pub snippet: &'a str,
}

/// The detector contract, implemented by `rumomail-platform`'s extractor.
/// Pure CPU, no I/O, fast (budget: well under 1 ms per message); safe to
/// call from any thread.
pub trait OneTimeCodeScanner: Send + Sync {
    /// The most likely code in the message, or `None`. Must avoid false
    /// positives on years, prices, phone numbers, order/tracking/invoice
    /// numbers, ZIP codes and dates.
    fn detect(&self, input: &OtpInput<'_>) -> Option<OneTimeCode>;
}

/// What to do with the message once its code has been handled.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OtpPostAction {
    /// Leave the message as it is.
    #[default]
    None,
    MarkRead,
    /// Mark read and archive.
    Archive,
}

/// `[otp]` in `config.toml`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OtpConfig {
    /// Master switch for detection and everything that follows from it.
    pub enabled: bool,
    /// Copy the code to the clipboard (concealed + transient pasteboard
    /// types, so clipboard managers skip it).
    pub auto_copy: bool,
    /// Clear the clipboard after this many seconds if it still holds the
    /// code (0 = never clear).
    pub auto_clear_secs: u64,
    pub post_action: OtpPostAction,
    /// Act only on detections at least this confident (0..=100).
    pub min_confidence: u8,
    /// A message older than this when it is synced is "old mail": its code
    /// has most likely expired, so nothing automatic happens.
    pub max_age_secs: u64,
    /// Post an OS notification in addition to the notch popup.
    pub notify: bool,
    /// Put the code itself in the OS notification (it then also appears in
    /// Notification Centre and possibly on the lock screen). Off by default:
    /// the notification only says a code was copied.
    pub show_code_in_notification: bool,
}

impl Default for OtpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_copy: true,
            auto_clear_secs: 60,
            post_action: OtpPostAction::None,
            min_confidence: 75,
            max_age_secs: 600,
            notify: true,
            show_code_in_notification: false,
        }
    }
}

impl OtpConfig {
    /// Whether a detection should trigger the automatic reaction:
    /// the feature is on, the detection is confident enough, the service
    /// reports the message as newly arrived (`arrived_live` = it came from an
    /// incremental sync, i.e. `ServiceEvent::NewMail`, not from the initial
    /// sync/backfill/remote search), and the message itself is recent.
    pub fn should_act(
        &self,
        code: &OneTimeCode,
        arrived_live: bool,
        message_date: Timestamp,
        now: Timestamp,
    ) -> bool {
        self.enabled
            && arrived_live
            && code.confidence >= self.min_confidence
            && now.since(message_date) <= Duration::from_secs(self.max_age_secs)
    }

    /// `Some(delay)` if the clipboard should be cleared later.
    pub fn auto_clear_after(&self) -> Option<Duration> {
        (self.auto_copy && self.auto_clear_secs > 0)
            .then(|| Duration::from_secs(self.auto_clear_secs))
    }
}

/// A code detected in a specific message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedCode {
    pub account_id: AccountId,
    pub thread_id: ThreadId,
    pub message_id: MessageId,
    pub code: OneTimeCode,
    /// The message's `internalDate`.
    pub message_date: Timestamp,
}

impl DetectedCode {
    pub fn thread_key(&self) -> ThreadKey {
        ThreadKey::new(self.account_id, self.thread_id.clone())
    }
}

/// Placeholder that replaces a withheld code.
pub const REDACTED_CODE: &str = "[one-time code hidden by RumoMail]";

/// Remove every occurrence of `code` from `text`: the compact form, the form
/// as displayed, and any grouping of the compact form with single spaces,
/// hyphens, dots or non-breaking spaces between characters. Matching is
/// ASCII-case-insensitive. Returns the text unchanged if the code does not
/// occur. Used before handing message text to Roder or to an MCP client.
pub fn redact_code(text: &str, code: &OneTimeCode) -> String {
    let needle: Vec<char> = code
        .code
        .chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if needle.is_empty() {
        return text.to_owned();
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let is_sep = |c: char| matches!(c, ' ' | '-' | '.' | '\u{a0}' | '\u{2009}' | '\u{202f}');
    let mut out = String::with_capacity(text.len());
    let mut copied_to = 0usize; // byte offset in `text`
    let mut i = 0usize;
    while i < chars.len() {
        // Try to match the whole needle starting at chars[i].
        let mut k = i;
        let mut matched = 0usize;
        while matched < needle.len() && k < chars.len() {
            let c = chars[k].1;
            if c.to_ascii_lowercase() == needle[matched] {
                matched += 1;
                k += 1;
            } else if matched > 0 && is_sep(c) && k > i && !is_sep(chars[k - 1].1) {
                k += 1; // one separator between two code characters
            } else {
                break;
            }
        }
        // Do not cut a longer number/word in half: a match must not be
        // directly preceded or followed by another ASCII letter or digit.
        // (Non-ASCII neighbours do not count: CJK text has no spaces.)
        let bounded_left = i == 0 || !chars[i - 1].1.is_ascii_alphanumeric();
        let bounded_right = k >= chars.len() || !chars[k].1.is_ascii_alphanumeric();
        if matched == needle.len() && bounded_left && bounded_right {
            let start = chars[i].0;
            let end = chars.get(k).map_or(text.len(), |(b, _)| *b);
            out.push_str(&text[copied_to..start]);
            out.push_str(REDACTED_CODE);
            copied_to = end;
            i = k;
        } else {
            i += 1;
        }
    }
    out.push_str(&text[copied_to..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(code: &str, display: &str, confidence: u8) -> OneTimeCode {
        OneTimeCode {
            code: code.into(),
            display: display.into(),
            service: Some("GitHub".into()),
            confidence,
        }
    }

    #[test]
    fn debug_never_shows_the_code() {
        let c = code("493817", "493 817", 95);
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("493"), "{dbg}");
        assert!(!dbg.contains("817"), "{dbg}");
        assert!(dbg.contains("<redacted>") && dbg.contains("GitHub"));
        let detected = DetectedCode {
            account_id: AccountId(1),
            thread_id: ThreadId::new("t"),
            message_id: MessageId::new("m"),
            code: c,
            message_date: Timestamp(0),
        };
        assert!(!format!("{detected:?}").contains("493"));
        assert_eq!(detected.thread_key(), ThreadKey::new(AccountId(1), "t"));
    }

    #[test]
    fn acts_only_on_fresh_confident_live_mail() {
        let cfg = OtpConfig::default();
        let now = Timestamp::from_secs(1_000_000);
        let recent = now.minus(Duration::from_secs(20));
        let good = code("123456", "123456", 90);
        assert!(cfg.should_act(&good, true, recent, now));
        // Backfill / initial sync.
        assert!(!cfg.should_act(&good, false, recent, now));
        // Too old.
        let old = now.minus(Duration::from_secs(cfg.max_age_secs + 1));
        assert!(!cfg.should_act(&good, true, old, now));
        // Not confident enough.
        assert!(!cfg.should_act(&code("123456", "123456", 40), true, recent, now));
        // Clock skew: a message dated slightly in the future still counts.
        assert!(cfg.should_act(&good, true, now.plus(Duration::from_secs(30)), now));
        // Disabled.
        let off = OtpConfig {
            enabled: false,
            ..OtpConfig::default()
        };
        assert!(!off.should_act(&good, true, recent, now));
    }

    #[test]
    fn auto_clear_setting() {
        let mut cfg = OtpConfig::default();
        assert_eq!(cfg.auto_clear_after(), Some(Duration::from_secs(60)));
        cfg.auto_clear_secs = 0;
        assert_eq!(cfg.auto_clear_after(), None);
        cfg.auto_clear_secs = 30;
        cfg.auto_copy = false;
        assert_eq!(cfg.auto_clear_after(), None);
    }

    #[test]
    fn config_defaults_and_toml() {
        let cfg: OtpConfig =
            toml::from_str("post_action = \"archive\"\nauto_clear_secs = 0").unwrap();
        assert_eq!(cfg.post_action, OtpPostAction::Archive);
        assert!(cfg.enabled && cfg.auto_copy);
        assert!(!cfg.show_code_in_notification);
        let text = toml::to_string(&cfg).unwrap();
        assert_eq!(toml::from_str::<OtpConfig>(&text).unwrap(), cfg);
    }

    #[test]
    fn redaction_covers_grouped_forms() {
        let c = code("493817", "493 817", 95);
        let cases = [
            (
                "Your code is 493817.",
                "Your code is [one-time code hidden by RumoMail].",
            ),
            (
                "Code: 493 817 (expires soon)",
                "Code: [one-time code hidden by RumoMail] (expires soon)",
            ),
            (
                "493-817 is your code",
                "[one-time code hidden by RumoMail] is your code",
            ),
            ("4 9 3 8 1 7", "[one-time code hidden by RumoMail]"),
            (
                "twice 493817 and 493\u{a0}817",
                "twice [one-time code hidden by RumoMail] and [one-time code hidden by RumoMail]",
            ),
            ("no code here, call 555 0100", "no code here, call 555 0100"),
            // Part of a longer number: left alone.
            ("order 14938170", "order 14938170"),
            ("ref 4938 17x", "ref 4938 17x"),
            ("", ""),
        ];
        for (input, want) in cases {
            assert_eq!(redact_code(input, &c), want, "{input:?}");
        }
    }

    #[test]
    fn redaction_of_alphanumeric_codes_and_unicode_text() {
        let c = code("G7K2QX", "G7K-2QX", 90);
        assert_eq!(
            redact_code("Código de verificación: g7k-2qx · válido 10 min", &c),
            "Código de verificación: [one-time code hidden by RumoMail] · válido 10 min"
        );
        assert_eq!(
            redact_code("日本語 G7K2QX です", &c),
            "日本語 [one-time code hidden by RumoMail] です"
        );
        let digits = code("493817", "493817", 90);
        assert_eq!(
            redact_code("認証コードは493817です", &digits),
            "認証コードは[one-time code hidden by RumoMail]です"
        );
        let empty = code("", "", 0);
        assert_eq!(redact_code("abc", &empty), "abc");
    }
}
