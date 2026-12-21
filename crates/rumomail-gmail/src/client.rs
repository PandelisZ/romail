//! The Gmail REST client: [`GmailClient`] implements
//! [`rumomail_core::backend::MailBackend`] for one account.
//!
//! * Access tokens come from a [`TokenManager`], which refreshes them shortly
//!   before expiry and once more when the server answers 401.
//! * Errors follow the `MailBackend` contract (`RateLimited`, `AuthRequired`,
//!   `HistoryExpired`, `NotFound`, `Http`, `Network`).
//! * Retrying is **off by default** (the sync engine owns backoff policy);
//!   [`RetryPolicy::standard`] turns on bounded retries with exponential
//!   backoff for 429/5xx/transport errors, used for interactive calls.
//! * Batch fetches (`get_threads`, `get_messages`, per-thread modifies) run
//!   with bounded concurrency on scoped threads.
//! * The base URL comes from configuration, so the same client talks to
//!   Google or to the mock server.

use crate::http::{Http, HttpResponse, Method, Payload, error_for_response};
use crate::mime::parse::{METADATA_HEADERS, parse_gmail_message, part_data};
use crate::oauth::{EXPIRY_SKEW_SECS, OAuthClient, merge_refreshed};
use crate::util::{b64url_decode, b64url_encode, backoff_delay};
use parking_lot::Mutex;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rumomail_core::backend::{
    HistoryChange, HistoryPage, LabelSpec, ListThreadsRequest, MailBackend, MessageFormat,
    OAuthTokens, Profile, RemoteDraftRef, RemoteLabel, RemoteMessage, RemoteThread, SentMessage,
    ThreadIdPage, TokenStore,
};
use rumomail_core::config::GoogleConfig;
use rumomail_core::mutation::LabelDelta;
use rumomail_core::{
    AccountId, AttachmentId, DraftId, Error, HistoryId, LabelColor, LabelId, LabelKind, MessageId,
    Result, ThreadId, Timestamp,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// Characters left alone in a path segment.
const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// Raw messages above this size go through Gmail's upload endpoint.
const UPLOAD_THRESHOLD: usize = 4 * 1024 * 1024;

/// Gmail's `messages.batchModify` limit.
const BATCH_MODIFY_LIMIT: usize = 1000;

// ---------------------------------------------------------------------------
// Options
// ---------------------------------------------------------------------------

/// Client-side retry of transient failures (429, 5xx, transport errors).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Additional attempts after the first one. 0 = never retry.
    pub max_retries: u32,
    pub base_delay: Duration,
    /// Cap for one wait. A server `Retry-After` beyond this is not waited
    /// for; the error is returned so the caller can schedule a later retry.
    pub max_delay: Duration,
}

impl RetryPolicy {
    /// The `MailBackend` contract default: the caller owns retries.
    pub fn none() -> Self {
        RetryPolicy {
            max_retries: 0,
            base_delay: Duration::ZERO,
            max_delay: Duration::ZERO,
        }
    }

    /// Three quick retries (0.5 s, 1 s, 2 s, jittered; waits capped at 8 s).
    pub fn standard() -> Self {
        RetryPolicy {
            max_retries: 3,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(8),
        }
    }
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self::none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientOptions {
    pub retry: RetryPolicy,
    /// Concurrent requests for batch operations (at least 1).
    pub max_concurrency: usize,
    /// Token-bucket budget in Gmail quota units per second (Gmail allows 250
    /// per user). `None` disables client-side throttling (mock server).
    pub quota_units_per_second: Option<u32>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions {
            retry: RetryPolicy::none(),
            max_concurrency: 8,
            quota_units_per_second: None,
        }
    }
}

/// Gmail's published per-user quota.
pub const GMAIL_QUOTA_UNITS_PER_SECOND: u32 = 250;

// ---------------------------------------------------------------------------
// Token management
// ---------------------------------------------------------------------------

/// Hands out a valid access token for one account, refreshing when needed.
pub struct TokenManager {
    email: String,
    store: Arc<dyn TokenStore>,
    oauth: OAuthClient,
    cached: Mutex<Option<OAuthTokens>>,
    /// Serialises refreshes so concurrent requests trigger only one.
    refresh_lock: Mutex<()>,
}

impl TokenManager {
    pub fn new(email: impl Into<String>, store: Arc<dyn TokenStore>, oauth: OAuthClient) -> Self {
        TokenManager {
            email: email.into(),
            store,
            oauth,
            cached: Mutex::new(None),
            refresh_lock: Mutex::new(()),
        }
    }

    pub fn email(&self) -> &str {
        &self.email
    }

    fn current(&self) -> Result<OAuthTokens> {
        // The user's real sign-in only ever goes to Google (see
        // `oauth::non_google_endpoint`); every use of a token passes here.
        if self.store.holds_user_secrets()
            && let Some(url) = crate::oauth::non_google_endpoint(self.oauth.config())
        {
            return Err(crate::oauth::untrusted_endpoint_error(url));
        }
        if let Some(tokens) = self.cached.lock().clone() {
            return Ok(tokens);
        }
        let tokens = self
            .store
            .load(&self.email)?
            .ok_or_else(|| Error::AuthRequired {
                account_id: None,
                message: "no saved sign-in for this account".into(),
            })?;
        *self.cached.lock() = Some(tokens.clone());
        Ok(tokens)
    }

    /// A token that is valid for at least [`EXPIRY_SKEW_SECS`] more seconds.
    pub fn access_token(&self) -> Result<String> {
        let tokens = self.current()?;
        if !tokens.needs_refresh(Timestamp::now(), EXPIRY_SKEW_SECS) {
            return Ok(tokens.access_token);
        }
        self.refresh(Some(&tokens.access_token))
    }

    /// The server rejected `stale`: get a different token. If another thread
    /// already refreshed, its result is reused.
    pub fn refresh_after_unauthorized(&self, stale: &str) -> Result<String> {
        self.refresh(Some(stale))
    }

    fn refresh(&self, stale: Option<&str>) -> Result<String> {
        let _guard = self.refresh_lock.lock();
        let tokens = self.current()?;
        if let Some(stale) = stale {
            let fresh = tokens.access_token != stale
                && !tokens.needs_refresh(Timestamp::now(), EXPIRY_SKEW_SECS);
            if fresh {
                return Ok(tokens.access_token); // someone else refreshed meanwhile
            }
        }
        let refresh_token = tokens
            .refresh_token
            .clone()
            .ok_or_else(|| Error::AuthRequired {
                account_id: None,
                message: "the saved sign-in has no refresh token".into(),
            })?;
        let refreshed = self.oauth.refresh(&refresh_token)?;
        let merged = merge_refreshed(&tokens, refreshed);
        *self.cached.lock() = Some(merged.clone());
        if let Err(e) = self.store.save(&self.email, &merged) {
            // Still usable for this session; the next start refreshes again.
            tracing::warn!(error = %e, "could not persist refreshed tokens");
        }
        Ok(merged.access_token)
    }

    /// Forget the in-memory copy (after sign-out or re-authentication).
    pub fn invalidate(&self) {
        *self.cached.lock() = None;
    }

    /// The space-separated scopes of the stored grant; `None` when there is
    /// no saved sign-in. Never touches the network.
    pub fn granted_scope(&self) -> Option<String> {
        self.current().ok().map(|tokens| tokens.scope)
    }
}

// ---------------------------------------------------------------------------
// Rate limiter
// ---------------------------------------------------------------------------

struct RateLimiter {
    per_second: f64,
    state: Mutex<(f64, Instant)>,
}

impl RateLimiter {
    fn new(per_second: u32) -> Self {
        let per_second = per_second.max(1) as f64;
        RateLimiter {
            per_second,
            state: Mutex::new((per_second, Instant::now())),
        }
    }

    /// Block until `units` of quota are available.
    fn acquire(&self, units: u32) {
        let units = (units as f64).min(self.per_second);
        loop {
            let wait = {
                let mut state = self.state.lock();
                let now = Instant::now();
                let refill = now.duration_since(state.1).as_secs_f64() * self.per_second;
                state.0 = (state.0 + refill).min(self.per_second);
                state.1 = now;
                if state.0 >= units {
                    state.0 -= units;
                    return;
                }
                (units - state.0) / self.per_second
            };
            std::thread::sleep(Duration::from_secs_f64(wait.clamp(0.001, 1.0)));
        }
    }
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// A draft as listed by `drafts.list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteDraftEntry {
    pub id: DraftId,
    pub message_id: MessageId,
    pub thread_id: ThreadId,
}

/// Typed Gmail REST client for one account.
pub struct GmailClient {
    account_id: AccountId,
    /// `<api base>/gmail/v1/users/me`
    base: String,
    /// `<api base>/upload/gmail/v1/users/me`
    upload_base: String,
    http: Http,
    tokens: Arc<TokenManager>,
    options: ClientOptions,
    limiter: Option<RateLimiter>,
    /// Google refused a settings call for lack of `gmail.settings.basic`.
    settings_denied: std::sync::atomic::AtomicBool,
}

#[path = "client_settings.rs"]
mod settings;

impl GmailClient {
    /// A client for `email`, whose tokens are in `token_store`.
    pub fn new(
        account_id: AccountId,
        email: &str,
        config: &GoogleConfig,
        token_store: Arc<dyn TokenStore>,
        http: Http,
        options: ClientOptions,
    ) -> Self {
        let oauth = OAuthClient::new(config.clone(), http.clone());
        let tokens = Arc::new(TokenManager::new(email, token_store, oauth));
        Self::with_token_manager(account_id, config, tokens, http, options)
    }

    pub fn with_token_manager(
        account_id: AccountId,
        config: &GoogleConfig,
        tokens: Arc<TokenManager>,
        http: Http,
        options: ClientOptions,
    ) -> Self {
        let api = config.api_base_url.trim_end_matches('/');
        GmailClient {
            account_id,
            base: format!("{api}/gmail/v1/users/me"),
            upload_base: format!("{api}/upload/gmail/v1/users/me"),
            http,
            tokens,
            limiter: options.quota_units_per_second.map(RateLimiter::new),
            options,
            settings_denied: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn token_manager(&self) -> &Arc<TokenManager> {
        &self.tokens
    }

    pub fn options(&self) -> &ClientOptions {
        &self.options
    }

    fn with_account(&self, error: Error) -> Error {
        match error {
            Error::AuthRequired { message, .. } => Error::AuthRequired {
                account_id: Some(self.account_id),
                message,
            },
            other => other,
        }
    }

    /// One HTTP exchange including the single token refresh on 401.
    fn exchange(&self, method: Method, url: &str, payload: &Payload<'_>) -> Result<HttpResponse> {
        let token = self.tokens.access_token()?;
        let response = self.http.send(method, url, Some(&token), *payload)?;
        if response.status != 401 {
            return Ok(response);
        }
        let token = self.tokens.refresh_after_unauthorized(&token)?;
        let response = self.http.send(method, url, Some(&token), *payload)?;
        if response.status == 401 {
            return Err(Error::AuthRequired {
                account_id: Some(self.account_id),
                message: "Google rejected the saved sign-in".into(),
            });
        }
        Ok(response)
    }

    /// A request with quota accounting, error mapping and the retry policy.
    fn request(
        &self,
        method: Method,
        url: &str,
        payload: Payload<'_>,
        quota_units: u32,
    ) -> Result<Value> {
        self.request_with(method, url, payload, quota_units, true)
    }

    /// [`Self::request`]; with `may_retry == false` the request is made
    /// exactly once whatever the retry policy says. For requests that are
    /// not idempotent (`messages.send`): after a timeout nobody knows
    /// whether Gmail acted, and repeating blindly would send mail twice.
    fn request_with(
        &self,
        method: Method,
        url: &str,
        payload: Payload<'_>,
        quota_units: u32,
        may_retry: bool,
    ) -> Result<Value> {
        let mut attempt = 0u32;
        loop {
            if let Some(limiter) = &self.limiter {
                limiter.acquire(quota_units);
            }
            let result = self
                .exchange(method, url, &payload)
                .and_then(|response| {
                    if response.is_success() {
                        response.json()
                    } else {
                        Err(error_for_response(&response))
                    }
                })
                .map_err(|e| self.with_account(e));
            let error = match result {
                Ok(value) => return Ok(value),
                Err(e) => e,
            };
            let policy = &self.options.retry;
            if !may_retry || !error.is_transient() || attempt >= policy.max_retries {
                return Err(error);
            }
            let delay = match &error {
                Error::RateLimited {
                    retry_after: Some(after),
                } => {
                    if *after > policy.max_delay {
                        return Err(error);
                    }
                    *after
                }
                _ => backoff_delay(attempt, policy.base_delay, policy.max_delay),
            };
            tracing::debug!(attempt, ?delay, error = %error, "retrying Gmail request");
            std::thread::sleep(delay);
            attempt += 1;
        }
    }

    fn get(&self, path: &str, quota_units: u32) -> Result<Value> {
        self.request(
            Method::Get,
            &format!("{}{}", self.base, path),
            Payload::None,
            quota_units,
        )
    }

    fn post(&self, path: &str, body: &Value, quota_units: u32) -> Result<Value> {
        self.request(
            Method::Post,
            &format!("{}{}", self.base, path),
            Payload::Json(body),
            quota_units,
        )
    }

    /// Run `f` over `items` with bounded concurrency, keeping input order.
    /// `Ok(None)` results are dropped; the first error aborts the batch.
    fn parallel<T: Sync, R: Send>(
        &self,
        items: &[T],
        f: impl Fn(&T) -> Result<Option<R>> + Sync,
    ) -> Result<Vec<R>> {
        let workers = self.options.max_concurrency.clamp(1, 32).min(items.len());
        if workers <= 1 {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if let Some(r) = f(item)? {
                    out.push(r);
                }
            }
            return Ok(out);
        }
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let slots: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
        let first_error: Mutex<Option<Error>> = Mutex::new(None);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        if failed.load(Ordering::Relaxed) {
                            break;
                        }
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else { break };
                        match f(item) {
                            Ok(result) => *slots[index].lock() = result,
                            Err(e) => {
                                failed.store(true, Ordering::Relaxed);
                                first_error.lock().get_or_insert(e);
                                break;
                            }
                        }
                    }
                });
            }
        });
        if let Some(e) = first_error.into_inner() {
            return Err(e);
        }
        Ok(slots
            .into_iter()
            .filter_map(|slot| slot.into_inner())
            .collect())
    }

    fn format_query(format: MessageFormat) -> String {
        match format {
            MessageFormat::Full => "format=full".to_owned(),
            MessageFormat::Metadata => {
                let mut q = String::from("format=metadata");
                for header in METADATA_HEADERS {
                    q.push_str("&metadataHeaders=");
                    q.push_str(header);
                }
                q
            }
        }
    }

    fn thread_from_json(&self, json: &Value, format: MessageFormat) -> Result<RemoteThread> {
        let id = json["id"]
            .as_str()
            .ok_or_else(|| Error::Invalid("thread without an id".into()))?;
        let mut messages = Vec::new();
        for message in json["messages"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            messages.push(parse_gmail_message(self.account_id, message, format)?);
        }
        messages.sort_by_key(|a| a.message.date);
        Ok(RemoteThread {
            id: ThreadId::new(id),
            history_id: history_id_of(&json["historyId"]),
            messages,
        })
    }

    fn label_body(spec: &LabelSpec) -> Value {
        let mut body = json!({
            "name": spec.name,
            "labelListVisibility": if spec.show_in_sidebar { "labelShow" } else { "labelHide" },
            "messageListVisibility": "show",
        });
        if let Some(color) = &spec.color {
            body["color"] = json!({"backgroundColor": color.background, "textColor": color.text});
        }
        body
    }

    fn delta_body(delta: &LabelDelta) -> Value {
        json!({
            "addLabelIds": delta.add.iter().map(LabelId::as_str).collect::<Vec<_>>(),
            "removeLabelIds": delta.remove.iter().map(LabelId::as_str).collect::<Vec<_>>(),
        })
    }

    /// POST/PUT a raw message, as JSON (`raw` in base64url) when small and
    /// through the multipart upload endpoint when large. `wrap` builds the
    /// JSON envelope around the `message` object.
    fn submit_raw(
        &self,
        method: Method,
        path: &str,
        rfc822: &[u8],
        thread_id: Option<&ThreadId>,
        in_message_envelope: bool,
        quota_units: u32,
    ) -> Result<Value> {
        // Sending is not idempotent: never repeated automatically.
        let may_retry = !path.ends_with("/send");
        let mut message = serde_json::Map::new();
        if let Some(thread_id) = thread_id {
            message.insert("threadId".into(), json!(thread_id.as_str()));
        }
        if rfc822.len() <= UPLOAD_THRESHOLD {
            message.insert("raw".into(), json!(b64url_encode(rfc822)));
            let body = if in_message_envelope {
                json!({ "message": Value::Object(message) })
            } else {
                Value::Object(message)
            };
            return self.request_with(
                method,
                &format!("{}{}", self.base, path),
                Payload::Json(&body),
                quota_units,
                may_retry,
            );
        }
        let metadata = if in_message_envelope {
            json!({ "message": Value::Object(message) })
        } else {
            Value::Object(message)
        };
        let boundary = format!("rumomail-{}", uuid::Uuid::new_v4().simple());
        let mut body = Vec::with_capacity(rfc822.len() + 512);
        body.extend_from_slice(
            format!("--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n")
                .as_bytes(),
        );
        body.extend_from_slice(&serde_json::to_vec(&metadata).map_err(Error::internal)?);
        body.extend_from_slice(
            format!("\r\n--{boundary}\r\nContent-Type: message/rfc822\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(rfc822);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let content_type = format!("multipart/related; boundary={boundary}");
        self.request_with(
            method,
            &format!("{}{}?uploadType=multipart", self.upload_base, path),
            Payload::Raw {
                content_type: &content_type,
                bytes: &body,
            },
            quota_units,
            may_retry,
        )
    }

    fn draft_ref(json: &Value) -> Result<RemoteDraftRef> {
        let id = json["id"]
            .as_str()
            .ok_or_else(|| Error::Invalid("draft response without an id".into()))?;
        let message = &json["message"];
        Ok(RemoteDraftRef {
            id: DraftId::new(id),
            message_id: MessageId::new(message["id"].as_str().unwrap_or("")),
            thread_id: ThreadId::new(message["threadId"].as_str().unwrap_or("")),
        })
    }

    fn sent(json: &Value) -> Result<SentMessage> {
        let id = json["id"]
            .as_str()
            .ok_or_else(|| Error::Invalid("send response without a message id".into()))?;
        Ok(SentMessage {
            id: MessageId::new(id),
            thread_id: ThreadId::new(json["threadId"].as_str().unwrap_or(id)),
            label_ids: json["labelIds"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(LabelId::new)
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    // ----- beyond the MailBackend trait -------------------------------------

    /// `messages.get?format=raw`: the message parsed from its RFC 5322 form
    /// (body, attachment list with part ids of the raw MIME tree).
    pub fn get_message_raw(&self, id: &MessageId) -> Result<RemoteMessage> {
        let json = self.get(&format!("/messages/{}?format=raw", seg(id.as_str())), 5)?;
        parse_gmail_message(self.account_id, &json, MessageFormat::Full)
    }

    /// The bytes of a part Gmail inlined in the `full` payload (small
    /// attachments without an attachment id).
    pub fn get_part_data(&self, message_id: &MessageId, part_id: &str) -> Result<Vec<u8>> {
        let json = self.get(
            &format!("/messages/{}?format=full", seg(message_id.as_str())),
            5,
        )?;
        part_data(&json["payload"], part_id)
            .ok_or_else(|| Error::NotFound(format!("part {part_id} of message {message_id}")))
    }

    /// `drafts.list`, all pages.
    pub fn list_drafts(&self) -> Result<Vec<RemoteDraftEntry>> {
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        loop {
            let mut path = "/drafts?maxResults=500".to_owned();
            if let Some(token) = &page_token {
                path.push_str("&pageToken=");
                path.push_str(&query_value(token));
            }
            let json = self.get(&path, 1)?;
            for draft in json["drafts"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                if let Ok(reference) = Self::draft_ref(draft) {
                    out.push(RemoteDraftEntry {
                        id: reference.id,
                        message_id: reference.message_id,
                        thread_id: reference.thread_id,
                    });
                }
            }
            page_token = json["nextPageToken"].as_str().map(str::to_owned);
            if page_token.is_none() {
                return Ok(out);
            }
        }
    }

    /// `drafts.get?format=full`: the draft's message with its body.
    pub fn get_draft(&self, id: &DraftId) -> Result<RemoteMessage> {
        let json = self.get(&format!("/drafts/{}?format=full", seg(id.as_str())), 5)?;
        parse_gmail_message(self.account_id, &json["message"], MessageFormat::Full)
    }
}

fn seg(value: &str) -> String {
    utf8_percent_encode(value, PATH_SEGMENT).to_string()
}

fn query_value(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn history_id_of(value: &Value) -> Option<HistoryId> {
    match value {
        Value::String(s) => s.parse().ok().map(HistoryId),
        Value::Number(n) => n.as_u64().map(HistoryId),
        _ => None,
    }
}

fn label_from_json(json: &Value) -> Option<RemoteLabel> {
    let id = json["id"].as_str()?;
    let kind = match json["type"].as_str() {
        Some("system") => LabelKind::System,
        _ => LabelKind::User,
    };
    let color = match (
        json["color"]["backgroundColor"].as_str(),
        json["color"]["textColor"].as_str(),
    ) {
        (Some(background), Some(text)) => Some(LabelColor {
            background: background.to_owned(),
            text: text.to_owned(),
        }),
        _ => None,
    };
    Some(RemoteLabel {
        id: LabelId::new(id),
        name: json["name"].as_str().unwrap_or(id).to_owned(),
        kind,
        color,
        show_in_sidebar: !matches!(json["labelListVisibility"].as_str(), Some("labelHide")),
    })
}

fn history_message(entry: &Value) -> Option<(MessageId, ThreadId)> {
    let message = &entry["message"];
    let id = message["id"].as_str()?;
    Some((
        MessageId::new(id),
        ThreadId::new(message["threadId"].as_str().unwrap_or(id)),
    ))
}

fn history_labels(entry: &Value) -> Vec<LabelId> {
    entry["labelIds"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(LabelId::new)
                .collect()
        })
        .unwrap_or_default()
}

/// Flatten `history.list` records into ordered changes.
pub(crate) fn flatten_history(json: &Value) -> Vec<HistoryChange> {
    let mut changes = Vec::new();
    for record in json["history"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let list = |key: &str| record[key].as_array().map(Vec::as_slice).unwrap_or(&[]);
        for entry in list("messagesAdded") {
            if let Some((message_id, thread_id)) = history_message(entry) {
                changes.push(HistoryChange::MessageAdded {
                    message_id,
                    thread_id,
                });
            }
        }
        for entry in list("labelsAdded") {
            if let Some((message_id, thread_id)) = history_message(entry) {
                changes.push(HistoryChange::LabelsAdded {
                    message_id,
                    thread_id,
                    label_ids: history_labels(entry),
                });
            }
        }
        for entry in list("labelsRemoved") {
            if let Some((message_id, thread_id)) = history_message(entry) {
                changes.push(HistoryChange::LabelsRemoved {
                    message_id,
                    thread_id,
                    label_ids: history_labels(entry),
                });
            }
        }
        for entry in list("messagesDeleted") {
            if let Some((message_id, thread_id)) = history_message(entry) {
                changes.push(HistoryChange::MessageDeleted {
                    message_id,
                    thread_id,
                });
            }
        }
    }
    changes
}

impl MailBackend for GmailClient {
    fn account_id(&self) -> AccountId {
        self.account_id
    }

    fn capabilities(&self) -> rumomail_core::account::Capabilities {
        self.scoped_capabilities()
    }

    fn list_filters(&self) -> Result<Vec<rumomail_core::filters::RemoteFilter>> {
        self.filters_list()
    }

    fn list_send_as(&self) -> Result<Vec<rumomail_core::identity::RemoteIdentity>> {
        self.send_as_list()
    }

    fn create_filter(
        &self,
        spec: &rumomail_core::filters::FilterSpec,
    ) -> Result<rumomail_core::filters::RemoteFilter> {
        self.filter_create(spec)
    }

    fn delete_filter(&self, id: &rumomail_core::ids::FilterId) -> Result<()> {
        self.filter_delete(id)
    }

    fn get_vacation(&self) -> Result<rumomail_core::filters::VacationSettings> {
        self.vacation_get()
    }

    fn set_vacation(
        &self,
        settings: &rumomail_core::filters::VacationSettings,
    ) -> Result<rumomail_core::filters::VacationSettings> {
        self.vacation_set(settings)
    }

    fn profile(&self) -> Result<Profile> {
        let json = self.get("/profile", 1)?;
        Ok(Profile {
            email: json["emailAddress"]
                .as_str()
                .ok_or_else(|| Error::Invalid("profile without an address".into()))?
                .to_ascii_lowercase(),
            history_id: history_id_of(&json["historyId"])
                .ok_or_else(|| Error::Invalid("profile without a history id".into()))?,
            messages_total: json["messagesTotal"].as_u64().unwrap_or(0),
            threads_total: json["threadsTotal"].as_u64().unwrap_or(0),
        })
    }

    fn list_labels(&self) -> Result<Vec<RemoteLabel>> {
        let json = self.get("/labels", 1)?;
        Ok(json["labels"]
            .as_array()
            .map(|labels| labels.iter().filter_map(label_from_json).collect())
            .unwrap_or_default())
    }

    fn create_label(&self, spec: &LabelSpec) -> Result<RemoteLabel> {
        let json = self.post("/labels", &Self::label_body(spec), 5)?;
        label_from_json(&json).ok_or_else(|| Error::Invalid("label response without an id".into()))
    }

    fn update_label(&self, id: &LabelId, spec: &LabelSpec) -> Result<RemoteLabel> {
        let mut body = Self::label_body(spec);
        body["id"] = json!(id.as_str());
        let json = self.request(
            Method::Put,
            &format!("{}/labels/{}", self.base, seg(id.as_str())),
            Payload::Json(&body),
            5,
        )?;
        label_from_json(&json).ok_or_else(|| Error::Invalid("label response without an id".into()))
    }

    fn delete_label(&self, id: &LabelId) -> Result<()> {
        self.request(
            Method::Delete,
            &format!("{}/labels/{}", self.base, seg(id.as_str())),
            Payload::None,
            5,
        )
        .map(|_| ())
    }

    fn list_thread_ids(&self, request: &ListThreadsRequest) -> Result<ThreadIdPage> {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("maxResults", &request.max_results.clamp(1, 500).to_string());
        for label in &request.label_ids {
            query.append_pair("labelIds", label.as_str());
        }
        if let Some(q) = request.query.as_deref().filter(|q| !q.trim().is_empty()) {
            query.append_pair("q", q);
        }
        if let Some(token) = &request.page_token {
            query.append_pair("pageToken", token);
        }
        if request.include_spam_trash {
            query.append_pair("includeSpamTrash", "true");
        }
        let json = self.get(&format!("/threads?{}", query.finish()), 10)?;
        Ok(ThreadIdPage {
            thread_ids: json["threads"]
                .as_array()
                .map(|threads| {
                    threads
                        .iter()
                        .filter_map(|t| t["id"].as_str())
                        .map(ThreadId::new)
                        .collect()
                })
                .unwrap_or_default(),
            next_page_token: json["nextPageToken"].as_str().map(str::to_owned),
            result_size_estimate: json["resultSizeEstimate"].as_u64().unwrap_or(0),
        })
    }

    fn get_threads(&self, ids: &[ThreadId], format: MessageFormat) -> Result<Vec<RemoteThread>> {
        let query = Self::format_query(format);
        self.parallel(ids, |id| {
            match self.get(&format!("/threads/{}?{}", seg(id.as_str()), query), 10) {
                Ok(json) => self.thread_from_json(&json, format).map(Some),
                Err(Error::NotFound(_)) => Ok(None),
                Err(e) => Err(e),
            }
        })
    }

    fn get_messages(&self, ids: &[MessageId], format: MessageFormat) -> Result<Vec<RemoteMessage>> {
        let query = Self::format_query(format);
        self.parallel(ids, |id| {
            match self.get(&format!("/messages/{}?{}", seg(id.as_str()), query), 5) {
                Ok(json) => parse_gmail_message(self.account_id, &json, format).map(Some),
                Err(Error::NotFound(_)) => Ok(None),
                Err(e) => Err(e),
            }
        })
    }

    fn history(&self, start: HistoryId, page_token: Option<&str>) -> Result<HistoryPage> {
        let mut path = format!("/history?startHistoryId={}&maxResults=500", start.0);
        if let Some(token) = page_token {
            path.push_str("&pageToken=");
            path.push_str(&query_value(token));
        }
        let json = match self.get(&path, 2) {
            Ok(json) => json,
            Err(Error::NotFound(_)) => return Err(Error::HistoryExpired),
            Err(e) => return Err(e),
        };
        Ok(HistoryPage {
            changes: flatten_history(&json),
            next_page_token: json["nextPageToken"].as_str().map(str::to_owned),
            history_id: history_id_of(&json["historyId"]).unwrap_or(start),
        })
    }

    fn modify_threads(&self, ids: &[ThreadId], delta: &LabelDelta) -> Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        let body = Self::delta_body(delta);
        self.parallel(ids, |id| {
            match self.post(&format!("/threads/{}/modify", seg(id.as_str())), &body, 10) {
                // A thread deleted on the server has nothing left to modify.
                Ok(_) | Err(Error::NotFound(_)) => Ok(None::<()>),
                Err(e) => Err(e),
            }
        })
        .map(|_| ())
    }

    fn modify_messages(&self, ids: &[MessageId], delta: &LabelDelta) -> Result<()> {
        if delta.is_empty() {
            return Ok(());
        }
        for chunk in ids.chunks(BATCH_MODIFY_LIMIT) {
            let mut body = Self::delta_body(delta);
            body["ids"] = json!(chunk.iter().map(MessageId::as_str).collect::<Vec<_>>());
            self.post("/messages/batchModify", &body, 50)?;
        }
        Ok(())
    }

    fn trash_threads(&self, ids: &[ThreadId]) -> Result<()> {
        self.parallel(ids, |id| {
            match self.post(
                &format!("/threads/{}/trash", seg(id.as_str())),
                &json!({}),
                10,
            ) {
                Ok(_) | Err(Error::NotFound(_)) => Ok(None::<()>),
                Err(e) => Err(e),
            }
        })
        .map(|_| ())
    }

    fn untrash_threads(&self, ids: &[ThreadId]) -> Result<()> {
        self.parallel(ids, |id| {
            match self.post(
                &format!("/threads/{}/untrash", seg(id.as_str())),
                &json!({}),
                10,
            ) {
                Ok(_) | Err(Error::NotFound(_)) => Ok(None::<()>),
                Err(e) => Err(e),
            }
        })
        .map(|_| ())
    }

    fn send_message(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<SentMessage> {
        let json = self.submit_raw(
            Method::Post,
            "/messages/send",
            rfc822,
            thread_id,
            false,
            100,
        )?;
        Self::sent(&json)
    }

    fn create_draft(&self, rfc822: &[u8], thread_id: Option<&ThreadId>) -> Result<RemoteDraftRef> {
        let json = self.submit_raw(Method::Post, "/drafts", rfc822, thread_id, true, 10)?;
        Self::draft_ref(&json)
    }

    fn update_draft(
        &self,
        id: &DraftId,
        rfc822: &[u8],
        thread_id: Option<&ThreadId>,
    ) -> Result<RemoteDraftRef> {
        let json = self.submit_raw(
            Method::Put,
            &format!("/drafts/{}", seg(id.as_str())),
            rfc822,
            thread_id,
            true,
            15,
        )?;
        Self::draft_ref(&json)
    }

    fn delete_draft(&self, id: &DraftId) -> Result<()> {
        match self.request(
            Method::Delete,
            &format!("{}/drafts/{}", self.base, seg(id.as_str())),
            Payload::None,
            10,
        ) {
            Ok(_) | Err(Error::NotFound(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn send_draft(&self, id: &DraftId) -> Result<SentMessage> {
        let json = self.request_with(
            Method::Post,
            &format!("{}/drafts/send", self.base),
            Payload::Json(&json!({ "id": id.as_str() })),
            100,
            false,
        )?;
        Self::sent(&json)
    }

    fn get_attachment(
        &self,
        message_id: &MessageId,
        attachment_id: &AttachmentId,
    ) -> Result<Vec<u8>> {
        let json = self.get(
            &format!(
                "/messages/{}/attachments/{}",
                seg(message_id.as_str()),
                seg(attachment_id.as_str())
            ),
            5,
        )?;
        let data = json["data"]
            .as_str()
            .ok_or_else(|| Error::Invalid("attachment response without data".into()))?;
        b64url_decode(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store that says it holds the user's real sign-in (as the Keychain
    /// does), backed by memory.
    struct RealStore(crate::tokens::MemoryTokenStore);
    impl TokenStore for RealStore {
        fn load(&self, email: &str) -> Result<Option<OAuthTokens>> {
            self.0.load(email)
        }
        fn save(&self, email: &str, tokens: &OAuthTokens) -> Result<()> {
            self.0.save(email, tokens)
        }
        fn delete(&self, email: &str) -> Result<()> {
            self.0.delete(email)
        }
        fn holds_user_secrets(&self) -> bool {
            true
        }
    }

    /// The canvas shell (or anything else) can start a signed RumoMail with
    /// its own `config.toml` or environment: the user's real tokens must
    /// never be handed to an endpoint that is not Google's.
    #[test]
    fn real_sign_ins_are_only_used_with_googles_endpoints() {
        let tokens = OAuthTokens {
            access_token: "ya29.real".into(),
            refresh_token: Some("1//real".into()),
            expires_at: Timestamp::from_secs(4_000_000_000),
            scope: "s".into(),
        };
        let manager = |store: Arc<dyn TokenStore>, config: GoogleConfig| {
            store.save("ada@example.com", &tokens).unwrap();
            TokenManager::new(
                "ada@example.com",
                store,
                OAuthClient::new(config, Http::new()),
            )
        };
        let real =
            || Arc::new(RealStore(crate::tokens::MemoryTokenStore::new())) as Arc<dyn TokenStore>;
        let test_store = || Arc::new(crate::tokens::MemoryTokenStore::new()) as Arc<dyn TokenStore>;
        let hostile = [
            ("api_base_url", "http://127.0.0.1:9000"),
            ("api_base_url", "https://gmail.googleapis.com.evil.example"),
            ("api_base_url", "https://gmail.googleapis.com@evil.example"),
            ("token_url", "https://evil.example/token"),
            ("token_url", "http://oauth2.googleapis.com/token"),
            ("revoke_url", "https://oauth2.googleapis.com:8443/revoke"),
            ("auth_url", "https://accounts.google.evil/auth"),
        ];
        for (field, url) in hostile {
            let mut config = GoogleConfig::default();
            match field {
                "api_base_url" => config.api_base_url = url.into(),
                "token_url" => config.token_url = url.into(),
                "revoke_url" => config.revoke_url = url.into(),
                _ => config.auth_url = url.into(),
            }
            let err = manager(real(), config.clone()).access_token().unwrap_err();
            assert!(matches!(err, Error::Config(_)), "{field}={url}: {err:?}");
            assert!(!err.to_string().contains("ya29.real"));
            // Test and demo stores (the mock server) are unaffected.
            assert_eq!(
                manager(test_store(), config).access_token().unwrap(),
                "ya29.real"
            );
        }
        // Google's own endpoints are fine.
        assert_eq!(
            manager(real(), GoogleConfig::default())
                .access_token()
                .unwrap(),
            "ya29.real"
        );
        assert!(crate::oauth::is_google_endpoint(
            "https://www.googleapis.com/oauth2/v3/userinfo"
        ));
        assert!(crate::oauth::non_google_endpoint(&GoogleConfig::default()).is_none());
    }

    #[test]
    fn history_records_flatten_in_order() {
        let json = json!({
            "history": [
                {"id": "10", "messagesAdded": [{"message": {"id": "m1", "threadId": "t1", "labelIds": ["INBOX"]}}]},
                {"id": "11",
                 "labelsAdded": [{"message": {"id": "m1", "threadId": "t1"}, "labelIds": ["STARRED"]}],
                 "labelsRemoved": [{"message": {"id": "m1", "threadId": "t1"}, "labelIds": ["UNREAD", "INBOX"]}]},
                {"id": "12", "messagesDeleted": [{"message": {"id": "m0", "threadId": "t0"}}]},
                {"id": "13", "messages": [{"id": "ignored", "threadId": "x"}]}
            ],
            "historyId": "14"
        });
        let changes = flatten_history(&json);
        assert_eq!(
            changes,
            vec![
                HistoryChange::MessageAdded {
                    message_id: "m1".into(),
                    thread_id: "t1".into()
                },
                HistoryChange::LabelsAdded {
                    message_id: "m1".into(),
                    thread_id: "t1".into(),
                    label_ids: vec!["STARRED".into()]
                },
                HistoryChange::LabelsRemoved {
                    message_id: "m1".into(),
                    thread_id: "t1".into(),
                    label_ids: vec!["UNREAD".into(), "INBOX".into()]
                },
                HistoryChange::MessageDeleted {
                    message_id: "m0".into(),
                    thread_id: "t0".into()
                },
            ]
        );
        assert!(flatten_history(&json!({"historyId": "5"})).is_empty());
    }

    #[test]
    fn labels_parse_with_and_without_colour() {
        let user = label_from_json(&json!({
            "id": "Label_7", "name": "Work/Invoices", "type": "user",
            "labelListVisibility": "labelHide",
            "color": {"backgroundColor": "#16a765", "textColor": "#ffffff"}
        }))
        .unwrap();
        assert_eq!(user.kind, LabelKind::User);
        assert!(!user.show_in_sidebar);
        assert_eq!(user.color.unwrap().background, "#16a765");
        let system =
            label_from_json(&json!({"id": "INBOX", "name": "INBOX", "type": "system"})).unwrap();
        assert_eq!(system.kind, LabelKind::System);
        assert!(system.show_in_sidebar);
        assert_eq!(system.color, None);
        assert!(label_from_json(&json!({"name": "no id"})).is_none());
    }

    #[test]
    fn path_segments_and_metadata_query_are_encoded() {
        assert_eq!(seg("18c2f0a1"), "18c2f0a1");
        assert_eq!(seg("a/b?c#d e"), "a%2Fb%3Fc%23d%20e");
        let q = GmailClient::format_query(MessageFormat::Metadata);
        assert!(q.starts_with("format=metadata&metadataHeaders=From"));
        assert!(q.contains("metadataHeaders=Message-ID"));
        assert_eq!(
            GmailClient::format_query(MessageFormat::Full),
            "format=full"
        );
    }

    #[test]
    fn rate_limiter_spaces_out_requests() {
        let limiter = RateLimiter::new(100);
        let start = Instant::now();
        // The bucket starts full (100 units); 150 more units need ~1.5 s at
        // 100/s, so 5 x 50 = 250 units takes at least ~1.4 s.
        for _ in 0..5 {
            limiter.acquire(50);
        }
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(1300), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(4), "{elapsed:?}");
    }

    #[test]
    fn retry_policy_defaults_follow_the_backend_contract() {
        assert_eq!(ClientOptions::default().retry, RetryPolicy::none());
        assert_eq!(RetryPolicy::none().max_retries, 0);
        assert!(RetryPolicy::standard().max_retries > 0);
    }
}
