//! Turning mail into what the engine is given.
//!
//! Message text is untrusted and goes to the engine only as data inside an
//! [`AiThread`]; delimiting it in the prompt is the engine's job. What this
//! module adds is the rule that **one-time codes never reach the model**:
//! when a code scanner is installed ([`set_code_guard`]), every message is
//! scanned and a detected code is removed from its text and subject before
//! the thread is handed over.

use gpui::{App, Global};
use rumomail_core::ai::AiThread;
use rumomail_core::otp::{OneTimeCode, OneTimeCodeScanner, OtpInput, redact_code};
use rumomail_core::service::MailService;
use rumomail_core::{Address, ThreadDetail};
use std::sync::Arc;

/// Removes a detected code from text.
pub type RedactFn = fn(&str, &OneTimeCode) -> String;

/// The scanner and redactor applied to everything sent to the engine.
#[derive(Clone)]
pub struct CodeGuard {
    scanner: Arc<dyn OneTimeCodeScanner>,
    redact: RedactFn,
}

impl Global for CodeGuard {}

impl CodeGuard {
    /// `redact`: `None` uses `rumomail_core::otp::redact_code`; pass
    /// `rumomail_platform::otp::redact` for the stricter one.
    pub fn new(scanner: Arc<dyn OneTimeCodeScanner>, redact: Option<RedactFn>) -> Self {
        Self {
            scanner,
            redact: redact.unwrap_or(redact_code),
        }
    }
}

/// Install the guard (the integration step does this with the platform
/// crate's extractor). Until it is installed nothing is redacted.
pub fn set_code_guard(guard: CodeGuard, cx: &mut App) {
    cx.set_global(guard);
}

pub fn code_guard(cx: &App) -> Option<CodeGuard> {
    cx.try_global::<CodeGuard>().cloned()
}

/// Flatten a loaded thread for the engine. Blocking only through
/// `render_body` (pure CPU); call on the background executor.
pub fn ai_thread(
    service: &dyn MailService,
    detail: &ThreadDetail,
    guard: Option<&CodeGuard>,
) -> AiThread {
    let mut subject = detail.summary.subject.clone();
    let mut texts: Vec<String> = Vec::with_capacity(detail.messages.len());
    for entry in &detail.messages {
        let message = &entry.message;
        let mut text = match &entry.body {
            Some(body) => service.render_body(body).to_plain_text(),
            // Not downloaded yet: the snippet is all there is.
            None => message.snippet.clone(),
        };
        if let Some(guard) = guard {
            let found = guard.scanner.detect(&OtpInput {
                from_name: message.from.name.as_deref(),
                from_email: &message.from.email,
                subject: &message.subject,
                plain: Some(&text),
                html_text: None,
                snippet: &message.snippet,
            });
            if let Some(code) = found {
                text = (guard.redact)(&text, &code);
                subject = (guard.redact)(&subject, &code);
            }
        }
        texts.push(text);
    }
    let mut thread = AiThread::from_detail(detail, |index| std::mem::take(&mut texts[index]));
    thread.subject = subject;
    thread.people = people_context(service, &thread);
    thread
}

/// What the user wrote about the people in the thread (CRM notes, company,
/// tags), within `PERSON_CONTEXT_MAX_TOTAL`. Nothing when the store has no
/// CRM or cannot answer: the AI simply works without it.
fn people_context(
    service: &dyn MailService,
    thread: &AiThread,
) -> Vec<rumomail_core::contacts::PersonContext> {
    let mut emails: Vec<String> = Vec::new();
    for message in &thread.messages {
        for address in std::iter::once(&message.from)
            .chain(&message.to)
            .chain(&message.cc)
        {
            let email = rumomail_core::contacts::normalize_email(&address.email);
            if !email.is_empty() && !emails.contains(&email) {
                emails.push(email);
            }
        }
    }
    if emails.is_empty() {
        return Vec::new();
    }
    service
        .store()
        .people_context(&emails, rumomail_core::contacts::PERSON_CONTEXT_MAX_TOTAL)
        .unwrap_or_default()
}

/// The address the user writes from in this account.
pub fn me(account: Option<&rumomail_core::Account>) -> Address {
    account
        .map(|account| Address::new(account.display_name.clone(), account.email.clone()))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::DemoProvider;
    use rumomail_core::query::{AccountScope, PageRequest, ThreadQuery};

    /// Finds the first run of exactly six digits.
    struct SixDigits;
    impl OneTimeCodeScanner for SixDigits {
        fn detect(&self, input: &OtpInput<'_>) -> Option<OneTimeCode> {
            let text = input.plain.unwrap_or(input.snippet);
            let digits: Vec<(usize, char)> = text.char_indices().collect();
            let mut run = String::new();
            for (_, c) in digits {
                if c.is_ascii_digit() {
                    run.push(c);
                } else {
                    if run.len() == 6 {
                        break;
                    }
                    run.clear();
                }
            }
            (run.len() == 6).then(|| OneTimeCode {
                code: run.clone(),
                display: run,
                service: None,
                confidence: 100,
            })
        }
    }

    fn first_thread(provider: &DemoProvider) -> ThreadDetail {
        let store = provider.store();
        let page = store
            .list_threads(&ThreadQuery::inbox(AccountScope::All), &PageRequest::top(1))
            .unwrap();
        provider
            .service()
            .load_thread(&page.threads[0].key)
            .unwrap()
    }

    #[test]
    fn the_users_notes_on_participants_go_with_the_thread() {
        let provider = DemoProvider::with_size(10);
        let detail = first_thread(&provider);
        let service = provider.service();
        assert!(ai_thread(service.as_ref(), &detail, None).people.is_empty());
        let sender = detail.messages[0].message.from.email.clone();
        service.add_contact_note(&sender, "Prefers calls").unwrap();
        let thread = ai_thread(service.as_ref(), &detail, None);
        assert_eq!(thread.people.len(), 1);
        assert_eq!(
            thread.people[0].email,
            rumomail_core::contacts::normalize_email(&sender)
        );
        assert!(thread.people[0].notes.contains("Prefers calls"));
    }

    #[test]
    fn threads_are_flattened_oldest_first_with_plain_text() {
        let provider = DemoProvider::with_size(10);
        let detail = first_thread(&provider);
        let thread = ai_thread(provider.service().as_ref(), &detail, None);
        assert_eq!(thread.subject, detail.summary.subject);
        assert_eq!(thread.messages.len(), detail.messages.len());
        assert!(thread.messages.iter().all(|m| !m.text.trim().is_empty()));
        assert!(!thread.messages[0].text.contains("<html"), "never raw HTML");
    }

    #[test]
    fn detected_codes_are_removed_before_the_engine_sees_the_thread() {
        let provider = DemoProvider::with_size(10);
        let mut detail = first_thread(&provider);
        detail.summary.subject = "Your code is 493817".to_owned();
        let last = detail.messages.last_mut().unwrap();
        last.message.subject = "Your code is 493817".to_owned();
        last.body = Some(rumomail_core::MessageBody {
            plain: Some("Use 493817 to sign in. It expires in 10 minutes.".to_owned()),
            html: None,
        });
        let service = provider.service();

        let unguarded = ai_thread(service.as_ref(), &detail, None);
        assert!(unguarded.messages.last().unwrap().text.contains("493817"));

        let guard = CodeGuard::new(Arc::new(SixDigits), None);
        let guarded = ai_thread(service.as_ref(), &detail, Some(&guard));
        let json = serde_json::to_string(&guarded).unwrap();
        assert!(!json.contains("493817"), "{json}");
        assert!(guarded.messages.last().unwrap().text.contains("to sign in"));
    }
}
