//! An in-process mock of Google's OAuth endpoints and the Gmail REST API,
//! for tests and `rumomail --demo`. Nothing here talks to the internet and no
//! real credentials are involved.
//!
//! * [`MockGmail`]: the HTTP server (binds `127.0.0.1` on an ephemeral
//!   port). It implements every endpoint [`crate::GmailClient`] and
//!   [`crate::oauth::OAuthClient`] use, keeps a history log per mailbox, and
//!   has hooks to deliver mail, expire tokens/history and inject failures.
//! * [`SeedOptions`] / [`MockGmail::seed_account`]: a deterministic,
//!   realistic mailbox generator.
//! * [`MemoryStore`]: an in-memory [`rumomail_core::store::MailStore`].

mod search;
mod seed;
mod state;
mod store;

pub use seed::SeedOptions;
pub use store::MemoryStore;

use crate::http::{Http, Method, Payload};
use crate::oauth::Pkce;
use crate::util::{b64url_decode, random_token};
use parking_lot::Mutex;
use rumomail_core::backend::OAuthTokens;
use rumomail_core::config::{AppConfig, GoogleConfig};
use rumomail_core::{Address, Error, Result, Timestamp};
use serde_json::{Value, json};
use state::{ApiResult, Mailbox, MockAttachment, MockMessage};
use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

/// The client id the mock hands to the app. Obviously not a Google one.
pub const MOCK_CLIENT_ID: &str = "rumomail-mock-client.apps.invalid";
const SERVER_THREADS: usize = 6;
const MAX_BODY_BYTES: u64 = 64 * 1024 * 1024;

/// One request the server saw (after fault injection was decided).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestRecord {
    pub method: String,
    pub path: String,
    pub query: String,
    /// The status the server answered with.
    pub status: u16,
}

/// A file attached to a message delivered with [`MockGmail::deliver`].
#[derive(Clone, Debug)]
pub struct MockFile {
    pub filename: String,
    pub mime_type: String,
    pub data: Vec<u8>,
    pub inline: bool,
    pub content_id: Option<String>,
}

impl MockFile {
    pub fn new(filename: &str, mime_type: &str, data: Vec<u8>) -> Self {
        MockFile {
            filename: filename.to_owned(),
            mime_type: mime_type.to_owned(),
            data,
            inline: false,
            content_id: None,
        }
    }
}

/// Mail to put into a mock mailbox, as if it had just arrived.
#[derive(Clone, Debug)]
pub struct IncomingMail {
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub subject: String,
    pub plain: Option<String>,
    pub html: Option<String>,
    /// Put the message in this existing thread (a reply).
    pub thread_id: Option<String>,
    /// Defaults to `INBOX` + `UNREAD`.
    pub labels: Vec<String>,
    pub attachments: Vec<MockFile>,
    /// Defaults to now.
    pub date: Option<Timestamp>,
    /// Raw `List-Unsubscribe` header value.
    pub list_unsubscribe: Option<String>,
    /// Raw `List-Unsubscribe-Post` header value.
    pub list_unsubscribe_post: Option<String>,
}

impl IncomingMail {
    pub fn new(from: Address, subject: &str, plain: &str) -> Self {
        IncomingMail {
            from,
            to: Vec::new(),
            cc: Vec::new(),
            subject: subject.to_owned(),
            plain: Some(plain.to_owned()),
            html: None,
            thread_id: None,
            labels: vec!["INBOX".into(), "UNREAD".into()],
            attachments: Vec::new(),
            date: None,
            list_unsubscribe: None,
            list_unsubscribe_post: None,
        }
    }

    /// Set the `List-Unsubscribe` header (e.g. `"<https://x/u>, <mailto:u@x>"`).
    pub fn list_unsubscribe(mut self, value: &str) -> Self {
        self.list_unsubscribe = Some(value.to_owned());
        self
    }

    /// Add `List-Unsubscribe-Post: List-Unsubscribe=One-Click` (RFC 8058).
    pub fn one_click(mut self) -> Self {
        self.list_unsubscribe_post = Some("List-Unsubscribe=One-Click".to_owned());
        self
    }

    pub fn to(mut self, to: Address) -> Self {
        self.to.push(to);
        self
    }

    pub fn cc(mut self, cc: Address) -> Self {
        self.cc.push(cc);
        self
    }

    pub fn html(mut self, html: &str) -> Self {
        self.html = Some(html.to_owned());
        self
    }

    pub fn html_only(mut self, html: &str) -> Self {
        self.html = Some(html.to_owned());
        self.plain = None;
        self
    }

    pub fn in_thread(mut self, thread_id: &str) -> Self {
        self.thread_id = Some(thread_id.to_owned());
        self
    }

    pub fn labels(mut self, labels: &[&str]) -> Self {
        self.labels = labels.iter().map(|l| (*l).to_owned()).collect();
        self
    }

    pub fn attach(mut self, file: MockFile) -> Self {
        self.attachments.push(file);
        self
    }

    pub fn at(mut self, date: Timestamp) -> Self {
        self.date = Some(date);
        self
    }
}

/// A read-only copy of a label in a mock mailbox, for assertions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelSnapshot {
    pub id: String,
    pub name: String,
    pub system: bool,
    /// `(backgroundColor, textColor)`.
    pub color: Option<(String, String)>,
    pub show_in_sidebar: bool,
}

/// A read-only copy of a message in a mock mailbox, for assertions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageSnapshot {
    pub id: String,
    pub thread_id: String,
    pub labels: Vec<String>,
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub reply_to: Vec<Address>,
    pub subject: String,
    pub message_id: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub plain: Option<String>,
    pub html: Option<String>,
    /// `(filename, mime type, bytes)`.
    pub attachments: Vec<(String, String, Vec<u8>)>,
    pub date: Timestamp,
}

impl MessageSnapshot {
    pub fn has_label(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }
}

fn snapshot(message: &MockMessage) -> MessageSnapshot {
    MessageSnapshot {
        id: message.id.clone(),
        thread_id: message.thread_id.clone(),
        labels: message.label_ids.clone(),
        from: message.from.clone(),
        to: message.to.clone(),
        cc: message.cc.clone(),
        bcc: message.bcc.clone(),
        reply_to: message.reply_to.clone(),
        subject: message.subject.clone(),
        message_id: message.message_id.clone(),
        in_reply_to: message.in_reply_to.clone(),
        references: message.references.clone(),
        plain: message.plain.clone(),
        html: message.html.clone(),
        attachments: message
            .attachments
            .iter()
            .map(|a| (a.filename.clone(), a.mime_type.clone(), a.data.clone()))
            .collect(),
        date: Timestamp(message.internal_date),
    }
}

struct AuthCode {
    email: String,
    challenge: String,
    redirect_uri: String,
    client_id: String,
    scope: String,
}

struct Fault {
    /// Substring of the path; with a trailing `$`, a suffix of the path.
    pattern: String,
    status: u16,
    retry_after: Option<u64>,
    /// Matching requests to let through before the fault starts firing.
    skip: u32,
    remaining: u32,
}

fn path_matches(pattern: &str, path: &str) -> bool {
    match pattern.strip_suffix('$') {
        Some(suffix) => path.ends_with(suffix),
        None => path.contains(pattern),
    }
}

struct State {
    /// Keyed by lower-case address, in insertion order via `order`.
    mailboxes: HashMap<String, Mailbox>,
    order: Vec<String>,
    auth_codes: HashMap<String, AuthCode>,
    /// Access token -> (address, expiry).
    access_tokens: HashMap<String, (String, Timestamp)>,
    /// Refresh token -> address.
    refresh_tokens: HashMap<String, String>,
    next_logins: VecDeque<String>,
    faults: Vec<Fault>,
    requests: Vec<RequestRecord>,
    token_ttl_secs: u64,
    latency: Duration,
    /// Scopes of tokens that were issued with fewer than the default scopes
    /// (access and refresh tokens alike). Tokens not listed have them all.
    token_scopes: HashMap<String, String>,
    /// Requests received by the unsubscribe endpoints.
    unsubscribes: Vec<UnsubscribeRecord>,
    /// Status the one-click endpoint answers with (default 200).
    unsubscribe_status: u16,
}

/// One request received by the mock's list-unsubscribe endpoint
/// (`/unsubscribe/...`), with what a privacy review wants to know about it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsubscribeRecord {
    pub method: String,
    pub path: String,
    pub query: String,
    pub content_type: String,
    pub body: String,
    /// The request carried a `Cookie` header.
    pub had_cookie: bool,
    /// The request carried an `Authorization` header.
    pub had_authorization: bool,
    pub user_agent: String,
}

/// Headers `route` needs beyond the bearer token.
struct Extras {
    cookie: bool,
    authorization: bool,
    user_agent: String,
}

struct Shared {
    server: tiny_http::Server,
    base_url: String,
    state: Mutex<State>,
    stop: AtomicBool,
}

/// The mock server. Dropping it stops the server threads.
pub struct MockGmail {
    shared: Arc<Shared>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    headers: Vec<(String, String)>,
}

impl Reply {
    fn json(status: u16, value: &Value) -> Reply {
        Reply {
            status,
            content_type: "application/json; charset=UTF-8",
            body: serde_json::to_vec(value).unwrap_or_default(),
            headers: Vec::new(),
        }
    }

    fn empty() -> Reply {
        Reply {
            status: 204,
            content_type: "application/json; charset=UTF-8",
            body: Vec::new(),
            headers: Vec::new(),
        }
    }

    fn html(status: u16, html: String) -> Reply {
        Reply {
            status,
            content_type: "text/html; charset=utf-8",
            body: html.into_bytes(),
            headers: Vec::new(),
        }
    }

    fn redirect(location: String) -> Reply {
        Reply {
            status: 302,
            content_type: "text/plain",
            body: Vec::new(),
            headers: vec![("Location".into(), location)],
        }
    }

    /// Google's JSON error envelope.
    fn api_error(status: u16, message: &str) -> Reply {
        let (reason, text) = match status {
            400 => ("invalidArgument", "INVALID_ARGUMENT"),
            401 => ("authError", "UNAUTHENTICATED"),
            403 => ("forbidden", "PERMISSION_DENIED"),
            404 => ("notFound", "NOT_FOUND"),
            409 => ("aborted", "ABORTED"),
            429 => ("rateLimitExceeded", "RESOURCE_EXHAUSTED"),
            _ => ("backendError", "INTERNAL"),
        };
        Reply::json(
            status,
            &json!({"error": {
                "code": status,
                "message": message,
                "errors": [{"message": message, "domain": "global", "reason": reason}],
                "status": text,
            }}),
        )
    }

    fn oauth_error(code: &str, description: &str) -> Reply {
        Reply::json(
            400,
            &json!({"error": code, "error_description": description}),
        )
    }
}

impl From<(u16, String)> for Reply {
    fn from((status, message): (u16, String)) -> Reply {
        Reply::api_error(status, &message)
    }
}

fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn query_map(query: &str) -> Vec<(String, String)> {
    url::form_urlencoded::parse(query.as_bytes())
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

fn first<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn all(pairs: &[(String, String)], key: &str) -> Vec<String> {
    pairs
        .iter()
        .filter(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .collect()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() || from > haystack.len() - needle.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

/// Split a `multipart/related` upload into its JSON metadata and the raw
/// message.
fn parse_multipart(content_type: &str, body: &[u8]) -> Option<(Value, Vec<u8>)> {
    let boundary = content_type
        .split(';')
        .filter_map(|p| p.trim().strip_prefix("boundary="))
        .next()?
        .trim_matches('"');
    let delimiter = format!("--{boundary}").into_bytes();
    let next = [b"\r\n".as_slice(), &delimiter].concat();
    let first_start = find(body, &delimiter, 0)? + delimiter.len();
    let first_body = find(body, b"\r\n\r\n", first_start)? + 4;
    let first_end = find(body, &next, first_body)?;
    let metadata: Value = serde_json::from_slice(&body[first_body..first_end]).ok()?;
    let second_start = first_end + next.len();
    let second_body = find(body, b"\r\n\r\n", second_start)? + 4;
    let closing = [b"\r\n".as_slice(), &delimiter, b"--"].concat();
    // The message itself may contain boundaries of its own; ours is last.
    let mut second_end = None;
    let mut from = second_body;
    while let Some(at) = find(body, &closing, from) {
        second_end = Some(at);
        from = at + 1;
    }
    Some((metadata, body[second_body..second_end?].to_vec()))
}

impl MockGmail {
    /// Start a server on `127.0.0.1` with an ephemeral port.
    pub fn start() -> Result<MockGmail> {
        let server = tiny_http::Server::http("127.0.0.1:0")
            .map_err(|e| Error::Internal(format!("cannot start the mock server: {e}")))?;
        let port = server
            .server_addr()
            .to_ip()
            .map(|a| a.port())
            .ok_or_else(|| Error::Internal("mock server has no TCP address".into()))?;
        let shared = Arc::new(Shared {
            server,
            base_url: format!("http://127.0.0.1:{port}"),
            state: Mutex::new(State {
                mailboxes: HashMap::new(),
                order: Vec::new(),
                auth_codes: HashMap::new(),
                access_tokens: HashMap::new(),
                refresh_tokens: HashMap::new(),
                next_logins: VecDeque::new(),
                faults: Vec::new(),
                requests: Vec::new(),
                token_ttl_secs: 3600,
                latency: Duration::ZERO,
                token_scopes: HashMap::new(),
                unsubscribes: Vec::new(),
                unsubscribe_status: 200,
            }),
            stop: AtomicBool::new(false),
        });
        let mut threads = Vec::new();
        for index in 0..SERVER_THREADS {
            let shared = shared.clone();
            let handle = std::thread::Builder::new()
                .name(format!("mock-gmail-{index}"))
                .spawn(move || serve(&shared))
                .map_err(|e| Error::Internal(format!("cannot start a mock server thread: {e}")))?;
            threads.push(handle);
        }
        Ok(MockGmail {
            shared,
            threads: Mutex::new(threads),
        })
    }

    /// `http://127.0.0.1:<port>`.
    pub fn base_url(&self) -> &str {
        &self.shared.base_url
    }

    /// Endpoints and a mock client id for [`crate::GmailClient`] /
    /// [`crate::GmailService`].
    pub fn google_config(&self) -> GoogleConfig {
        let base = self.base_url();
        GoogleConfig {
            client_id: Some(MOCK_CLIENT_ID.to_owned()),
            client_secret: None,
            api_base_url: base.to_owned(),
            auth_url: format!("{base}/o/oauth2/v2/auth"),
            token_url: format!("{base}/token"),
            revoke_url: format!("{base}/revoke"),
            scopes: GoogleConfig::default().scopes,
        }
    }

    /// Point `config` at this server.
    pub fn configure(&self, config: &mut AppConfig) {
        config.google = self.google_config();
    }

    // ----- mailboxes ---------------------------------------------------------

    /// Create an empty mailbox (idempotent).
    pub fn add_account(&self, email: &str, name: &str) {
        let key = email.trim().to_ascii_lowercase();
        let mut state = self.shared.state.lock();
        if state.mailboxes.contains_key(&key) {
            return;
        }
        // Distinct id ranges per mailbox keep ids unique across accounts.
        let id_base = 0x18f0_0000_0000_0000u64 + ((state.order.len() as u64 + 1) << 40);
        state
            .mailboxes
            .insert(key.clone(), Mailbox::new(&key, name, id_base));
        state.order.push(key);
    }

    /// Create a mailbox filled with generated mail. Deterministic for a
    /// given `options.seed`.
    pub fn seed_account(&self, email: &str, name: &str, options: &SeedOptions) {
        self.add_account(email, name);
        self.with_mailbox(email, |mailbox| seed::populate(mailbox, options));
    }

    /// The standard demo data set: two accounts with different mail.
    pub fn seed_demo(&self, threads_per_account: usize) -> Vec<(String, String)> {
        let accounts = vec![
            (
                "alex.morgan@example.com".to_owned(),
                "Alex Morgan".to_owned(),
            ),
            (
                "alex@northwind.example".to_owned(),
                "Alex Morgan (Northwind)".to_owned(),
            ),
        ];
        for (index, (email, name)) in accounts.iter().enumerate() {
            self.seed_account(
                email,
                name,
                &SeedOptions {
                    seed: 0x5eed + index as u64 * 7919,
                    threads: threads_per_account,
                    ..SeedOptions::default()
                },
            );
        }
        accounts
    }

    pub fn accounts(&self) -> Vec<String> {
        self.shared.state.lock().order.clone()
    }

    fn with_mailbox<R>(&self, email: &str, f: impl FnOnce(&mut Mailbox) -> R) -> R {
        let key = email.trim().to_ascii_lowercase();
        let mut state = self.shared.state.lock();
        let mailbox = state
            .mailboxes
            .get_mut(&key)
            .unwrap_or_else(|| panic!("mock mailbox {key} does not exist"));
        f(mailbox)
    }

    /// Put a message into `email`'s mailbox as if it just arrived. Returns
    /// `(message id, thread id)`.
    pub fn deliver(&self, email: &str, mail: IncomingMail) -> (String, String) {
        self.with_mailbox(email, |mailbox| {
            let id = mailbox.next_id();
            let (thread_id, in_reply_to, references) = match &mail.thread_id {
                Some(thread_id) => {
                    let parent = mailbox
                        .threads
                        .get(thread_id)
                        .and_then(|ids| ids.last())
                        .and_then(|id| mailbox.messages.get(id));
                    let in_reply_to = parent.map(|p| p.message_id.clone());
                    let mut references = parent.map(|p| p.references.clone()).unwrap_or_default();
                    references.extend(in_reply_to.clone());
                    (thread_id.clone(), in_reply_to, references)
                }
                None => (id.clone(), None, Vec::new()),
            };
            let to = if mail.to.is_empty() {
                vec![Address::new(mailbox.name.clone(), mailbox.email.clone())]
            } else {
                mail.to.clone()
            };
            let attachments = mail
                .attachments
                .iter()
                .enumerate()
                .map(|(index, file)| MockAttachment {
                    attachment_id: format!("ATT-{id}-{index}"),
                    filename: file.filename.clone(),
                    mime_type: file.mime_type.clone(),
                    data: file.data.clone(),
                    content_id: file.content_id.clone(),
                    inline: file.inline,
                })
                .collect();
            let message = MockMessage {
                id: id.clone(),
                thread_id: thread_id.clone(),
                label_ids: mail.labels.clone(),
                internal_date: mail.date.unwrap_or_else(Timestamp::now).as_millis(),
                history_id: 0,
                from: mail.from.clone(),
                to,
                cc: mail.cc.clone(),
                bcc: Vec::new(),
                reply_to: Vec::new(),
                subject: mail.subject.clone(),
                message_id: format!("<{id}@mail.mock.invalid>"),
                in_reply_to,
                references,
                plain: mail.plain.clone(),
                html: mail.html.clone(),
                attachments,
                list_unsubscribe: mail.list_unsubscribe.clone(),
                list_unsubscribe_post: mail.list_unsubscribe_post.clone(),
            };
            let mut message = message;
            mailbox.apply_filters(&mut message);
            mailbox.insert(message, true);
            (id, thread_id)
        })
    }

    /// Change labels on the server side (as another client would).
    pub fn modify_message(&self, email: &str, message_id: &str, add: &[&str], remove: &[&str]) {
        let own = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        self.with_mailbox(email, |m| {
            m.modify_message(message_id, &own(add), &own(remove))
        })
        .unwrap_or_else(|(status, message)| panic!("mock modify failed: {status} {message}"));
    }

    pub fn modify_thread(&self, email: &str, thread_id: &str, add: &[&str], remove: &[&str]) {
        let own = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        self.with_mailbox(email, |m| {
            m.modify_thread(thread_id, &own(add), &own(remove))
        })
        .unwrap_or_else(|(status, message)| panic!("mock modify failed: {status} {message}"));
    }

    /// Delete a message permanently on the server side.
    pub fn delete_message(&self, email: &str, message_id: &str) -> bool {
        self.with_mailbox(email, |m| m.delete_message(message_id))
    }

    /// Delete a whole thread permanently on the server side.
    pub fn delete_thread(&self, email: &str, thread_id: &str) -> bool {
        self.with_mailbox(email, |m| {
            let ids = m.threads.get(thread_id).cloned().unwrap_or_default();
            let any = !ids.is_empty();
            for id in ids {
                m.delete_message(&id);
            }
            any
        })
    }

    /// Create a user label on the server side; returns its id.
    pub fn create_label(&self, email: &str, name: &str) -> String {
        self.with_mailbox(email, |m| m.create_label(&json!({ "name": name })))
            .map(|v| v["id"].as_str().unwrap_or_default().to_owned())
            .unwrap_or_else(|(status, message)| panic!("mock label failed: {status} {message}"))
    }

    /// Delete a user label on the server side (as another client would).
    pub fn delete_label(&self, email: &str, label_id: &str) {
        self.with_mailbox(email, |m| m.delete_label(label_id))
            .unwrap_or_else(|(status, message)| panic!("mock label failed: {status} {message}"));
    }

    // ----- inspection ---------------------------------------------------------

    pub fn message(&self, email: &str, message_id: &str) -> Option<MessageSnapshot> {
        self.with_mailbox(email, |m| m.messages.get(message_id).map(snapshot))
    }

    /// Every message of the mailbox, oldest first.
    pub fn messages(&self, email: &str) -> Vec<MessageSnapshot> {
        self.with_mailbox(email, |m| {
            let mut all: Vec<MessageSnapshot> = m.messages.values().map(snapshot).collect();
            all.sort_by(|a, b| a.date.cmp(&b.date).then_with(|| a.id.cmp(&b.id)));
            all
        })
    }

    /// Messages of one thread, oldest first.
    pub fn thread(&self, email: &str, thread_id: &str) -> Vec<MessageSnapshot> {
        self.with_mailbox(email, |m| {
            m.threads
                .get(thread_id)
                .into_iter()
                .flatten()
                .filter_map(|id| m.messages.get(id))
                .map(snapshot)
                .collect()
        })
    }

    /// Thread ids carrying `label`, newest first (what `threads.list` says).
    pub fn thread_ids(&self, email: &str, label: &str) -> Vec<String> {
        self.with_mailbox(email, |m| m.list_threads(&[label.to_owned()], None, false))
    }

    pub fn thread_count(&self, email: &str) -> usize {
        self.with_mailbox(email, |m| m.threads.len())
    }

    pub fn message_count(&self, email: &str) -> usize {
        self.with_mailbox(email, |m| m.messages.len())
    }

    /// `(draft id, message)` pairs.
    pub fn drafts(&self, email: &str) -> Vec<(String, MessageSnapshot)> {
        self.with_mailbox(email, |m| {
            m.drafts
                .iter()
                .filter_map(|(id, message)| Some((id.clone(), snapshot(m.messages.get(message)?))))
                .collect()
        })
    }

    /// Create a coloured user label on the server side; returns its id.
    /// Panics if the colours are not in Gmail's palette.
    pub fn create_colored_label(
        &self,
        email: &str,
        name: &str,
        background: &str,
        text: &str,
    ) -> String {
        self.with_mailbox(email, |m| {
            m.create_label(&json!({
                "name": name,
                "color": {"backgroundColor": background, "textColor": text},
            }))
        })
        .map(|v| v["id"].as_str().unwrap_or_default().to_owned())
        .unwrap_or_else(|(status, message)| panic!("mock label failed: {status} {message}"))
    }

    /// Rename a user label on the server side (as another client would).
    pub fn rename_label(&self, email: &str, label_id: &str, name: &str) {
        self.with_mailbox(email, |m| {
            m.update_label(label_id, &json!({ "name": name }), false)
        })
        .map(|_| ())
        .unwrap_or_else(|(status, message)| panic!("mock label failed: {status} {message}"));
    }

    /// Every label with its colour and visibility.
    pub fn label_details(&self, email: &str) -> Vec<LabelSnapshot> {
        self.with_mailbox(email, |m| {
            m.labels
                .iter()
                .map(|l| LabelSnapshot {
                    id: l.id.clone(),
                    name: l.name.clone(),
                    system: l.system,
                    color: l.color.clone(),
                    show_in_sidebar: l.show,
                })
                .collect()
        })
    }

    /// One label by (case-insensitive) name.
    pub fn label_named(&self, email: &str, name: &str) -> Option<LabelSnapshot> {
        self.label_details(email)
            .into_iter()
            .find(|l| l.name.eq_ignore_ascii_case(name))
    }

    /// `(id, name)` of every label.
    pub fn labels(&self, email: &str) -> Vec<(String, String)> {
        self.with_mailbox(email, |m| {
            m.labels
                .iter()
                .map(|l| (l.id.clone(), l.name.clone()))
                .collect()
        })
    }

    pub fn history_id(&self, email: &str) -> u64 {
        self.with_mailbox(email, |m| m.history_id)
    }

    // ----- OAuth hooks ---------------------------------------------------------

    /// Hand out tokens for `email` directly, skipping the browser flow.
    pub fn issue_tokens(&self, email: &str) -> OAuthTokens {
        let key = email.trim().to_ascii_lowercase();
        let mut state = self.shared.state.lock();
        assert!(
            state.mailboxes.contains_key(&key),
            "mock mailbox {key} does not exist"
        );
        let (access, expires_at) = state.new_access_token(&key);
        let refresh = format!("mock-refresh-{}", random_token(18));
        state.refresh_tokens.insert(refresh.clone(), key);
        OAuthTokens {
            access_token: access,
            refresh_token: Some(refresh),
            expires_at,
            scope: crate::oauth::DEFAULT_SCOPES.join(" "),
        }
    }

    /// Tokens for `email` limited to `scopes`: what an account authorised by
    /// an earlier build (before `gmail.settings.basic` was requested) holds.
    /// Refreshing such a token keeps the reduced scopes; the settings
    /// endpoints answer 403 `insufficientPermissions`.
    pub fn issue_tokens_with_scopes(&self, email: &str, scopes: &[&str]) -> OAuthTokens {
        let mut tokens = self.issue_tokens(email);
        let scope = scopes.join(" ");
        let mut state = self.shared.state.lock();
        state
            .token_scopes
            .insert(tokens.access_token.clone(), scope.clone());
        if let Some(refresh) = &tokens.refresh_token {
            state.token_scopes.insert(refresh.clone(), scope.clone());
        }
        tokens.scope = scope;
        tokens
    }

    /// Tokens as an older RumoMail build obtained them: everything except the
    /// settings scope.
    pub fn issue_legacy_tokens(&self, email: &str) -> OAuthTokens {
        let scopes: Vec<&str> = crate::oauth::DEFAULT_SCOPES
            .iter()
            .copied()
            .filter(|s| *s != crate::oauth::SCOPE_GMAIL_SETTINGS)
            .collect();
        self.issue_tokens_with_scopes(email, &scopes)
    }

    // ----- settings hooks --------------------------------------------------------

    /// Filters of `email` as `(id, {"criteria": .., "action": ..})`.
    pub fn filters(&self, email: &str) -> Vec<(String, Value)> {
        self.with_mailbox(email, |m| m.filters.clone())
    }

    /// Create a filter on the server side (as Gmail's own settings would).
    /// Returns its id.
    pub fn create_filter(&self, email: &str, filter: Value) -> String {
        self.with_mailbox(email, |m| {
            m.create_filter(&filter)
                .ok()
                .and_then(|v| v["id"].as_str().map(str::to_owned))
                .expect("mock filter is valid")
        })
    }

    pub fn delete_filter(&self, email: &str, id: &str) -> bool {
        self.with_mailbox(email, |m| m.delete_filter(id).is_ok())
    }

    /// The `users.settings.vacation` resource of `email`.
    pub fn vacation(&self, email: &str) -> Value {
        self.with_mailbox(email, |m| m.vacation.clone())
    }

    pub fn set_vacation(&self, email: &str, vacation: Value) {
        self.with_mailbox(email, |m| m.vacation = vacation);
    }

    /// Add a send-as alias to `email` (as Gmail's "Send mail as" settings
    /// would), verified unless `pending`. `reply_to` may be empty.
    pub fn add_send_as(
        &self,
        email: &str,
        alias: &str,
        name: &str,
        reply_to: &str,
        default: bool,
        pending: bool,
    ) {
        self.with_mailbox(email, |m| {
            if default {
                for s in &mut m.send_as {
                    s["isDefault"] = json!(false);
                }
            }
            m.send_as.push(json!({
                "sendAsEmail": alias,
                "displayName": name,
                "replyToAddress": reply_to,
                "isPrimary": false,
                "isDefault": default,
                "treatAsAlias": true,
                "verificationStatus": if pending { "pending" } else { "accepted" },
            }));
        });
    }

    /// Remove every send-as alias of `email`.
    pub fn clear_send_as(&self, email: &str) {
        self.with_mailbox(email, |m| m.send_as.clear());
    }

    // ----- list-unsubscribe endpoint -----------------------------------------------

    /// Requests received under `/unsubscribe/` so far.
    pub fn unsubscribe_requests(&self) -> Vec<UnsubscribeRecord> {
        self.shared.state.lock().unsubscribes.clone()
    }

    /// Make the one-click endpoint answer with `status` from now on.
    pub fn set_unsubscribe_status(&self, status: u16) {
        self.shared.state.lock().unsubscribe_status = status;
    }

    /// The account the next consent-page visit without a `login_hint` signs
    /// in (queued; one entry per visit).
    pub fn queue_login(&self, email: &str) {
        self.shared
            .state
            .lock()
            .next_logins
            .push_back(email.trim().to_ascii_lowercase());
    }

    /// Act as the user's browser: open the consent URL, choose `email`,
    /// approve, and follow the redirect to the app's loopback listener.
    pub fn approve(&self, authorize_url: &str, email: &str) -> Result<()> {
        let hint: String = url::form_urlencoded::byte_serialize(email.as_bytes()).collect();
        let url = format!("{authorize_url}&login_hint={hint}");
        let response = Http::with_timeout(Duration::from_secs(20)).send(
            Method::Get,
            &url,
            None,
            Payload::None,
        )?;
        if response.is_success() {
            Ok(())
        } else {
            Err(Error::Auth(format!(
                "consent flow ended with HTTP {}",
                response.status
            )))
        }
    }

    /// Act as the user's browser and press "Cancel" on the consent page.
    pub fn deny(&self, authorize_url: &str) -> Result<()> {
        let url = format!("{authorize_url}&mock_decision=deny");
        Http::with_timeout(Duration::from_secs(20))
            .send(Method::Get, &url, None, Payload::None)
            .map(|_| ())
    }

    /// Make every access token of `email` invalid (the server answers 401
    /// until the client refreshes).
    pub fn expire_access_tokens(&self, email: &str) {
        let key = email.trim().to_ascii_lowercase();
        self.shared
            .state
            .lock()
            .access_tokens
            .retain(|_, (owner, _)| *owner != key);
    }

    /// Revoke the refresh tokens of `email` (refreshing answers
    /// `invalid_grant`), and the access tokens with them.
    pub fn revoke_tokens(&self, email: &str) {
        let key = email.trim().to_ascii_lowercase();
        let mut state = self.shared.state.lock();
        state.refresh_tokens.retain(|_, owner| *owner != key);
        state.access_tokens.retain(|_, (owner, _)| *owner != key);
    }

    /// Lifetime of access tokens issued from now on (default 3600 s).
    pub fn set_token_ttl(&self, secs: u64) {
        self.shared.state.lock().token_ttl_secs = secs;
    }

    /// Whether any refresh token for `email` is still valid.
    pub fn has_refresh_token(&self, email: &str) -> bool {
        let key = email.trim().to_ascii_lowercase();
        self.shared
            .state
            .lock()
            .refresh_tokens
            .values()
            .any(|owner| *owner == key)
    }

    // ----- failure injection -----------------------------------------------------

    /// Answer the next `times` requests whose path matches `pattern` with
    /// `status` (the request has no other effect). `pattern` is a substring
    /// of the path, or a suffix of it when written with a trailing `$`
    /// (`"/threads$"` matches `threads.list` but not `threads.get`).
    pub fn fail_next(&self, pattern: &str, status: u16, times: u32) {
        self.fail_after(pattern, 0, status, times);
    }

    /// Like [`Self::fail_next`], but lets the first `skip` matching requests
    /// through.
    pub fn fail_after(&self, pattern: &str, skip: u32, status: u16, times: u32) {
        self.shared.state.lock().faults.push(Fault {
            pattern: pattern.to_owned(),
            status,
            retry_after: None,
            skip,
            remaining: times,
        });
    }

    /// Answer the next `times` matching requests with 429 and a
    /// `Retry-After` header.
    pub fn rate_limit_next(&self, pattern: &str, retry_after_secs: u64, times: u32) {
        self.shared.state.lock().faults.push(Fault {
            pattern: pattern.to_owned(),
            status: 429,
            retry_after: Some(retry_after_secs),
            skip: 0,
            remaining: times,
        });
    }

    pub fn clear_faults(&self) {
        self.shared.state.lock().faults.clear();
    }

    /// Forget history before the current point: `history.list` with an older
    /// start id answers 404, like Gmail does after about a week.
    pub fn expire_history(&self, email: &str) {
        self.with_mailbox(email, |m| {
            m.history_floor = m.history_id + 1;
            m.history.clear();
            // Later changes get ids above the floor.
            m.history_id += 1;
        });
    }

    /// Delay every response (to exercise cancellation and timeouts).
    pub fn set_latency(&self, latency: Duration) {
        self.shared.state.lock().latency = latency;
    }

    // ----- request log --------------------------------------------------------------

    pub fn requests(&self) -> Vec<RequestRecord> {
        self.shared.state.lock().requests.clone()
    }

    /// Number of logged requests whose path matches `pattern` (substring,
    /// or suffix with a trailing `$`).
    pub fn request_count(&self, pattern: &str) -> usize {
        self.shared
            .state
            .lock()
            .requests
            .iter()
            .filter(|r| path_matches(pattern, &r.path))
            .count()
    }

    pub fn clear_requests(&self) {
        self.shared.state.lock().requests.clear();
    }

    /// Stop the server threads (also done on drop).
    pub fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        for _ in 0..SERVER_THREADS {
            self.shared.server.unblock();
        }
        for handle in self.threads.lock().drain(..) {
            let _ = handle.join();
        }
    }
}

impl Drop for MockGmail {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl State {
    fn new_access_token(&mut self, email: &str) -> (String, Timestamp) {
        let token = format!("mock-access-{}", random_token(18));
        let expires_at = Timestamp::now().plus(Duration::from_secs(self.token_ttl_secs));
        self.access_tokens
            .insert(token.clone(), (email.to_owned(), expires_at));
        (token, expires_at)
    }

    fn token_owner(&self, bearer: Option<&str>) -> Option<String> {
        let (owner, expires_at) = self.access_tokens.get(bearer?)?;
        (*expires_at > Timestamp::now()).then(|| owner.clone())
    }

    fn take_fault(&mut self, path: &str) -> Option<(u16, Option<u64>)> {
        let fault = self
            .faults
            .iter_mut()
            .find(|f| f.remaining > 0 && path_matches(&f.pattern, path))?;
        if fault.skip > 0 {
            fault.skip -= 1;
            return None;
        }
        fault.remaining -= 1;
        let hit = (fault.status, fault.retry_after);
        self.faults.retain(|f| f.remaining > 0);
        Some(hit)
    }
}

fn serve(shared: &Shared) {
    while !shared.stop.load(Ordering::SeqCst) {
        let mut request = match shared.server.recv_timeout(Duration::from_millis(100)) {
            Ok(Some(request)) => request,
            Ok(None) => continue,
            Err(_) => break,
        };
        let method = request.method().as_str().to_ascii_uppercase();
        let target = request.url().to_owned();
        let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
        let header = |name: &'static str| {
            request
                .headers()
                .iter()
                .find(|h| h.field.equiv(name))
                .map(|h| h.value.as_str().to_owned())
        };
        let bearer = header("Authorization")
            .and_then(|v| v.strip_prefix("Bearer ").map(|t| t.trim().to_owned()));
        let content_type = header("Content-Type").unwrap_or_default();
        let extras = Extras {
            cookie: header("Cookie").is_some(),
            authorization: header("Authorization").is_some(),
            user_agent: header("User-Agent").unwrap_or_default(),
        };
        let mut body = Vec::new();
        let read = request
            .as_reader()
            .take(MAX_BODY_BYTES)
            .read_to_end(&mut body);

        let latency = shared.state.lock().latency;
        if !latency.is_zero() {
            std::thread::sleep(latency);
        }
        let reply = if read.is_err() {
            Reply::api_error(400, "could not read the request body")
        } else {
            let mut state = shared.state.lock();
            let reply = match state.take_fault(path) {
                Some((status, retry_after)) => {
                    let mut reply = Reply::api_error(status, "injected failure");
                    if let Some(secs) = retry_after {
                        reply.headers.push(("Retry-After".into(), secs.to_string()));
                    }
                    reply
                }
                None => route(
                    &mut state,
                    &shared.base_url,
                    &method,
                    path,
                    query,
                    bearer.as_deref(),
                    &content_type,
                    &body,
                    &extras,
                ),
            };
            state.requests.push(RequestRecord {
                method: method.clone(),
                path: path.to_owned(),
                query: query.to_owned(),
                status: reply.status,
            });
            reply
        };

        let mut response =
            tiny_http::Response::from_data(reply.body).with_status_code(reply.status);
        let mut headers = reply.headers;
        headers.push(("Content-Type".into(), reply.content_type.into()));
        headers.push(("Cache-Control".into(), "no-store".into()));
        for (name, value) in headers {
            if let Ok(header) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
                response.add_header(header);
            }
        }
        let _ = request.respond(response);
    }
}

#[allow(clippy::too_many_arguments)]
fn route(
    state: &mut State,
    base_url: &str,
    method: &str,
    path: &str,
    query: &str,
    bearer: Option<&str>,
    content_type: &str,
    body: &[u8],
    extras: &Extras,
) -> Reply {
    let params = query_map(query);
    // List-unsubscribe targets (RFC 8058). Unauthenticated by nature.
    //   /unsubscribe/<anything>          records the request, answers 200
    //   /unsubscribe-redirect/<anything> answers 302 to /unsubscribe/followed
    if let Some(rest) = path.strip_prefix("/unsubscribe-redirect/") {
        state.unsubscribes.push(UnsubscribeRecord {
            method: method.to_owned(),
            path: path.to_owned(),
            query: query.to_owned(),
            content_type: content_type.to_owned(),
            body: String::from_utf8_lossy(body).into_owned(),
            had_cookie: extras.cookie,
            had_authorization: extras.authorization,
            user_agent: extras.user_agent.clone(),
        });
        let mut reply = Reply::redirect(format!("{base_url}/unsubscribe/followed-{rest}"));
        // A tracker would try to set a cookie on the way.
        reply
            .headers
            .push(("Set-Cookie".into(), "track=1; Path=/".into()));
        return reply;
    }
    if path.starts_with("/unsubscribe/") {
        state.unsubscribes.push(UnsubscribeRecord {
            method: method.to_owned(),
            path: path.to_owned(),
            query: query.to_owned(),
            content_type: content_type.to_owned(),
            body: String::from_utf8_lossy(body).into_owned(),
            had_cookie: extras.cookie,
            had_authorization: extras.authorization,
            user_agent: extras.user_agent.clone(),
        });
        let status = state.unsubscribe_status;
        let mut reply = Reply::html(status, "<p>You are unsubscribed.</p>".into());
        reply
            .headers
            .push(("Set-Cookie".into(), "track=1; Path=/".into()));
        return reply;
    }
    match (method, path) {
        ("GET", "/o/oauth2/v2/auth") => return authorize(state, base_url, &params),
        ("POST", "/token") => return token(state, body),
        ("POST", "/revoke") => {
            let form = query_map(&String::from_utf8_lossy(body));
            let Some(token) = first(&form, "token") else {
                return Reply::oauth_error("invalid_request", "token is required");
            };
            let known = state.refresh_tokens.remove(token).is_some()
                | state.access_tokens.remove(token).is_some();
            return if known {
                Reply::json(200, &json!({}))
            } else {
                Reply::oauth_error("invalid_token", "Token expired or revoked")
            };
        }
        ("GET", "/") => {
            return Reply::html(
                200,
                "<!doctype html><title>Mock Gmail</title><p>RumoMail mock Gmail server.</p>".into(),
            );
        }
        _ => {}
    }

    let api_path = path
        .strip_prefix("/gmail/v1/users/me")
        .map(|rest| (rest, false))
        .or_else(|| {
            path.strip_prefix("/upload/gmail/v1/users/me")
                .map(|rest| (rest, true))
        });
    let is_userinfo = path == "/oauth2/v3/userinfo";
    if api_path.is_none() && !is_userinfo {
        return Reply::api_error(404, "Not Found");
    }
    let Some(owner) = state.token_owner(bearer) else {
        return Reply::api_error(401, "Request had invalid authentication credentials.");
    };
    // `users.settings.*` needs gmail.settings.basic, except `sendAs.list`
    // (gmail.modify is enough for it).
    if api_path.is_some_and(|(rest, _)| {
        rest.starts_with("/settings") && !rest.starts_with("/settings/sendAs")
    }) && bearer
        .and_then(|token| state.token_scopes.get(token))
        .is_some_and(|scope| {
            !scope
                .split_whitespace()
                .any(|s| s == crate::oauth::SCOPE_GMAIL_SETTINGS)
        })
    {
        return Reply::json(
            403,
            &json!({"error": {
                "code": 403,
                "message": "Request had insufficient authentication scopes.",
                "errors": [{
                    "message": "Insufficient Permission",
                    "domain": "global",
                    "reason": "insufficientPermissions",
                }],
                "status": "PERMISSION_DENIED",
            }}),
        );
    }
    let Some(mailbox) = state.mailboxes.get_mut(&owner) else {
        return Reply::api_error(401, "The account no longer exists.");
    };
    if is_userinfo {
        return Reply::json(
            200,
            &json!({
                "sub": format!("mock-{}", mailbox.email),
                "email": mailbox.email,
                "email_verified": true,
                "name": mailbox.name,
            }),
        );
    }
    let (rest, upload) = api_path.unwrap_or(("", false));
    let reply = match api(mailbox, method, rest, &params, upload, content_type, body) {
        Ok(reply) => reply,
        Err(error) => return error.into(),
    };
    // Mail sent to another mock mailbox arrives there.
    if method == "POST" && matches!(rest, "/messages/send" | "/drafts/send") && reply.status == 200
    {
        let sent_id = serde_json::from_slice::<Value>(&reply.body)
            .ok()
            .and_then(|v| v["id"].as_str().map(str::to_owned));
        let outgoing = sent_id
            .and_then(|id| mailbox.messages.get(&id))
            .map(|message| {
                let recipients: Vec<String> = message
                    .to
                    .iter()
                    .chain(&message.cc)
                    .chain(&message.bcc)
                    .map(|a| a.email.trim().to_ascii_lowercase())
                    .collect();
                (mailbox.rfc822(message), recipients)
            });
        if let Some((raw, recipients)) = outgoing {
            for (email, other) in state.mailboxes.iter_mut() {
                if *email != owner && recipients.contains(email) {
                    let _ = other.receive_raw(&raw);
                }
            }
        }
    }
    reply
}

fn consent_page(
    base_url: &str,
    query: &[(String, String)],
    accounts: &[(String, String)],
) -> Reply {
    let mut original = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in query {
        if k != "login_hint" && k != "mock_decision" {
            original.append_pair(k, v);
        }
    }
    let original = original.finish();
    let mut rows = String::new();
    for (email, name) in accounts {
        let hint: String = url::form_urlencoded::byte_serialize(email.as_bytes()).collect();
        rows.push_str(&format!(
            "<li><a href=\"{base_url}/o/oauth2/v2/auth?{}&amp;login_hint={hint}\"><b>{}</b><br><span>{}</span></a></li>",
            escape_html(&original),
            escape_html(name),
            escape_html(email),
        ));
    }
    Reply::html(
        200,
        format!(
            "<!doctype html><html><head><meta charset=\"utf-8\"><title>Mock sign-in</title>\
             <style>body{{font-family:-apple-system,system-ui,sans-serif;max-width:26rem;margin:12vh auto}}\
             li{{list-style:none;margin:.6rem 0}}a{{display:block;padding:.8rem 1rem;border:1px solid #ccc;\
             border-radius:.6rem;text-decoration:none;color:#111}}span{{color:#666}}</style></head>\
             <body><h2>Choose a demo account</h2><p>This is RumoMail's built-in mock server, not Google.</p>\
             <ul style=\"padding:0\">{rows}</ul>\
             <p><a href=\"{base_url}/o/oauth2/v2/auth?{}&amp;mock_decision=deny\">Cancel</a></p></body></html>",
            escape_html(&original)
        ),
    )
}

fn authorize(state: &mut State, base_url: &str, params: &[(String, String)]) -> Reply {
    let get = |key: &str| first(params, key).unwrap_or("").to_owned();
    let redirect_uri = get("redirect_uri");
    // Like Google for installed apps: only loopback redirects are allowed.
    let loopback = url::Url::parse(&redirect_uri).is_ok_and(|u| {
        u.scheme() == "http" && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
    });
    if !loopback {
        return Reply::html(400, "<h2>Error 400: redirect_uri_mismatch</h2>".into());
    }
    if get("client_id").is_empty() {
        return Reply::html(
            400,
            "<h2>Error 400: invalid_request (client_id)</h2>".into(),
        );
    }
    let finish = |extra: &[(&str, &str)]| {
        let mut url = url::Url::parse(&redirect_uri).expect("validated above");
        {
            let mut q = url.query_pairs_mut();
            for (k, v) in extra {
                q.append_pair(k, v);
            }
            q.append_pair("state", &get("state"));
        }
        Reply::redirect(url.into())
    };
    if get("response_type") != "code" {
        return finish(&[("error", "unsupported_response_type")]);
    }
    if get("code_challenge").is_empty() || get("code_challenge_method") != "S256" {
        return finish(&[("error", "invalid_request")]);
    }
    if first(params, "mock_decision") == Some("deny") {
        return finish(&[("error", "access_denied")]);
    }
    let chosen = match first(params, "login_hint") {
        Some(hint) => Some(hint.trim().to_ascii_lowercase()),
        None => state
            .next_logins
            .pop_front()
            .or_else(|| (state.order.len() == 1).then(|| state.order[0].clone())),
    };
    let Some(email) = chosen else {
        let accounts: Vec<(String, String)> = state
            .order
            .iter()
            .filter_map(|e| {
                state
                    .mailboxes
                    .get(e)
                    .map(|m| (m.email.clone(), m.name.clone()))
            })
            .collect();
        return consent_page(base_url, params, &accounts);
    };
    if !state.mailboxes.contains_key(&email) {
        return finish(&[("error", "access_denied")]);
    }
    let code = format!("mock-code-{}", random_token(18));
    state.auth_codes.insert(
        code.clone(),
        AuthCode {
            email,
            challenge: get("code_challenge"),
            redirect_uri: redirect_uri.clone(),
            client_id: get("client_id"),
            scope: get("scope"),
        },
    );
    finish(&[("code", &code)])
}

fn token(state: &mut State, body: &[u8]) -> Reply {
    let form = query_map(&String::from_utf8_lossy(body));
    let get = |key: &str| first(&form, key).unwrap_or("");
    match get("grant_type") {
        "authorization_code" => {
            // Codes are single-use, valid or not.
            let Some(code) = state.auth_codes.remove(get("code")) else {
                return Reply::oauth_error("invalid_grant", "Malformed auth code.");
            };
            if code.redirect_uri != get("redirect_uri") {
                return Reply::oauth_error("redirect_uri_mismatch", "Bad Request");
            }
            if code.client_id != get("client_id") {
                return Reply::oauth_error("invalid_client", "The OAuth client was not found.");
            }
            if Pkce::challenge_for(get("code_verifier")) != code.challenge {
                return Reply::oauth_error("invalid_grant", "Invalid code verifier.");
            }
            let (access, _) = state.new_access_token(&code.email);
            let refresh = format!("mock-refresh-{}", random_token(18));
            state
                .refresh_tokens
                .insert(refresh.clone(), code.email.clone());
            // The grant is exactly what the consent screen was asked for.
            state
                .token_scopes
                .insert(access.clone(), code.scope.clone());
            state
                .token_scopes
                .insert(refresh.clone(), code.scope.clone());
            Reply::json(
                200,
                &json!({
                    "access_token": access,
                    "refresh_token": refresh,
                    "expires_in": state.token_ttl_secs,
                    "scope": code.scope,
                    "token_type": "Bearer",
                }),
            )
        }
        "refresh_token" => {
            let Some(email) = state.refresh_tokens.get(get("refresh_token")).cloned() else {
                return Reply::oauth_error("invalid_grant", "Token has been expired or revoked.");
            };
            let (access, _) = state.new_access_token(&email);
            // A refreshed token has the scopes of its grant, never more.
            let scope = match state.token_scopes.get(get("refresh_token")).cloned() {
                Some(scope) => {
                    state.token_scopes.insert(access.clone(), scope.clone());
                    scope
                }
                None => crate::oauth::DEFAULT_SCOPES.join(" "),
            };
            Reply::json(
                200,
                &json!({
                    "access_token": access,
                    "expires_in": state.token_ttl_secs,
                    "scope": scope,
                    "token_type": "Bearer",
                }),
            )
        }
        _ => Reply::oauth_error("unsupported_grant_type", "Invalid grant_type"),
    }
}

/// The raw message and thread id of a send/draft request, JSON or multipart.
fn raw_from_request(
    upload: bool,
    content_type: &str,
    body: &[u8],
    in_message_envelope: bool,
) -> ApiResult<(Vec<u8>, Option<String>)> {
    let bad = |why: &str| (400u16, why.to_owned());
    let pick = |metadata: &Value| {
        let message = if in_message_envelope {
            &metadata["message"]
        } else {
            metadata
        };
        message["threadId"].as_str().map(str::to_owned)
    };
    if upload {
        let (metadata, raw) =
            parse_multipart(content_type, body).ok_or_else(|| bad("Malformed multipart body"))?;
        return Ok((raw, pick(&metadata)));
    }
    let json: Value = serde_json::from_slice(body).map_err(|_| bad("Invalid JSON payload"))?;
    let message = if in_message_envelope {
        &json["message"]
    } else {
        &json
    };
    let raw = message["raw"].as_str().ok_or_else(|| {
        bad("'raw' RFC822 payload message string or uploading message via /upload/* URL required")
    })?;
    let raw = b64url_decode(raw).map_err(|_| bad("Invalid value for ByteString"))?;
    Ok((raw, pick(&json)))
}

fn api(
    mailbox: &mut Mailbox,
    method: &str,
    rest: &str,
    params: &[(String, String)],
    upload: bool,
    content_type: &str,
    body: &[u8],
) -> ApiResult<Reply> {
    let bad = |why: &str| (400u16, why.to_owned());
    let segments: Vec<String> = rest
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| {
            percent_encoding::percent_decode_str(s)
                .decode_utf8_lossy()
                .into_owned()
        })
        .collect();
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();
    let json_body = || -> ApiResult<Value> {
        if body.is_empty() {
            Ok(json!({}))
        } else {
            serde_json::from_slice(body).map_err(|_| bad("Invalid JSON payload"))
        }
    };
    let format = first(params, "format").unwrap_or("full");
    let metadata_headers = all(params, "metadataHeaders");
    let ok = |value: Value| Ok(Reply::json(200, &value));

    match (method, segments.as_slice()) {
        ("GET", ["profile"]) => ok(mailbox.profile_json()),

        // ----- labels
        ("GET", ["labels"]) => ok(json!({
            "labels": mailbox.labels.iter().map(Mailbox::label_json).collect::<Vec<_>>()
        })),
        ("POST", ["labels"]) => ok(mailbox.create_label(&json_body()?)?),
        ("GET", ["labels", id]) => mailbox
            .labels
            .iter()
            .find(|l| l.id == *id)
            .map(|l| Reply::json(200, &Mailbox::label_json(l)))
            .ok_or((404, "Requested entity was not found.".to_owned())),
        ("PUT" | "PATCH", ["labels", id]) => {
            ok(mailbox.update_label(id, &json_body()?, method == "PUT")?)
        }
        ("DELETE", ["labels", id]) => {
            mailbox.delete_label(id)?;
            Ok(Reply::empty())
        }

        // ----- threads
        ("GET", ["threads"]) => {
            let labels = all(params, "labelIds");
            if let Some(unknown) = labels.iter().find(|l| !mailbox.label_exists(l)) {
                return Err(bad(&format!("Invalid label: {unknown}")));
            }
            let include = first(params, "includeSpamTrash") == Some("true");
            let ids = mailbox.list_threads(&labels, first(params, "q"), include);
            let max: usize = first(params, "maxResults")
                .and_then(|m| m.parse().ok())
                .unwrap_or(100)
                .clamp(1, 500);
            let offset: usize = match first(params, "pageToken") {
                Some(token) => token.parse().map_err(|_| bad("Invalid pageToken"))?,
                None => 0,
            };
            let page: Vec<Value> = ids
                .iter()
                .skip(offset)
                .take(max)
                .map(|id| {
                    let snippet = mailbox
                        .threads
                        .get(id)
                        .and_then(|m| m.last())
                        .and_then(|m| mailbox.messages.get(m))
                        .map(|m| m.snippet())
                        .unwrap_or_default();
                    json!({"id": id, "snippet": snippet, "historyId": mailbox.history_id.to_string()})
                })
                .collect();
            let mut value = json!({ "resultSizeEstimate": ids.len() });
            if !page.is_empty() {
                value["threads"] = Value::Array(page);
            }
            if offset + max < ids.len() {
                value["nextPageToken"] = json!((offset + max).to_string());
            }
            ok(value)
        }
        ("GET", ["threads", id]) => ok(mailbox.thread_json(id, format, &metadata_headers)?),
        ("POST", ["threads", id, "modify"]) => {
            let body = json_body()?;
            mailbox.modify_thread(
                id,
                &strings(&body["addLabelIds"]),
                &strings(&body["removeLabelIds"]),
            )?;
            ok(mailbox.thread_json(id, "minimal", &[])?)
        }
        ("POST", ["threads", id, "trash"]) => {
            mailbox.modify_thread(id, &["TRASH".to_owned()], &["INBOX".to_owned()])?;
            ok(mailbox.thread_json(id, "minimal", &[])?)
        }
        ("POST", ["threads", id, "untrash"]) => {
            mailbox.modify_thread(id, &["INBOX".to_owned()], &["TRASH".to_owned()])?;
            ok(mailbox.thread_json(id, "minimal", &[])?)
        }

        // ----- messages
        ("POST", ["messages", "send"]) => {
            let (raw, thread_id) = raw_from_request(upload, content_type, body, false)?;
            ok(mailbox.send(&raw, thread_id.as_deref())?)
        }
        ("POST", ["messages", "batchModify"]) => {
            let body = json_body()?;
            let ids = strings(&body["ids"]);
            if ids.is_empty() {
                return Err(bad("No message ids specified"));
            }
            let (add, remove) = (
                strings(&body["addLabelIds"]),
                strings(&body["removeLabelIds"]),
            );
            // Like Gmail: unknown ids fail the whole call before any change.
            if ids.iter().any(|id| !mailbox.messages.contains_key(id)) {
                return Err((404, "Requested entity was not found.".to_owned()));
            }
            for id in &ids {
                mailbox.modify_message(id, &add, &remove)?;
            }
            Ok(Reply::empty())
        }
        ("GET", ["messages", id]) => {
            let message = mailbox
                .messages
                .get(*id)
                .ok_or((404, "Requested entity was not found.".to_owned()))?;
            ok(mailbox.message_json(message, format, &metadata_headers))
        }
        ("POST", ["messages", id, "modify"]) => {
            let body = json_body()?;
            mailbox.modify_message(
                id,
                &strings(&body["addLabelIds"]),
                &strings(&body["removeLabelIds"]),
            )?;
            let message = &mailbox.messages[*id];
            ok(mailbox.message_json(message, "minimal", &[]))
        }
        ("GET", ["messages", id, "attachments", attachment]) => {
            ok(mailbox.attachment(id, attachment)?)
        }

        // ----- history
        ("GET", ["history"]) => {
            let start: u64 = first(params, "startHistoryId")
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| bad("startHistoryId is required"))?;
            let max: usize = first(params, "maxResults")
                .and_then(|m| m.parse().ok())
                .unwrap_or(100)
                .clamp(1, 500);
            ok(mailbox.history_json(start, first(params, "pageToken"), max)?)
        }

        // ----- drafts
        ("GET", ["drafts"]) => ok(mailbox.list_drafts()),
        ("POST", ["drafts"]) => {
            let (raw, thread_id) = raw_from_request(upload, content_type, body, true)?;
            ok(mailbox.create_draft(&raw, thread_id.as_deref())?)
        }
        ("POST", ["drafts", "send"]) => {
            let body = json_body()?;
            let id = body["id"]
                .as_str()
                .ok_or_else(|| bad("Draft id is required"))?;
            ok(mailbox.send_draft(id)?)
        }
        ("GET", ["drafts", id]) => ok(mailbox.get_draft(id, format)?),
        ("PUT", ["drafts", id]) => {
            let (raw, thread_id) = raw_from_request(upload, content_type, body, true)?;
            ok(mailbox.update_draft(id, &raw, thread_id.as_deref())?)
        }
        ("DELETE", ["drafts", id]) => {
            mailbox.delete_draft(id)?;
            Ok(Reply::empty())
        }

        // ----- settings: filters and the vacation responder
        ("GET", ["settings", "filters"]) => ok(mailbox.list_filters()),
        ("POST", ["settings", "filters"]) => ok(mailbox.create_filter(&json_body()?)?),
        ("GET", ["settings", "filters", id]) => ok(mailbox.get_filter(id)?),
        ("DELETE", ["settings", "filters", id]) => {
            mailbox.delete_filter(id)?;
            Ok(Reply::empty())
        }
        ("GET", ["settings", "vacation"]) => ok(mailbox.vacation.clone()),
        ("GET", ["settings", "sendAs"]) => ok(mailbox.list_send_as()),
        ("PUT", ["settings", "vacation"]) => ok(mailbox.update_vacation(&json_body()?)?),

        _ => Err((404, "Not Found".to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_uploads_are_split() {
        let raw = b"From: a@x.org\r\n\r\nbody with\r\n--inner--\r\nlines";
        let mut body = Vec::new();
        body.extend_from_slice(b"--B1\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n");
        body.extend_from_slice(br#"{"threadId":"t9"}"#);
        body.extend_from_slice(b"\r\n--B1\r\nContent-Type: message/rfc822\r\n\r\n");
        body.extend_from_slice(raw);
        body.extend_from_slice(b"\r\n--B1--\r\n");
        let (metadata, message) = parse_multipart("multipart/related; boundary=B1", &body).unwrap();
        assert_eq!(metadata["threadId"], "t9");
        assert_eq!(message, raw);
        assert!(parse_multipart("multipart/related", &body).is_none());
        assert!(parse_multipart("multipart/related; boundary=nope", &body).is_none());
    }

    #[test]
    fn server_answers_unauthenticated_requests_with_401() {
        let mock = MockGmail::start().unwrap();
        mock.add_account("a@example.org", "A");
        let http = Http::new();
        let url = format!("{}/gmail/v1/users/me/profile", mock.base_url());
        let anonymous = http.send(Method::Get, &url, None, Payload::None).unwrap();
        assert_eq!(anonymous.status, 401);
        let wrong = http
            .send(Method::Get, &url, Some("nope"), Payload::None)
            .unwrap();
        assert_eq!(wrong.status, 401);
        let tokens = mock.issue_tokens("a@example.org");
        let good = http
            .send(Method::Get, &url, Some(&tokens.access_token), Payload::None)
            .unwrap();
        assert_eq!(good.status, 200);
        assert_eq!(good.json().unwrap()["emailAddress"], "a@example.org");
        assert_eq!(mock.request_count("/profile"), 3);
        mock.expire_access_tokens("a@example.org");
        let expired = http
            .send(Method::Get, &url, Some(&tokens.access_token), Payload::None)
            .unwrap();
        assert_eq!(expired.status, 401);
    }

    #[test]
    fn faults_fire_the_requested_number_of_times() {
        let mock = MockGmail::start().unwrap();
        mock.add_account("a@example.org", "A");
        let tokens = mock.issue_tokens("a@example.org");
        let http = Http::new();
        let url = format!("{}/gmail/v1/users/me/labels", mock.base_url());
        mock.rate_limit_next("/labels", 7, 2);
        for _ in 0..2 {
            let r = http
                .send(Method::Get, &url, Some(&tokens.access_token), Payload::None)
                .unwrap();
            assert_eq!(r.status, 429);
            assert_eq!(r.retry_after, Some(Duration::from_secs(7)));
        }
        let r = http
            .send(Method::Get, &url, Some(&tokens.access_token), Payload::None)
            .unwrap();
        assert_eq!(r.status, 200);
        assert!(r.json().unwrap()["labels"].as_array().unwrap().len() >= 10);
    }
}
