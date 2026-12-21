//! Nothing secret or private reaches the logs: a whole session (connection
//! tests that pass and fail, sync, mutations, drafts, sending, push) runs
//! with every log line captured at TRACE level, and the capture is searched
//! for the password in every form it travels in, for the OAuth token, and
//! for mail content.
//!
//! This is the only test in this binary: the subscriber is process-wide.

mod common;

use base64::Engine;
use common::{Cache, mail, open, provider, test_connection, tuning};
use rumomail_core::account::{AccessTokenSource, AppPassword, AuthMethod, BackendProvider};
use rumomail_core::backend::{ListThreadsRequest, MessageFormat};
use rumomail_core::model::system_labels as sys;
use rumomail_core::mutation::LabelDelta;
use rumomail_core::{CancelToken, Error};
use rumomail_imap::mock::{MockAction, MockConfig, MockServer};
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Token(&'static str);

impl AccessTokenSource for Token {
    fn access_token(&self, _email: &str) -> rumomail_core::Result<String> {
        Ok(self.0.to_owned())
    }
}

const SUBJECT: &str = "Your verification code is 483920";
const BODY_MARK: &str = "zebra-crossing-umbrella";

fn session(server: &MockServer, shown: &mut String) {
    let b64 = base64::engine::general_purpose::STANDARD;
    let _ = b64;
    server.seed(8, 2);
    let code = server.deliver(&mail(
        "Bank",
        SUBJECT,
        &format!("Use 483920 to sign in. {BODY_MARK}"),
    ));

    // Connection tests: one that passes, some that fail.
    let p = provider(server, tuning());
    let (report, _) = test_connection(&p, &server.request());
    assert!(report.ok(), "{report:?}");
    shown.push_str(&format!("{report:?}"));
    let mut wrong = server.request();
    wrong.password = Some(AppPassword::new("another-secret-pw"));
    let (report, _) = test_connection(&p, &wrong);
    assert!(!report.ok());
    shown.push_str(&format!("{report:?} {wrong:?}"));
    server.set_login_failure(Some("[ALERT] Application-specific password required"));
    let (report, _) = test_connection(&p, &server.request());
    shown.push_str(&format!("{report:?}"));
    server.set_login_failure(None);
    server.set_smtp_login_failure(Some("535 5.7.8 Username and Password not accepted."));
    let (report, _) = test_connection(&p, &server.request());
    shown.push_str(&format!("{report:?}"));
    server.set_smtp_login_failure(None);
    if server.config().oauth_token.is_some() {
        let mut request = server.request();
        request.settings.auth = AuthMethod::XOAuth2;
        request.password = None;
        for token in ["mock-access-token", "stale-token-value"] {
            let oauth = provider(server, tuning()).with_oauth(Arc::new(Token(token)));
            let (report, _) = test_connection(&oauth, &request);
            shown.push_str(&format!("{report:?} {request:?}"));
        }
    }

    // A working session.
    let client = open(server);
    let backend = client.backend.as_ref();
    shown.push_str(&format!("{:?}", client.provider.backend(client.account.id)));
    let mut cache = Cache::new();
    cache.initial_sync(backend).unwrap();
    let message = cache
        .messages
        .values()
        .find(|m| m.message.subject == SUBJECT)
        .expect("the code mail is synced")
        .message
        .clone();
    let _ = code;
    let full = backend
        .get_messages(std::slice::from_ref(&message.id), MessageFormat::Full)
        .unwrap();
    assert!(
        full[0]
            .body
            .as_ref()
            .unwrap()
            .plain
            .as_deref()
            .unwrap()
            .contains(BODY_MARK)
    );
    backend
        .modify_messages(
            std::slice::from_ref(&message.id),
            &LabelDelta::new(&[sys::STARRED], &[sys::UNREAD]),
        )
        .unwrap();
    backend
        .list_thread_ids(&ListThreadsRequest {
            query: Some("verification 483920".into()),
            max_results: 10,
            ..Default::default()
        })
        .unwrap();
    let text = format!(
        "From: {me}\r\nTo: grace@example.com\r\nSubject: {SUBJECT}\r\nMessage-ID: <secret-1@rumomail>\r\n\r\n{BODY_MARK}\r\n",
        me = server.email()
    );
    let draft = backend.create_draft(text.as_bytes(), None).unwrap();
    backend.delete_draft(&draft.id).unwrap();
    backend.send_message(text.as_bytes(), None).unwrap();
    assert_eq!(server.sent().len(), 1);
    cache.sync(backend).unwrap();
    if server.config().idle {
        backend
            .wait_for_push(Duration::from_millis(150), &CancelToken::new())
            .unwrap();
    }

    // Failures in the middle of work.
    server.fail_next("UID FETCH", 1, MockAction::DropMidResponse);
    let err = backend
        .get_messages(std::slice::from_ref(&message.id), MessageFormat::Full)
        .unwrap_err();
    shown.push_str(&format!("{err} {err:?}"));
    server.fail_next(
        "UID STORE",
        1,
        MockAction::Reply("NO [UNAVAILABLE] Temporary System Error".into()),
    );
    let err = backend
        .modify_messages(
            std::slice::from_ref(&message.id),
            &LabelDelta::new(&[], &[sys::STARRED]),
        )
        .unwrap_err();
    shown.push_str(&format!("{err} {err:?}"));
    // The password stops working while the app runs.
    server.drop_connections();
    server.set_login_failure(Some("[AUTHENTICATIONFAILED] Invalid credentials (Failure)"));
    let mut err = backend.profile().unwrap_err();
    if !err.needs_reauth() {
        // The first call may only have noticed the dropped connection.
        err = backend.profile().unwrap_err();
    }
    assert!(err.needs_reauth(), "{err}");
    assert!(
        matches!(&err, Error::AuthRequired { account_id: Some(id), .. } if *id == client.account.id)
    );
    shown.push_str(&format!("{err} {err:?}"));
    server.set_login_failure(None);
    backend.profile().unwrap();
    backend.close();
    client.provider.forget(&client.account).unwrap();
}

#[test]
fn no_credential_and_no_mail_content_reaches_the_logs() {
    let capture = Capture::default();
    let writer = capture.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        // A timestamp's fraction could spell one of the needles by chance.
        .without_time()
        .with_writer(move || writer.clone())
        .init();

    let b64 = base64::engine::general_purpose::STANDARD;
    let mut shown = String::new();
    let mut needles: Vec<String> = vec![
        "another-secret-pw".into(),
        "stale-token-value".into(),
        "mock-access-token".into(),
        b64.encode("another-secret-pw"),
        SUBJECT.into(),
        // (The bare six digits are not searched for: the TLS library's own
        // trace prints random bytes as hex, which spells any short number
        // sooner or later.)
        "verification 483920".into(),
        "Use 483920".into(),
        BODY_MARK.into(),
        "grace@example.com".into(),
    ];
    // Gmail (AUTH PLAIN with SASL-IR, XOAUTH2), a plain server over
    // STARTTLS-less TLS, and a bare one (LOGIN, SMTP AUTH LOGIN).
    for config in [MockConfig::gmail(), MockConfig::plain(), MockConfig::bare()] {
        let server = MockServer::start(config);
        let password = server.password().to_owned();
        let user = server.email().to_owned();
        needles.push(b64.encode(format!("\0{user}\0{password}")));
        needles.push(b64.encode(&password));
        needles.push(b64.encode(format!(
            "user={user}\u{1}auth=Bearer mock-access-token\u{1}\u{1}"
        )));
        needles.push(password);
        session(&server, &mut shown);
    }

    let logged = String::from_utf8_lossy(&capture.0.lock().unwrap()).into_owned();
    // The capture works and the session was traced.
    assert!(
        logged.contains("AUTHENTICATE <redacted>"),
        "the wire trace is on"
    );
    assert!(logged.contains("LOGIN <redacted>"));
    assert!(logged.contains("SMTP C: AUTH <redacted>"));
    assert!(logged.contains("UID FETCH"));
    assert!(
        logged.lines().count() > 200,
        "{} lines",
        logged.lines().count()
    );
    for needle in &needles {
        assert!(
            !logged.contains(needle.as_str()),
            "the log contains {needle:?}"
        );
    }
    // Neither do reports, errors or Debug output handed to the UI.
    for needle in needles
        .iter()
        .filter(|n| !n.contains("example.com") && *n != SUBJECT && *n != BODY_MARK)
    {
        assert!(
            !shown.contains(needle.as_str()),
            "a report or error contains {needle:?}"
        );
    }
    assert!(shown.contains("ImapBackend"));
}
