//! Withholding one-time codes from tool results.
//!
//! Unless the user enabled `expose_one_time_codes`, every message that goes
//! into a tool result is run through the app's detector and a detected code
//! is replaced with [`rumomail_core::otp::REDACTED_CODE`] in the subject, the
//! snippet and the body. Codes found in any message of a thread are hidden
//! in the whole thread (replies quote earlier messages).
//!
//! The codes themselves never leave this module except inside
//! [`OneTimeCode`], whose `Debug` is redacted; nothing here logs.

use rumomail_core::model::{Message, ThreadDetail, ThreadSummary};
use rumomail_core::otp::{OneTimeCode, OneTimeCodeScanner, OtpInput, redact_code};
use rumomail_core::service::MailService;
use rumomail_core::store::MailStore;
use rumomail_core::time::Timestamp;
use std::sync::Arc;
use std::time::Duration;

/// Thread-list rows younger than this are checked against the cached
/// message bodies as well as the row's own subject and snippet. One-time
/// codes are short-lived; older rows are still scanned by subject/snippet.
const DEEP_SCAN_AGE: Duration = Duration::from_secs(2 * 3600);

pub(crate) struct Redactor {
    scanner: Option<Arc<dyn OneTimeCodeScanner>>,
}

impl Redactor {
    /// `expose` is `McpConfig::expose_one_time_codes`.
    pub fn new(expose: bool, scanner: Option<Arc<dyn OneTimeCodeScanner>>) -> Self {
        Self {
            scanner: if expose { None } else { scanner },
        }
    }

    /// The code in one message, given whatever body text is available.
    /// `rendered` is the display text produced from the body (HTML reduced
    /// to text), `plain` the raw text/plain part.
    pub fn scan_message(
        &self,
        message: &Message,
        plain: Option<&str>,
        rendered: Option<&str>,
    ) -> Option<OneTimeCode> {
        let scanner = self.scanner.as_ref()?;
        scanner.detect(&OtpInput {
            from_name: message.from.name.as_deref(),
            from_email: &message.from.email,
            subject: &message.subject,
            plain,
            html_text: rendered,
            snippet: &message.snippet,
        })
    }

    /// Codes in every message of a thread (cached bodies only; nothing is
    /// fetched).
    pub fn scan_thread(
        &self,
        service: &dyn MailService,
        detail: &ThreadDetail,
    ) -> Vec<OneTimeCode> {
        let mut codes: Vec<OneTimeCode> = Vec::new();
        if self.scanner.is_none() {
            return codes;
        }
        for m in &detail.messages {
            let rendered = m
                .body
                .as_ref()
                .map(|b| service.render_body(b).to_plain_text());
            let plain = m.body.as_ref().and_then(|b| b.plain.as_deref());
            if let Some(code) = self.scan_message(&m.message, plain, rendered.as_deref())
                && !codes.iter().any(|c| c.code == code.code)
            {
                codes.push(code);
            }
        }
        codes
    }

    /// Codes to hide in a thread-list row.
    pub fn scan_summary(
        &self,
        service: &dyn MailService,
        store: &dyn MailStore,
        summary: &ThreadSummary,
        now: Timestamp,
    ) -> Vec<OneTimeCode> {
        let Some(scanner) = self.scanner.as_ref() else {
            return Vec::new();
        };
        let mut codes: Vec<OneTimeCode> = Vec::new();
        let sender = summary.participants.first();
        if let Some(code) = scanner.detect(&OtpInput {
            from_name: sender.and_then(|a| a.name.as_deref()),
            from_email: sender.map_or("", |a| a.email.as_str()),
            subject: &summary.subject,
            plain: Some(&summary.snippet),
            html_text: None,
            snippet: &summary.snippet,
        }) {
            codes.push(code);
        }
        if now.since(summary.last_date) <= DEEP_SCAN_AGE
            && let Ok(Some(detail)) = store.get_thread(&summary.key)
        {
            for code in self.scan_thread(service, &detail) {
                if !codes.iter().any(|c| c.code == code.code) {
                    codes.push(code);
                }
            }
        }
        codes
    }
}

/// `text` with every one of `codes` replaced by the placeholder.
pub(crate) fn hide(text: &str, codes: &[OneTimeCode]) -> String {
    let mut out = text.to_owned();
    for code in codes {
        out = redact_code(&out, code);
    }
    out
}
