//! The live connection test and its error taxonomy, against the mock
//! servers: every stage, every kind of failure the add-account screen
//! explains, and the guarantees around credentials.

mod common;

use common::{provider, test_connection, tuning};
use rumomail_core::CancelToken;
use rumomail_core::account::{
    AccessTokenSource, AuthMethod, BackendProvider, ConnectionErrorKind as K, ConnectionStage as S,
    ServerEndpoint,
};
use rumomail_imap::mock::{MockAction, MockCert, MockConfig, MockServer};
use rumomail_imap::{ImapProvider, TrustRoots, Tuning};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ALL_STAGES: [S; 5] = [
    S::ImapConnect,
    S::ImapLogin,
    S::ImapMailbox,
    S::SmtpConnect,
    S::SmtpLogin,
];

#[test]
fn a_gmail_account_passes_all_five_stages() {
    let server = MockServer::gmail();
    server.seed(12, 1);
    let total = server.in_mailbox(common::ALL).len() as u64;
    let provider = provider(&server, tuning());
    let (report, stages) = test_connection(&provider, &server.request());
    assert!(report.ok(), "{report:?}");
    assert_eq!(stages, ALL_STAGES);
    assert_eq!(report.passed, ALL_STAGES);
    let profile = report.server.expect("server profile");
    assert!(profile.gmail_extensions);
    assert!(profile.condstore);
    assert!(!profile.qresync, "Gmail has CONDSTORE without QRESYNC");
    assert!(profile.idle && profile.special_use && profile.uidplus && profile.move_ext);
    assert_eq!(profile.messages_total, total);
    // The test sends nothing.
    assert!(server.sent().is_empty());
    assert!(!server.smtp_log().iter().any(|l| l.starts_with("MAIL")));
}

#[test]
fn starttls_is_used_and_nothing_secret_is_sent_before_it() {
    let server = MockServer::plain();
    let provider = provider(&server, tuning());
    let mut request = server.request();
    request.settings = server.starttls_settings();
    let (report, stages) = test_connection(&provider, &request);
    assert!(report.ok(), "{report:?}");
    assert_eq!(stages, ALL_STAGES);
    assert_eq!(server.plaintext_auth_attempts(), 0);
    assert!(server.log().iter().any(|l| l == "STARTTLS"));
    assert!(server.smtp_log().iter().any(|l| l == "STARTTLS"));
    let profile = report.server.unwrap();
    assert!(!profile.gmail_extensions);
    assert!(profile.qresync);
}

#[test]
fn a_port_without_starttls_is_refused_instead_of_used_in_the_clear() {
    let server = MockServer::start(MockConfig {
        starttls: false,
        ..MockConfig::plain()
    });
    let provider = provider(&server, tuning());
    let mut request = server.request();
    request.settings = server.starttls_settings();
    let (report, stages) = test_connection(&provider, &request);
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::ImapConnect, K::TlsUnavailable)
    );
    assert!(stages.is_empty());
    assert_eq!(server.plaintext_auth_attempts(), 0);
    assert!(
        !server
            .log()
            .iter()
            .any(|l| l.starts_with("LOGIN") || l.starts_with("AUTHENTICATE"))
    );

    // IMAP over TLS works, SMTP only offers plain text: stop there.
    request.settings.imap = server.settings().imap;
    let (report, stages) = test_connection(&provider, &request);
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::SmtpConnect, K::TlsUnavailable)
    );
    assert_eq!(stages, [S::ImapConnect, S::ImapLogin, S::ImapMailbox]);
    assert_eq!(server.plaintext_auth_attempts(), 0);
}

#[test]
fn implicit_tls_against_a_plain_text_port_is_reported_as_no_tls() {
    let server = MockServer::plain();
    let provider = provider(&server, tuning());
    let mut request = server.request();
    let plain_port = server.starttls_settings().imap.port;
    request.settings.imap = ServerEndpoint::tls(MockServer::HOST, plain_port);
    let (report, _) = test_connection(&provider, &request);
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::ImapConnect, K::TlsUnavailable)
    );
}

#[test]
fn a_wrong_password_fails_at_the_login_stage() {
    let server = MockServer::gmail();
    let provider = provider(&server, tuning());
    let mut request = server.request();
    request.password = Some(rumomail_core::account::AppPassword::new("wrongwrongwrongw"));
    let (report, stages) = test_connection(&provider, &request);
    let failure = report.failure.clone().expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::ImapLogin, K::WrongPassword)
    );
    assert_eq!(stages, [S::ImapConnect]);
    assert!(
        failure.detail.contains("Invalid credentials"),
        "{}",
        failure.detail
    );
    let shown = format!("{report:?} {request:?}");
    assert!(!shown.contains("wrongwrongwrongw"), "{shown}");
}

#[test]
fn gmails_login_refusals_are_told_apart() {
    let cases = [
        (
            "[ALERT] Application-specific password required: https://support.google.com/accounts/answer/185833 (Failure)",
            K::AppPasswordRequired,
        ),
        (
            "[ALERT] Your account is not enabled for IMAP use. Please visit your Gmail settings page and enable your account for IMAP access. (Failure)",
            K::ImapDisabled,
        ),
        (
            "[ALERT] IMAP access is disabled for your domain. Please contact your domain administrator for questions about this feature. (Failure)",
            K::ImapDisabledByAdmin,
        ),
        (
            "[ALERT] Please log in via your web browser: https://support.google.com/mail/accounts/answer/78754 (Failure)",
            K::WebLoginRequired,
        ),
        (
            "[ALERT] Too many simultaneous connections. (Failure)",
            K::ServerBusy,
        ),
        ("[UNAVAILABLE] Temporary System Error", K::ServerBusy),
        (
            "[AUTHENTICATIONFAILED] Invalid credentials (Failure)",
            K::WrongPassword,
        ),
    ];
    let server = MockServer::gmail();
    let provider = provider(&server, tuning());
    for (text, kind) in cases {
        // The password is right; the server refuses for its own reasons.
        server.set_login_failure(Some(text));
        let (report, stages) = test_connection(&provider, &server.request());
        let failure = report.failure.expect("must fail");
        assert_eq!(
            (failure.stage, failure.kind),
            (S::ImapLogin, kind),
            "{text}"
        );
        assert_eq!(stages, [S::ImapConnect], "{text}");
        assert!(!failure.detail.is_empty());
        assert!(failure.detail.chars().count() <= 300);
    }
    server.set_login_failure(None);
    assert!(test_connection(&provider, &server.request()).0.ok());
}

#[test]
fn certificates_are_always_verified() {
    // A CA the client was not told about.
    let server = MockServer::gmail();
    let strict = ImapProvider::new(
        Arc::new(rumomail_core::mcp::MemorySecretStore::new()),
        rumomail_core::config::SyncConfig::default(),
    )
    .with_trust_roots(TrustRoots::Public)
    .with_tuning(tuning());
    let (report, stages) = test_connection(&strict, &server.request());
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::ImapConnect, K::CertificateInvalid)
    );
    assert!(stages.is_empty());
    assert_eq!(
        server.count("AUTHENTICATE"),
        0,
        "no credentials after a bad certificate"
    );
    assert_eq!(server.count("LOGIN"), 0);

    for cert in [MockCert::WrongHost, MockCert::Expired] {
        let server = MockServer::start(MockConfig {
            cert,
            ..MockConfig::gmail()
        });
        // Even with the CA trusted.
        let provider = provider(&server, tuning());
        let (report, _) = test_connection(&provider, &server.request());
        let failure = report.failure.expect("must fail");
        assert_eq!(
            (failure.stage, failure.kind),
            (S::ImapConnect, K::CertificateInvalid),
            "{cert:?}: {}",
            failure.detail
        );
        assert_eq!(server.count("AUTHENTICATE"), 0);

        // The same holds for STARTTLS.
        let mut request = server.request();
        request.settings = server.starttls_settings();
        let (report, _) = test_connection(&provider, &request);
        let failure = report.failure.expect("must fail");
        assert_eq!(
            failure.kind,
            K::CertificateInvalid,
            "{cert:?} over STARTTLS"
        );
        assert_eq!(server.plaintext_auth_attempts(), 0);
    }
}

#[test]
fn a_peer_that_is_not_imap_is_a_protocol_error() {
    let server = MockServer::gmail();
    server.set_greeting(Some(b"220 mail.example ESMTP ready\r\n"));
    let provider = provider(&server, tuning());
    let (report, _) = test_connection(&provider, &server.request());
    let failure = report.failure.expect("must fail");
    assert_eq!((failure.stage, failure.kind), (S::ImapConnect, K::Protocol));

    server.set_greeting(Some(b"* BYE [UNAVAILABLE] Temporary System Error\r\n"));
    let (report, _) = test_connection(&provider, &server.request());
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::ImapConnect, K::ServerBusy)
    );
}

#[test]
fn a_silent_server_times_out_and_a_test_can_be_cancelled() {
    let server = MockServer::gmail();
    let quick = Tuning {
        io_timeout: Duration::from_millis(400),
        ..tuning()
    };
    let provider = provider(&server, quick);
    server.fail_next("AUTHENTICATE", 1, MockAction::Stall);
    let started = Instant::now();
    let (report, stages) = test_connection(&provider, &server.request());
    let failure = report.failure.expect("must fail");
    assert_eq!((failure.stage, failure.kind), (S::ImapLogin, K::Timeout));
    assert_eq!(stages, [S::ImapConnect]);
    assert!(started.elapsed() < Duration::from_secs(4));

    // Cancelled from another thread while the server says nothing.
    let patient = common::provider(&server, tuning());
    server.fail_next("AUTHENTICATE", 1, MockAction::Stall);
    let cancel = CancelToken::new();
    let canceller = {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            cancel.cancel();
        })
    };
    let started = Instant::now();
    let report = patient.test_connection(&server.request(), &cancel, &mut |_| {});
    canceller.join().unwrap();
    assert_eq!(report.failure.map(|f| f.kind), Some(K::Cancelled));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn a_dropped_connection_during_the_test_is_unreachable() {
    let server = MockServer::gmail();
    let provider = provider(&server, tuning());
    server.fail_next("LIST", 1, MockAction::Drop);
    let (report, stages) = test_connection(&provider, &server.request());
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::ImapMailbox, K::Unreachable)
    );
    assert_eq!(stages, [S::ImapConnect, S::ImapLogin]);
}

#[test]
fn gmail_with_all_mail_hidden_from_imap_says_how_to_fix_it() {
    let server = MockServer::gmail();
    server.hide_from_list(common::ALL);
    let provider = provider(&server, tuning());
    let (report, stages) = test_connection(&provider, &server.request());
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::ImapMailbox, K::MissingServerFeature)
    );
    assert!(
        failure.detail.contains("Show in IMAP"),
        "{}",
        failure.detail
    );
    assert_eq!(stages, [S::ImapConnect, S::ImapLogin]);
}

#[test]
fn smtp_failures_are_reported_after_imap_passed() {
    let server = MockServer::gmail();
    let provider = provider(&server, tuning());
    let imap_stages = [S::ImapConnect, S::ImapLogin, S::ImapMailbox];

    server.set_smtp_login_failure(Some(
        "535 5.7.8 Username and Password not accepted. For more information, go to https://support.google.com/mail/?p=BadCredentials",
    ));
    let (report, stages) = test_connection(&provider, &server.request());
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::SmtpLogin, K::SmtpRejected)
    );
    assert_eq!(
        stages,
        [S::ImapConnect, S::ImapLogin, S::ImapMailbox, S::SmtpConnect]
    );

    server.set_smtp_login_failure(Some(
        "534 5.7.9 Application-specific password required. For more information, go to https://support.google.com/mail/?p=InvalidSecondFactor",
    ));
    let (report, _) = test_connection(&provider, &server.request());
    assert_eq!(report.failure.map(|f| f.kind), Some(K::AppPasswordRequired));

    server.set_smtp_login_failure(Some(
        "454 4.7.0 Too many login attempts, please try again later.",
    ));
    let (report, _) = test_connection(&provider, &server.request());
    assert_eq!(report.failure.map(|f| f.kind), Some(K::ServerBusy));
    server.set_smtp_login_failure(None);

    server.set_smtp_greeting(Some("421 4.7.0 Try again later, closing connection."));
    let (report, stages) = test_connection(&provider, &server.request());
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::SmtpConnect, K::ServerBusy)
    );
    assert_eq!(stages, imap_stages);

    server.set_smtp_greeting(Some("* OK IMAP4rev1 Service Ready"));
    let (report, _) = test_connection(&provider, &server.request());
    let failure = report.failure.expect("must fail");
    assert_eq!((failure.stage, failure.kind), (S::SmtpConnect, K::Protocol));
    server.set_smtp_greeting(None);

    // The outgoing server on a closed port.
    let mut request = server.request();
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    request.settings.smtp = ServerEndpoint::tls(MockServer::HOST, closed);
    let (report, _) = test_connection(&provider, &request);
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::SmtpConnect, K::Unreachable)
    );
}

struct Token(&'static str);

impl AccessTokenSource for Token {
    fn access_token(&self, _email: &str) -> rumomail_core::Result<String> {
        Ok(self.0.to_owned())
    }
}

#[test]
fn xoauth2_signs_in_and_a_rejected_token_is_an_oauth_failure() {
    let server = MockServer::gmail();
    let mut request = server.request();
    request.settings.auth = AuthMethod::XOAuth2;
    request.password = None;

    let good = provider(&server, tuning()).with_oauth(Arc::new(Token("mock-access-token")));
    let (report, stages) = test_connection(&good, &request);
    assert!(report.ok(), "{report:?}");
    assert_eq!(stages, ALL_STAGES);

    let stale = provider(&server, tuning()).with_oauth(Arc::new(Token("expired-token")));
    let (report, stages) = test_connection(&stale, &request);
    let failure = report.failure.expect("must fail");
    assert_eq!(
        (failure.stage, failure.kind),
        (S::ImapLogin, K::OAuthRejected)
    );
    assert_eq!(stages, [S::ImapConnect]);
    assert!(!format!("{failure:?}").contains("expired-token"));

    // Not configured at all.
    let none = provider(&server, tuning());
    let (report, _) = test_connection(&none, &request);
    assert_eq!(report.failure.map(|f| f.kind), Some(K::OAuthRejected));
}

#[test]
fn servers_without_auth_plain_get_login_and_bare_servers_still_pass() {
    let server = MockServer::start(MockConfig::bare());
    let provider = provider(&server, tuning());
    let (report, stages) = test_connection(&provider, &server.request());
    assert!(report.ok(), "{report:?}");
    assert_eq!(stages, ALL_STAGES);
    assert_eq!(server.count("LOGIN"), 1);
    assert_eq!(server.count("AUTHENTICATE"), 0);
    let profile = report.server.unwrap();
    assert!(!profile.condstore && !profile.idle && !profile.uidplus && !profile.move_ext);
    assert!(!profile.special_use && !profile.gmail_extensions);
}
