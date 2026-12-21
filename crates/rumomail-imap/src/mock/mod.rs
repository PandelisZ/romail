//! In-process mock IMAP and SMTP servers (feature `mock`).
//!
//! Real sockets on 127.0.0.1 and real TLS, with a certificate issued by a
//! throw-away CA made at start-up, so the client under test runs exactly
//! the code it runs against a real server: the CA is added to its trust
//! roots ([`MockServer::trust`]), and certificate validation stays on.
//!
//! Two personalities: [`MockConfig::gmail`] (labels, `X-GM-EXT-1`,
//! `CONDSTORE` without `QRESYNC`, the All Mail / Trash / Spam model, the
//! server files sent mail itself) and [`MockConfig::plain`] (folders own
//! their messages, `QRESYNC`). Every extension can be switched off to
//! exercise the client's fallbacks.
//!
//! Failure injection: refused sign-ins with Gmail's wordings, a refusal,
//! a dropped connection (before or in the middle of an answer) or silence
//! for the next occurrence of a command, dropped `IDLE` connections, a
//! changed UIDVALIDITY, SMTP refusals, ports without STARTTLS, and
//! certificates that are expired or for another host.
//!
//! The test also plays "another mail client": [`MockServer::deliver`],
//! [`MockServer::set_flags`], [`MockServer::set_labels`],
//! [`MockServer::trash`], [`MockServer::expunge`] change the mailbox behind
//! the client's back.

mod imap;
pub mod mail;
mod search;
mod smtp;
mod store;

pub use mail::MockMail;
pub use store::MockMessage;

use crate::net::{IoOptions, LineIo, Wire, wire_into_tcp};
use crate::provider::TrustRoots;
use parking_lot::Mutex;
use rumomail_core::CancelToken;
use rumomail_core::account::{
    AppPassword, AuthMethod, ConnectionRequest, MailProvider, ServerEndpoint, ServerSettings,
};
use std::collections::HashMap;
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use store::{Place, Store};

/// Which certificate the servers present.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MockCert {
    /// Valid for `127.0.0.1` and `localhost`.
    Valid,
    /// Valid, but for another host name.
    WrongHost,
    /// For the right host, expired years ago.
    Expired,
}

/// How the servers behave. Start from [`MockConfig::gmail`] or
/// [`MockConfig::plain`] and switch things off.
#[derive(Clone, Debug)]
pub struct MockConfig {
    /// Gmail's model and extensions (`X-GM-EXT-1`).
    pub gmail: bool,
    pub email: String,
    pub password: String,
    /// The access token `XOAUTH2` accepts; `None` = not offered.
    pub oauth_token: Option<String>,
    pub condstore: bool,
    pub qresync: bool,
    pub idle: bool,
    pub uidplus: bool,
    pub move_ext: bool,
    pub esearch: bool,
    pub literal_plus: bool,
    pub special_use: bool,
    pub sasl_ir: bool,
    /// `AUTH=PLAIN`; without it the client has to use `LOGIN`.
    pub auth_plain: bool,
    /// Whether the STARTTLS ports offer STARTTLS.
    pub starttls: bool,
    /// Leave `UIDNEXT` out of the `SELECT` answer (allowed by RFC 3501).
    pub omit_uidnext: bool,
    pub cert: MockCert,
}

impl MockConfig {
    /// As Gmail answers: `CONDSTORE` but no `QRESYNC`.
    pub fn gmail() -> Self {
        MockConfig {
            gmail: true,
            email: "ada@gmail.com".into(),
            // The shape of a Google app password; it opens nothing.
            password: "mockmockmockmock".into(),
            oauth_token: Some("mock-access-token".into()),
            condstore: true,
            qresync: false,
            idle: true,
            uidplus: true,
            move_ext: true,
            esearch: true,
            literal_plus: true,
            special_use: true,
            sasl_ir: true,
            auth_plain: true,
            starttls: true,
            omit_uidnext: false,
            cert: MockCert::Valid,
        }
    }

    /// A standard server with every extension, `QRESYNC` included.
    pub fn plain() -> Self {
        MockConfig {
            gmail: false,
            email: "ada@example.org".into(),
            password: "correct horse battery".into(),
            oauth_token: None,
            qresync: true,
            ..Self::gmail()
        }
    }

    /// A server with none of the optional extensions.
    pub fn bare() -> Self {
        MockConfig {
            condstore: false,
            qresync: false,
            idle: false,
            uidplus: false,
            move_ext: false,
            esearch: false,
            literal_plus: false,
            special_use: false,
            sasl_ir: false,
            auth_plain: false,
            ..Self::plain()
        }
    }
}

/// What to do instead of answering a command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MockAction {
    /// Answer with this (IMAP: the text after the tag, e.g.
    /// `NO [UNAVAILABLE] Temporary system error`; SMTP: the whole reply,
    /// e.g. `451 4.3.0 Try again later`).
    Reply(String),
    /// Close the connection without answering.
    Drop,
    /// Send half of the real answer, then close (IMAP). SMTP `BODY`: accept
    /// and deliver the message, then close before the final reply (the
    /// lost-answer case of a plain SMTP send).
    DropMidResponse,
    /// Never answer.
    Stall,
}

struct Fault {
    verb: String,
    remaining: usize,
    action: MockAction,
}

/// A message the SMTP server accepted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentMail {
    pub from: String,
    pub recipients: Vec<String>,
    pub data: Vec<u8>,
}

pub(crate) struct State {
    pub store: Store,
    pub log: Vec<String>,
    pub smtp_log: Vec<String>,
    faults: Vec<Fault>,
    smtp_faults: Vec<Fault>,
    pub login_failure: Option<String>,
    pub smtp_login_failure: Option<String>,
    pub greeting: Option<Vec<u8>>,
    pub smtp_greeting: Option<String>,
    pub sent: Vec<SentMail>,
    pub plaintext_auth_attempts: usize,
    /// Mailboxes left out of `LIST` ("Show in IMAP" unticked in Gmail).
    pub hidden: Vec<String>,
}

fn take(faults: &mut Vec<Fault>, verb: &str) -> Option<MockAction> {
    let at = faults
        .iter()
        .position(|f| f.verb.eq_ignore_ascii_case(verb) && f.remaining > 0)?;
    let action = faults[at].action.clone();
    if faults[at].remaining != usize::MAX {
        faults[at].remaining -= 1;
    }
    if faults[at].remaining == 0 {
        faults.remove(at);
    }
    Some(action)
}

impl State {
    pub(crate) fn take_fault(&mut self, verb: &str) -> Option<MockAction> {
        take(&mut self.faults, verb)
    }
    pub(crate) fn take_smtp_fault(&mut self, verb: &str) -> Option<MockAction> {
        take(&mut self.smtp_faults, verb)
    }
    pub(crate) fn peek_smtp_fault(&self, verb: &str) -> Option<MockAction> {
        self.smtp_faults
            .iter()
            .find(|f| f.verb.eq_ignore_ascii_case(verb) && f.remaining > 0)
            .map(|f| f.action.clone())
    }
}

pub(crate) struct Shared {
    pub config: MockConfig,
    pub state: Mutex<State>,
    pub stop: CancelToken,
    tls: Arc<rustls::ServerConfig>,
    conns: Mutex<HashMap<u64, TcpStream>>,
    next_conn: AtomicU64,
    sessions: Mutex<Vec<JoinHandle<()>>>,
    open_imap: AtomicUsize,
    peak_imap: AtomicUsize,
    total_imap: AtomicUsize,
    /// Bumped to make every idling session hang up.
    pub idle_epoch: AtomicU64,
    pub idling: AtomicUsize,
}

impl Shared {
    fn options(&self) -> IoOptions {
        IoOptions {
            connect_timeout: Duration::from_secs(10),
            // Longer than any client keeps a connection without a NOOP.
            io_timeout: Duration::from_secs(1800),
            cancel: Some(self.stop.clone()),
        }
    }

    fn accept_tls(&self, mut tcp: TcpStream) -> std::io::Result<Box<dyn Wire>> {
        let mut conn =
            rustls::ServerConnection::new(self.tls.clone()).map_err(std::io::Error::other)?;
        tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
        while conn.is_handshaking() {
            conn.complete_io(&mut tcp)?;
        }
        Ok(Box::new(rustls::StreamOwned::new(conn, tcp)))
    }
}

#[derive(Clone, Copy)]
/// Implicit TLS, or plain text first with a STARTTLS upgrade.
enum Port {
    Imap,
    ImapUpgrade,
    Smtp,
    SmtpUpgrade,
}

fn serve(shared: Arc<Shared>, tcp: TcpStream, port: Port) {
    let options = shared.options();
    match port {
        Port::Imap | Port::ImapUpgrade => {
            let open = shared.open_imap.fetch_add(1, Ordering::SeqCst) + 1;
            shared.peak_imap.fetch_max(open, Ordering::SeqCst);
            shared.total_imap.fetch_add(1, Ordering::SeqCst);
            let io = if matches!(port, Port::Imap) {
                shared
                    .accept_tls(tcp)
                    .ok()
                    .map(|w| LineIo::new(w, &options))
            } else {
                imap::plaintext_phase(&shared, LineIo::new(Box::new(tcp), &options))
                    .and_then(|io| wire_into_tcp(io.into_wire()))
                    .and_then(|tcp| shared.accept_tls(tcp).ok())
                    .map(|w| LineIo::new(w, &options))
            };
            if let Some(io) = io {
                let mut session = imap::Session::new(shared.clone(), io);
                let _ = session.run();
                session.shutdown();
            }
            shared.open_imap.fetch_sub(1, Ordering::SeqCst);
        }
        Port::Smtp => {
            if let Ok(wire) = shared.accept_tls(tcp) {
                let mut session =
                    smtp::Session::new(shared.clone(), LineIo::new(wire, &options), true);
                let _ = session.run(true);
                session.io.shutdown();
            }
        }
        Port::SmtpUpgrade => {
            let mut plain =
                smtp::Session::new(shared.clone(), LineIo::new(Box::new(tcp), &options), false);
            match plain.run(true) {
                Ok(true) => {
                    let upgraded = wire_into_tcp(plain.io.into_wire())
                        .and_then(|tcp| shared.accept_tls(tcp).ok());
                    if let Some(wire) = upgraded {
                        let mut session =
                            smtp::Session::new(shared.clone(), LineIo::new(wire, &options), true);
                        let _ = session.run(false);
                        session.io.shutdown();
                    }
                }
                _ => plain.io.shutdown(),
            }
        }
    }
}

fn listen(shared: Arc<Shared>, listener: TcpListener, port: Port) -> JoinHandle<()> {
    std::thread::spawn(move || {
        while !shared.stop.is_cancelled() {
            match listener.accept() {
                Ok((tcp, _)) => {
                    let _ = tcp.set_nonblocking(false);
                    let _ = tcp.set_nodelay(true);
                    let id = shared.next_conn.fetch_add(1, Ordering::SeqCst);
                    if let Ok(clone) = tcp.try_clone() {
                        shared.conns.lock().insert(id, clone);
                    }
                    let for_session = shared.clone();
                    let handle = std::thread::spawn(move || {
                        serve(for_session.clone(), tcp, port);
                        for_session.conns.lock().remove(&id);
                    });
                    let mut sessions = shared.sessions.lock();
                    sessions.retain(|h| !h.is_finished());
                    sessions.push(handle);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(3));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    })
}

/// The CA certificate (DER) and a server configuration presenting a
/// certificate it issued.
fn make_tls(kind: MockCert) -> (Vec<u8>, Arc<rustls::ServerConfig>) {
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
        KeyUsagePurpose,
    };
    let ca_key = KeyPair::generate().expect("generate the CA key");
    let mut ca = CertificateParams::new(Vec::<String>::new()).expect("CA parameters");
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, "RumoMail mock CA (tests only)");
    ca.distinguished_name = name;
    let ca_cert = ca.self_signed(&ca_key).expect("sign the CA");

    let names: Vec<String> = match kind {
        MockCert::WrongHost => vec!["mail.elsewhere.example".into()],
        _ => vec!["127.0.0.1".into(), "localhost".into()],
    };
    let leaf_key = KeyPair::generate().expect("generate the server key");
    let mut leaf = CertificateParams::new(names).expect("server certificate parameters");
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, "RumoMail mock mail server");
    leaf.distinguished_name = name;
    if kind == MockCert::Expired {
        leaf.not_before = rcgen::date_time_ymd(2019, 1, 1);
        leaf.not_after = rcgen::date_time_ymd(2020, 1, 1);
    }
    let issuer = Issuer::from_params(&ca, &ca_key);
    let leaf_cert = leaf
        .signed_by(&leaf_key, &issuer)
        .expect("sign the server certificate");

    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let key = rustls_pki_types::PrivateKeyDer::Pkcs8(leaf_key.serialize_der().into());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("TLS versions")
        .with_no_client_auth()
        .with_single_cert(vec![leaf_cert.der().clone()], key)
        .expect("server certificate");
    (ca_cert.der().to_vec(), Arc::new(config))
}

/// The running servers. Dropping it stops them and waits for every thread.
pub struct MockServer {
    shared: Arc<Shared>,
    listeners: Vec<JoinHandle<()>>,
    ca: Vec<u8>,
    imap_port: u16,
    imap_starttls_port: u16,
    smtp_port: u16,
    smtp_starttls_port: u16,
}

impl MockServer {
    pub fn gmail() -> Self {
        Self::start(MockConfig::gmail())
    }

    pub fn plain() -> Self {
        Self::start(MockConfig::plain())
    }

    pub fn start(config: MockConfig) -> Self {
        let (ca, tls) = make_tls(config.cert);
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                store: Store::new(config.gmail, '/'),
                log: Vec::new(),
                smtp_log: Vec::new(),
                faults: Vec::new(),
                smtp_faults: Vec::new(),
                login_failure: None,
                smtp_login_failure: None,
                greeting: None,
                smtp_greeting: None,
                sent: Vec::new(),
                plaintext_auth_attempts: 0,
                hidden: Vec::new(),
            }),
            config,
            stop: CancelToken::new(),
            tls,
            conns: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            sessions: Mutex::new(Vec::new()),
            open_imap: AtomicUsize::new(0),
            peak_imap: AtomicUsize::new(0),
            total_imap: AtomicUsize::new(0),
            idle_epoch: AtomicU64::new(0),
            idling: AtomicUsize::new(0),
        });
        let mut listeners = Vec::new();
        let mut ports = [0u16; 4];
        for (i, port) in [Port::Imap, Port::ImapUpgrade, Port::Smtp, Port::SmtpUpgrade]
            .into_iter()
            .enumerate()
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
            listener
                .set_nonblocking(true)
                .expect("non-blocking listener");
            ports[i] = listener.local_addr().expect("listener address").port();
            listeners.push(listen(shared.clone(), listener, port));
        }
        MockServer {
            shared,
            listeners,
            ca,
            imap_port: ports[0],
            imap_starttls_port: ports[1],
            smtp_port: ports[2],
            smtp_starttls_port: ports[3],
        }
    }

    // ----- how to reach it -----------------------------------------------------

    pub fn config(&self) -> &MockConfig {
        &self.shared.config
    }

    pub fn email(&self) -> &str {
        &self.shared.config.email
    }

    pub fn password(&self) -> &str {
        &self.shared.config.password
    }

    /// The mock CA, DER.
    pub fn ca_der(&self) -> Vec<u8> {
        self.ca.clone()
    }

    /// Trust roots for the client: the public ones plus the mock CA.
    pub fn trust(&self) -> TrustRoots {
        TrustRoots::PublicAnd(vec![self.ca.clone()])
    }

    pub const HOST: &'static str = "127.0.0.1";

    fn provider(&self) -> MailProvider {
        if self.shared.config.gmail {
            MailProvider::Gmail
        } else {
            MailProvider::Other
        }
    }

    /// Implicit TLS for both IMAP and SMTP.
    pub fn settings(&self) -> ServerSettings {
        ServerSettings {
            provider: self.provider(),
            imap: ServerEndpoint::tls(Self::HOST, self.imap_port),
            smtp: ServerEndpoint::tls(Self::HOST, self.smtp_port),
            username: self.shared.config.email.clone(),
            auth: AuthMethod::Password,
        }
    }

    /// STARTTLS for both IMAP and SMTP.
    pub fn starttls_settings(&self) -> ServerSettings {
        ServerSettings {
            imap: ServerEndpoint::starttls(Self::HOST, self.imap_starttls_port),
            smtp: ServerEndpoint::starttls(Self::HOST, self.smtp_starttls_port),
            ..self.settings()
        }
    }

    /// A connection request with the right password.
    pub fn request(&self) -> ConnectionRequest {
        ConnectionRequest {
            email: self.shared.config.email.clone(),
            display_name: String::new(),
            settings: self.settings(),
            password: Some(AppPassword::new(self.shared.config.password.clone())),
        }
    }

    // ----- the mailbox, as another client would change it ----------------------

    /// New mail in the Inbox, unread. Returns the server's message id.
    pub fn deliver(&self, mail: &MockMail) -> u64 {
        self.put("INBOX", mail, &[])
    }

    /// Store a message in `mailbox` (as `APPEND` does).
    pub fn put(&self, mailbox: &str, mail: &MockMail, flags: &[&str]) -> u64 {
        let mut st = self.shared.state.lock();
        if !st.store.boxes.contains_key(mailbox) {
            st.store.create(mailbox);
        }
        let flags: Vec<String> = flags.iter().map(|f| (*f).to_owned()).collect();
        st.store
            .append(mailbox, mail.to_rfc822(), &flags, mail.date)
            .map(|(id, _)| id)
            .expect("the mailbox accepts messages")
    }

    /// Gmail: a message in All Mail with exactly these labels (`\Inbox`,
    /// `\Sent`, `\Draft`, `\Important`, or a user label) and flags.
    pub fn put_labelled(&self, mail: &MockMail, labels: &[&str], flags: &[&str]) -> u64 {
        assert!(
            self.shared.config.gmail,
            "labels need the Gmail personality"
        );
        self.shared
            .state
            .lock()
            .store
            .insert_gmail(mail.to_rfc822(), labels, flags, mail.date)
    }

    pub fn set_flags(&self, id: u64, add: &[&str], remove: &[&str]) {
        let own = |list: &[&str]| -> Vec<String> { list.iter().map(|f| (*f).to_owned()).collect() };
        self.shared
            .state
            .lock()
            .store
            .change_flags(id, &own(add), &own(remove));
    }

    /// Gmail: add and remove labels.
    pub fn set_labels(&self, id: u64, add: &[&str], remove: &[&str]) {
        let own = |list: &[&str]| -> Vec<String> { list.iter().map(|f| (*f).to_owned()).collect() };
        self.shared
            .state
            .lock()
            .store
            .change_labels(id, &own(add), &own(remove));
    }

    /// Move a message to the Trash.
    pub fn trash(&self, id: u64) {
        let mut st = self.shared.state.lock();
        if st.store.gmail {
            st.store.set_place(id, Place::Trash);
        } else if let Some((mailbox, uid)) = st
            .store
            .msgs
            .get(&id)
            .and_then(|m| m.uids.iter().next().map(|(n, u)| (n.clone(), *u)))
        {
            st.store.move_to(&mailbox, uid, "Trash");
        }
    }

    /// Delete a message for good.
    pub fn expunge(&self, id: u64) {
        self.shared.state.lock().store.destroy(id);
    }

    pub fn create_mailbox(&self, name: &str) -> bool {
        self.shared.state.lock().store.create(name)
    }

    /// Leave `mailbox` out of `LIST`, as Gmail does for a folder whose
    /// "Show in IMAP" box is unticked.
    pub fn hide_from_list(&self, mailbox: &str) {
        self.shared.state.lock().hidden.push(mailbox.to_owned());
    }

    /// Give `mailbox` a new UIDVALIDITY and new UIDs, and hang up on every
    /// client, as a server does after rebuilding a mailbox.
    pub fn renumber(&self, mailbox: &str) {
        self.shared.state.lock().store.renumber(mailbox);
        self.drop_connections();
    }

    pub fn messages(&self) -> Vec<MockMessage> {
        self.shared.state.lock().store.all_messages()
    }

    pub fn message(&self, id: u64) -> Option<MockMessage> {
        self.shared.state.lock().store.describe(id)
    }

    /// Messages whose `Message-ID` header is `message_id`.
    pub fn by_message_id(&self, message_id: &str) -> Vec<MockMessage> {
        self.messages()
            .into_iter()
            .filter(|m| m.message_id.as_deref() == Some(message_id))
            .collect()
    }

    /// The stored bytes of a message.
    pub fn raw(&self, id: u64) -> Option<Vec<u8>> {
        self.shared
            .state
            .lock()
            .store
            .msgs
            .get(&id)
            .map(|m| m.raw.to_vec())
    }

    /// Messages visible in `mailbox`, in UID order.
    pub fn in_mailbox(&self, mailbox: &str) -> Vec<MockMessage> {
        let st = self.shared.state.lock();
        st.store
            .boxes
            .get(mailbox)
            .map(|m| {
                m.entries
                    .values()
                    .filter_map(|slot| st.store.describe(slot.id))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn mailboxes(&self) -> Vec<String> {
        self.shared
            .state
            .lock()
            .store
            .boxes
            .keys()
            .cloned()
            .collect()
    }

    // ----- failure injection ---------------------------------------------------

    /// The next `times` occurrences of the IMAP command `verb` (`SELECT`,
    /// `UID FETCH`, …) get `action` instead of an answer.
    pub fn fail_next(&self, verb: &str, times: usize, action: MockAction) {
        self.shared.state.lock().faults.push(Fault {
            verb: verb.to_owned(),
            remaining: times,
            action,
        });
    }

    /// As [`fail_next`](Self::fail_next) for SMTP commands (`EHLO`, `AUTH`,
    /// `MAIL`, `RCPT`, `DATA`; `BODY` = after the message was transmitted;
    /// see [`MockAction::DropMidResponse`] for a delivered message whose
    /// answer is lost).
    pub fn smtp_fail_next(&self, verb: &str, times: usize, action: MockAction) {
        self.shared.state.lock().smtp_faults.push(Fault {
            verb: verb.to_owned(),
            remaining: times,
            action,
        });
    }

    /// Refuse every IMAP sign-in with `NO <text>` (even with the right
    /// password); `None` restores normal checking.
    pub fn set_login_failure(&self, text: Option<&str>) {
        self.shared.state.lock().login_failure = text.map(str::to_owned);
    }

    /// Refuse every SMTP sign-in with this whole reply (`535 5.7.8 …`).
    pub fn set_smtp_login_failure(&self, reply: Option<&str>) {
        self.shared.state.lock().smtp_login_failure = reply.map(str::to_owned);
    }

    /// Replace the IMAP greeting (bytes, with the line break).
    pub fn set_greeting(&self, greeting: Option<&[u8]>) {
        self.shared.state.lock().greeting = greeting.map(<[u8]>::to_vec);
    }

    /// Replace the SMTP greeting (one line, without the line break).
    pub fn set_smtp_greeting(&self, greeting: Option<&str>) {
        self.shared.state.lock().smtp_greeting = greeting.map(str::to_owned);
    }

    pub fn clear_faults(&self) {
        let mut st = self.shared.state.lock();
        st.faults.clear();
        st.smtp_faults.clear();
        st.login_failure = None;
        st.smtp_login_failure = None;
        st.greeting = None;
        st.smtp_greeting = None;
    }

    /// Hang up on every connection that is in `IDLE`.
    pub fn drop_idle(&self) {
        self.shared.idle_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Hang up on every connection.
    pub fn drop_connections(&self) {
        self.shared.idle_epoch.fetch_add(1, Ordering::SeqCst);
        for tcp in self.shared.conns.lock().values() {
            let _ = tcp.shutdown(std::net::Shutdown::Both);
        }
    }

    // ----- what the servers saw ------------------------------------------------

    /// IMAP commands received, oldest first (`LOGIN` / `AUTHENTICATE`
    /// without their arguments).
    pub fn log(&self) -> Vec<String> {
        self.shared.state.lock().log.clone()
    }

    pub fn clear_log(&self) {
        let mut st = self.shared.state.lock();
        st.log.clear();
        st.smtp_log.clear();
    }

    /// How many logged IMAP commands start with `prefix`.
    pub fn count(&self, prefix: &str) -> usize {
        self.shared
            .state
            .lock()
            .log
            .iter()
            .filter(|l| {
                l.to_ascii_uppercase()
                    .starts_with(&prefix.to_ascii_uppercase())
            })
            .count()
    }

    pub fn smtp_log(&self) -> Vec<String> {
        self.shared.state.lock().smtp_log.clone()
    }

    /// Messages accepted for delivery.
    pub fn sent(&self) -> Vec<SentMail> {
        self.shared.state.lock().sent.clone()
    }

    /// Sign-in attempts on an unencrypted connection (must stay 0).
    pub fn plaintext_auth_attempts(&self) -> usize {
        self.shared.state.lock().plaintext_auth_attempts
    }

    pub fn imap_connections_open(&self) -> usize {
        self.shared.open_imap.load(Ordering::SeqCst)
    }

    pub fn imap_connections_peak(&self) -> usize {
        self.shared.peak_imap.load(Ordering::SeqCst)
    }

    pub fn imap_connections_total(&self) -> usize {
        self.shared.total_imap.load(Ordering::SeqCst)
    }

    /// Connections currently in `IDLE`.
    pub fn idling(&self) -> usize {
        self.shared.idling.load(Ordering::SeqCst)
    }

    // ----- datasets ------------------------------------------------------------

    /// Fill the mailbox with `threads` conversations, the same for the same
    /// `seed`. Conversation 0 is the most recent one (and has the highest
    /// UIDs). Returns the ids of the stored messages, oldest first.
    pub fn seed(&self, threads: usize, seed: u64) -> Vec<u64> {
        const PEOPLE: &[(&str, &str)] = &[
            ("Grace Hopper", "grace@navy.example"),
            ("Linus Lindqvist", "linus@kernel.example"),
            ("Élodie Marchand", "elodie@atelier.example"),
            ("Kenji Watanabe", "kenji@studio.example"),
            ("Priya Raman", "priya@lab.example"),
            ("Tomás Ortega", "tomas@cafe.example"),
            ("Airline Receipts", "no-reply@air.example"),
            ("Weekly Digest", "digest@news.example"),
        ];
        const TOPICS: &[&str] = &[
            "Quarterly plan",
            "Lunch on Thursday?",
            "Invoice",
            "Café menu — spring",
            "Trip itinerary",
            "Design review notes",
            "Your receipt",
            "This week in systems",
            "Contract draft",
            "Photos from the offsite",
        ];
        const LABELS: &[&str] = &["Work", "Receipts", "Travel"];
        let gmail = self.shared.config.gmail;
        let me = self.shared.config.email.clone();
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |bound: u64| {
            // xorshift64*
            rng ^= rng >> 12;
            rng ^= rng << 25;
            rng ^= rng >> 27;
            (rng.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) % bound.max(1)
        };
        let base: i64 = 1_797_000_000;
        let mut ids = Vec::new();
        // Oldest first, so that UIDs rise with the date as they do in a
        // mailbox that filled up over time.
        for t in (0..threads).rev() {
            let (name, address) = PEOPLE[next(PEOPLE.len() as u64) as usize];
            let topic = TOPICS[next(TOPICS.len() as u64) as usize];
            let subject = format!("{topic} #{}", threads - t);
            let length = 1 + next(3) as usize;
            let in_inbox = next(10) < 7;
            let label = (next(10) < 4).then(|| LABELS[next(LABELS.len() as u64) as usize]);
            let unread = next(10) < 4;
            let starred = next(10) < 1;
            let when = base - (t as i64) * 3_600;
            let mut previous: Option<MockMail> = None;
            for m in 0..length {
                let from_me = m % 2 == 1;
                let body = format!(
                    "Hello,\n\nthis is message {} of the conversation about {}.\nIt has {} lines.\n\nRegards\n",
                    m + 1,
                    topic.to_lowercase(),
                    3 + next(5)
                );
                let mut mail = if from_me {
                    MockMail::new(("Ada", &me), address, &format!("Re: {subject}"), &body)
                } else if m == 0 {
                    MockMail::new((name, address), &me, &subject, &body)
                } else {
                    MockMail::new((name, address), &me, &format!("Re: {subject}"), &body)
                };
                mail = mail
                    .with_id(&format!("<seed-{seed}-{t}-{m}@mock.example>"))
                    .at(when - ((length - m) as i64) * 60);
                if let Some(parent) = &previous {
                    mail = mail.reply_to(parent);
                }
                if next(10) < 2 {
                    mail = mail.with_html(&format!(
                        "<html><body><p>Hello,</p><p>message <b>{}</b> about {}.</p></body></html>",
                        m + 1,
                        topic.to_lowercase()
                    ));
                }
                if next(10) < 1 {
                    mail = mail.with_attachment("notes.txt", "text/plain", b"attached notes\n");
                }
                if address.starts_with("digest@") || address.starts_with("no-reply@") {
                    mail.list_unsubscribe = Some(format!(
                        "<https://news.example/unsubscribe?u={t}>, <mailto:leave@news.example>"
                    ));
                }
                let last = m + 1 == length;
                let mut flags: Vec<&str> = Vec::new();
                if from_me || !(unread && last) {
                    flags.push("\\Seen");
                }
                if starred && last {
                    flags.push("\\Flagged");
                }
                let id = if gmail {
                    let mut labels: Vec<&str> = Vec::new();
                    if from_me {
                        labels.push("\\Sent");
                    } else if in_inbox {
                        labels.push("\\Inbox");
                    }
                    labels.extend(label);
                    self.put_labelled(&mail, &labels, &flags)
                } else {
                    let folder = if from_me {
                        "Sent"
                    } else if in_inbox {
                        "INBOX"
                    } else {
                        label.unwrap_or("Archive")
                    };
                    self.put(folder, &mail, &flags)
                };
                ids.push(id);
                previous = Some(mail);
            }
        }
        ids
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.shared.stop.cancel();
        self.drop_connections();
        for handle in self.listeners.drain(..) {
            let _ = handle.join();
        }
        // A session accepted just before the listeners stopped.
        self.drop_connections();
        let sessions: Vec<JoinHandle<()>> = std::mem::take(&mut *self.shared.sessions.lock());
        for handle in sessions {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seeding_is_deterministic_and_newest_first() {
        let a = MockServer::gmail();
        let b = MockServer::gmail();
        let ids_a = a.seed(40, 7);
        let ids_b = b.seed(40, 7);
        assert_eq!(ids_a.len(), ids_b.len());
        let describe = |s: &MockServer| -> Vec<(Option<String>, Vec<String>, Vec<String>)> {
            s.messages()
                .into_iter()
                .map(|m| (m.message_id, m.flags, m.labels))
                .collect()
        };
        assert_eq!(describe(&a), describe(&b));
        assert!(ids_a.len() >= 40);
        let other = MockServer::gmail();
        other.seed(40, 8);
        assert_ne!(describe(&a), describe(&other));
        // Conversations stay together.
        let first = a.by_message_id("<seed-7-0-0@mock.example>");
        assert_eq!(first.len(), 1);
        if let Some(reply) = a.by_message_id("<seed-7-0-1@mock.example>").first() {
            assert_eq!(reply.thread_id, first[0].thread_id);
        }
    }

    #[test]
    fn faults_are_consumed_in_order() {
        let server = MockServer::plain();
        server.fail_next("SELECT", 2, MockAction::Reply("NO nope".into()));
        let mut st = server.shared.state.lock();
        assert_eq!(st.take_fault("NOOP"), None);
        assert_eq!(
            st.take_fault("select"),
            Some(MockAction::Reply("NO nope".into()))
        );
        assert!(st.take_fault("SELECT").is_some());
        assert_eq!(st.take_fault("SELECT"), None);
    }
}
