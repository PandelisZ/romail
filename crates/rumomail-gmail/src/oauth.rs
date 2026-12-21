//! Google OAuth 2.0 for installed apps: authorization-code flow with PKCE
//! (S256) and a loopback redirect on `127.0.0.1:<ephemeral port>`.
//!
//! The app opens [`PendingAuth::authorize_url`] in the system browser; this
//! module only listens for the redirect, checks `state`, and exchanges the
//! code. Every endpoint comes from [`GoogleConfig`], so the whole flow runs
//! unchanged against the mock server.
//!
//! Secrets (codes, verifiers, tokens, the client secret) are never logged.

use crate::http::{Http, HttpResponse, Method, Payload, parse_api_error};
use crate::util::{b64url_encode_nopad, random_token};
use rumomail_core::backend::OAuthTokens;
use rumomail_core::config::{DEFAULT_GMAIL_API_BASE, DEFAULT_GMAIL_SCOPE, GoogleConfig};
use rumomail_core::{CancelToken, Error, Result, Timestamp};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

/// Read, label, trash and draft mail.
pub const SCOPE_GMAIL_MODIFY: &str = "https://www.googleapis.com/auth/gmail.modify";
/// Send mail.
pub const SCOPE_GMAIL_SEND: &str = "https://www.googleapis.com/auth/gmail.send";
/// The account's address.
pub const SCOPE_USERINFO_EMAIL: &str = "https://www.googleapis.com/auth/userinfo.email";
/// The account's display name (for the From header).
pub const SCOPE_USERINFO_PROFILE: &str = "https://www.googleapis.com/auth/userinfo.profile";

/// Filters and the vacation responder (`users.settings.*`).
pub const SCOPE_GMAIL_SETTINGS: &str = rumomail_core::config::GMAIL_SETTINGS_SCOPE;

/// What RumoMail asks for when the configuration does not override the scopes.
///
/// `gmail.settings.basic` joined in round 3. Accounts authorised earlier
/// hold a grant without it: `GmailClient::capabilities` reports
/// `needs_reauthorization`, settings calls answer `Error::MissingScope`, and
/// `MailService::begin_reauthorize` runs the consent flow again.
pub const DEFAULT_SCOPES: [&str; 5] = [
    SCOPE_GMAIL_MODIFY,
    SCOPE_GMAIL_SEND,
    SCOPE_GMAIL_SETTINGS,
    SCOPE_USERINFO_EMAIL,
    SCOPE_USERINFO_PROFILE,
];

/// Access tokens are refreshed this long before they expire.
pub const EXPIRY_SKEW_SECS: i64 = 60;

/// How long a sign-in may take before the loopback listener gives up.
pub const DEFAULT_AUTH_TIMEOUT: Duration = Duration::from_secs(300);

const CALLBACK_PATH: &str = "/callback";

/// A PKCE verifier/challenge pair (RFC 7636, method S256).
pub struct Pkce {
    pub verifier: String,
    pub challenge: String,
}

impl Pkce {
    pub fn generate() -> Self {
        // 48 random bytes -> 64 unreserved characters (allowed: 43..=128).
        let verifier = random_token(48);
        let challenge = Self::challenge_for(&verifier);
        Pkce {
            verifier,
            challenge,
        }
    }

    /// `BASE64URL(SHA256(verifier))` without padding.
    pub fn challenge_for(verifier: &str) -> String {
        b64url_encode_nopad(&Sha256::digest(verifier.as_bytes()))
    }
}

/// `name`, `email` from Google's userinfo endpoint.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserInfo {
    pub email: Option<String>,
    pub name: Option<String>,
}

/// Whether `url` is one of Google's own HTTPS endpoints (a host under
/// `googleapis.com` or `google.com`, default port, no user info).
pub fn is_google_endpoint(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url.trim()) else {
        return false;
    };
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && ["googleapis.com", "google.com"]
            .iter()
            .any(|d| host == *d || host.ends_with(&format!(".{d}")))
}

/// The first endpoint of `config` that is not Google's own (see
/// [`is_google_endpoint`]), if any. Tokens from a store that
/// [`TokenStore::holds_user_secrets`](rumomail_core::backend::TokenStore::holds_user_secrets)
/// are never used with such a configuration: `config.toml` and the
/// environment can point the endpoints at the mock server, and must not be
/// able to point the user's real sign-in anywhere else.
pub fn non_google_endpoint(config: &GoogleConfig) -> Option<&str> {
    [
        &config.api_base_url,
        &config.auth_url,
        &config.token_url,
        &config.revoke_url,
    ]
    .into_iter()
    .map(String::as_str)
    .find(|url| !is_google_endpoint(url))
}

/// The error when the user's real sign-in would go to a non-Google endpoint.
pub fn untrusted_endpoint_error(url: &str) -> Error {
    Error::Config(format!(
        "RumoMail will not use your saved Google sign-in with {url}: Gmail \
         endpoints in config.toml or the environment must be Google's own \
         HTTPS addresses."
    ))
}

/// Talks to the OAuth endpoints in a [`GoogleConfig`].
#[derive(Clone)]
pub struct OAuthClient {
    http: Http,
    config: GoogleConfig,
}

impl OAuthClient {
    pub fn new(config: GoogleConfig, http: Http) -> Self {
        Self { http, config }
    }

    pub fn config(&self) -> &GoogleConfig {
        &self.config
    }

    /// The scopes to request. A configuration that still has the built-in
    /// single default (`gmail.modify`) gets [`DEFAULT_SCOPES`]; anything the
    /// user configured explicitly is used as is.
    pub fn scopes(&self) -> Vec<String> {
        let untouched =
            self.config.scopes.len() == 1 && self.config.scopes[0] == DEFAULT_GMAIL_SCOPE;
        if self.config.scopes.is_empty() || untouched {
            DEFAULT_SCOPES.iter().map(|s| (*s).to_owned()).collect()
        } else {
            self.config.scopes.clone()
        }
    }

    /// Where the userinfo endpoint lives: Google's when the API base is
    /// Google's, otherwise next to the (mock) API base.
    pub fn userinfo_url(&self) -> String {
        if self.config.api_base_url.trim_end_matches('/') == DEFAULT_GMAIL_API_BASE {
            "https://www.googleapis.com/oauth2/v3/userinfo".to_owned()
        } else {
            format!(
                "{}/oauth2/v3/userinfo",
                self.config.api_base_url.trim_end_matches('/')
            )
        }
    }

    /// The consent-page URL for one flow.
    pub fn authorize_url(
        &self,
        redirect_uri: &str,
        state: &str,
        code_challenge: &str,
        login_hint: Option<&str>,
    ) -> Result<String> {
        let client_id = self.config.require_client_id()?;
        let mut url = url::Url::parse(&self.config.auth_url)
            .map_err(|e| Error::Config(format!("invalid OAuth authorization URL: {e}")))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("client_id", client_id)
                .append_pair("redirect_uri", redirect_uri)
                .append_pair("response_type", "code")
                .append_pair("scope", &self.scopes().join(" "))
                .append_pair("state", state)
                .append_pair("code_challenge", code_challenge)
                .append_pair("code_challenge_method", "S256")
                // Ask for a refresh token every time.
                .append_pair("access_type", "offline")
                .append_pair("prompt", "consent");
            if let Some(hint) = login_hint {
                q.append_pair("login_hint", hint);
            }
        }
        Ok(url.into())
    }

    /// Exchange an authorization code for tokens.
    pub fn exchange_code(
        &self,
        code: &str,
        code_verifier: &str,
        redirect_uri: &str,
    ) -> Result<OAuthTokens> {
        let client_id = self.config.require_client_id()?.to_owned();
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("code_verifier", code_verifier),
            ("client_id", &client_id),
            ("redirect_uri", redirect_uri),
        ];
        if let Some(secret) = self
            .config
            .client_secret
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            form.push(("client_secret", secret));
        }
        let response = self.http.send(
            Method::Post,
            &self.config.token_url,
            None,
            Payload::Form(&form),
        )?;
        if !response.is_success() {
            return Err(token_endpoint_error(&response, false));
        }
        let tokens = self.tokens_from_response(&response)?;
        if tokens.refresh_token.is_none() {
            return Err(Error::Auth(
                "the server did not issue a refresh token; remove RumoMail's access in your Google \
                 account and sign in again"
                    .into(),
            ));
        }
        Ok(tokens)
    }

    /// Get a new access token. The result's `refresh_token` is `None` unless
    /// the server rotated it; callers keep the stored one in that case.
    ///
    /// A rejected refresh token (`invalid_grant`) is `Error::AuthRequired`.
    pub fn refresh(&self, refresh_token: &str) -> Result<OAuthTokens> {
        let client_id = self.config.require_client_id()?.to_owned();
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
            ("client_id", &client_id),
        ];
        if let Some(secret) = self
            .config
            .client_secret
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            form.push(("client_secret", secret));
        }
        let response = self.http.send(
            Method::Post,
            &self.config.token_url,
            None,
            Payload::Form(&form),
        )?;
        if !response.is_success() {
            return Err(token_endpoint_error(&response, true));
        }
        self.tokens_from_response(&response)
    }

    /// Revoke a token (refresh or access). An already-invalid token is `Ok`.
    pub fn revoke(&self, token: &str) -> Result<()> {
        let form = [("token", token)];
        let response = self.http.send(
            Method::Post,
            &self.config.revoke_url,
            None,
            Payload::Form(&form),
        )?;
        match response.status {
            200..=299 | 400 => Ok(()),
            status => Err(Error::Http {
                status,
                message: parse_api_error(&response.body).message,
            }),
        }
    }

    /// Fetch the signed-in user's name and address (needs the userinfo
    /// scopes; callers treat failure as "unknown").
    pub fn userinfo(&self, access_token: &str) -> Result<UserInfo> {
        let response = self.http.send(
            Method::Get,
            &self.userinfo_url(),
            Some(access_token),
            Payload::None,
        )?;
        if !response.is_success() {
            return Err(Error::Http {
                status: response.status,
                message: parse_api_error(&response.body).message,
            });
        }
        let json = response.json()?;
        let text = |key: &str| {
            json[key]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Ok(UserInfo {
            email: text("email"),
            name: text("name"),
        })
    }

    fn tokens_from_response(&self, response: &HttpResponse) -> Result<OAuthTokens> {
        let json = response.json()?;
        let access_token = json["access_token"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Invalid("token response without an access token".into()))?
            .to_owned();
        let expires_in = match &json["expires_in"] {
            Value::Number(n) => n.as_i64().unwrap_or(3600),
            Value::String(s) => s.parse().unwrap_or(3600),
            _ => 3600,
        };
        Ok(OAuthTokens {
            access_token,
            refresh_token: json["refresh_token"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            expires_at: Timestamp::now().plus(Duration::from_secs(expires_in.max(0) as u64)),
            scope: json["scope"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| self.scopes().join(" ")),
        })
    }
}

fn token_endpoint_error(response: &HttpResponse, refreshing: bool) -> Error {
    let api = parse_api_error(&response.body);
    match response.status {
        429 => Error::RateLimited {
            retry_after: response.retry_after,
        },
        status if status >= 500 => Error::Http {
            status,
            message: api.message,
        },
        // invalid_grant & co: the refresh token is dead.
        _ if refreshing => Error::AuthRequired {
            account_id: None,
            message: api.message,
        },
        _ => Error::Auth(api.message),
    }
}

/// Merge a refresh response into the stored tokens (keeps the refresh token
/// unless the server rotated it).
pub fn merge_refreshed(stored: &OAuthTokens, refreshed: OAuthTokens) -> OAuthTokens {
    OAuthTokens {
        access_token: refreshed.access_token,
        refresh_token: refreshed
            .refresh_token
            .or_else(|| stored.refresh_token.clone()),
        expires_at: refreshed.expires_at,
        scope: if refreshed.scope.is_empty() {
            stored.scope.clone()
        } else {
            refreshed.scope
        },
    }
}

// ---------------------------------------------------------------------------
// Loopback redirect listener
// ---------------------------------------------------------------------------

/// HTTP listener on `127.0.0.1:<ephemeral port>` that receives the OAuth
/// redirect.
pub struct LoopbackListener {
    server: tiny_http::Server,
    port: u16,
}

impl LoopbackListener {
    /// Bind to an OS-assigned port on the loopback interface only.
    pub fn bind() -> Result<Self> {
        let server = tiny_http::Server::http("127.0.0.1:0")
            .map_err(|e| Error::Auth(format!("cannot open the sign-in listener: {e}")))?;
        let port = server
            .server_addr()
            .to_ip()
            .map(|addr| addr.port())
            .ok_or_else(|| Error::Auth("sign-in listener has no TCP address".into()))?;
        Ok(Self { server, port })
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}{}", self.port, CALLBACK_PATH)
    }

    /// Wait for the redirect carrying `expected_state` and return its
    /// authorization code.
    ///
    /// Requests for other paths, and callbacks whose `state` does not match,
    /// are answered with an error page and otherwise ignored (they cannot
    /// complete or abort the flow). `error=...` from the server with the
    /// right state ends the flow with `Error::Auth`.
    pub fn wait_for_code(
        &self,
        expected_state: &str,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(Error::Auth("sign-in timed out".into()));
            }
            let wait = (deadline - now).min(Duration::from_millis(100));
            let request = match self.server.recv_timeout(wait) {
                Ok(Some(request)) => request,
                Ok(None) => continue,
                Err(e) => return Err(Error::Auth(format!("sign-in listener failed: {e}"))),
            };
            let target = request.url().to_owned();
            let (path, query) = target.split_once('?').unwrap_or((target.as_str(), ""));
            if path != CALLBACK_PATH {
                respond_page(
                    request,
                    404,
                    "Not found",
                    "This address is only used to finish signing in to RumoMail.",
                );
                continue;
            }
            let mut code = None;
            let mut state = None;
            let mut error = None;
            for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
                match key.as_ref() {
                    "code" => code = Some(value.into_owned()),
                    "state" => state = Some(value.into_owned()),
                    "error" => error = Some(value.into_owned()),
                    _ => {}
                }
            }
            if state.as_deref() != Some(expected_state) {
                tracing::warn!("ignored a sign-in callback with a wrong state value");
                respond_page(
                    request,
                    400,
                    "Sign-in not completed",
                    "This sign-in link does not belong to the current request. Return to RumoMail and try again.",
                );
                continue;
            }
            if let Some(error) = error {
                respond_page(
                    request,
                    200,
                    "Sign-in cancelled",
                    "RumoMail was not given access. You can close this window.",
                );
                let reason = match error.as_str() {
                    "access_denied" => "access was denied".to_owned(),
                    other => format!("the server reported \"{}\"", sanitize_reason(other)),
                };
                return Err(Error::Auth(format!("sign-in was not completed: {reason}")));
            }
            match code.filter(|c| !c.is_empty()) {
                Some(code) => {
                    respond_page(
                        request,
                        200,
                        "Signed in",
                        "RumoMail is connected to your account. You can close this window.",
                    );
                    return Ok(code);
                }
                None => {
                    respond_page(
                        request,
                        400,
                        "Sign-in not completed",
                        "The response did not contain an authorization code.",
                    );
                    continue;
                }
            }
        }
    }
}

/// Keep only harmless characters of a server-supplied error code before it
/// goes into a user-visible message.
fn sanitize_reason(reason: &str) -> String {
    reason
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(60)
        .collect()
}

/// Static page; nothing from the request is reflected into it.
fn respond_page(request: tiny_http::Request, status: u16, title: &str, text: &str) {
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>RumoMail</title></head>\
         <body style=\"font-family:-apple-system,system-ui,sans-serif;margin:15vh auto;max-width:28rem;text-align:center\">\
         <h2>{title}</h2><p>{text}</p></body></html>"
    );
    let mut response = tiny_http::Response::from_string(html).with_status_code(status);
    for (name, value) in [
        ("Content-Type", "text/html; charset=utf-8"),
        ("Cache-Control", "no-store"),
        ("Connection", "close"),
    ] {
        if let Ok(header) = tiny_http::Header::from_bytes(name.as_bytes(), value.as_bytes()) {
            response.add_header(header);
        }
    }
    let _ = request.respond(response);
}

// ---------------------------------------------------------------------------
// One sign-in attempt
// ---------------------------------------------------------------------------

/// A started flow: listener bound, PKCE pair and state generated.
pub struct PendingAuth {
    listener: LoopbackListener,
    pkce: Pkce,
    state: String,
    /// Open this in the system browser.
    pub authorize_url: String,
}

impl PendingAuth {
    /// Bind the listener and build the authorization URL.
    /// `Error::Config` if no client id is configured.
    pub fn begin(client: &OAuthClient, login_hint: Option<&str>) -> Result<PendingAuth> {
        client.config().require_client_id()?;
        let listener = LoopbackListener::bind()?;
        let pkce = Pkce::generate();
        let state = random_token(24);
        let authorize_url = client.authorize_url(
            &listener.redirect_uri(),
            &state,
            &pkce.challenge,
            login_hint,
        )?;
        Ok(PendingAuth {
            listener,
            pkce,
            state,
            authorize_url,
        })
    }

    pub fn redirect_uri(&self) -> String {
        self.listener.redirect_uri()
    }

    /// Block until the browser comes back (or `timeout`/`cancel`), then
    /// exchange the code for tokens.
    pub fn complete(
        self,
        client: &OAuthClient,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<OAuthTokens> {
        let code = self.listener.wait_for_code(&self.state, timeout, cancel)?;
        client.exchange_code(&code, &self.pkce.verifier, &self.listener.redirect_uri())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> OAuthClient {
        let config = GoogleConfig {
            client_id: Some("client-123".into()),
            client_secret: Some("shh".into()),
            ..GoogleConfig::default()
        };
        OAuthClient::new(config, Http::new())
    }

    #[test]
    fn pkce_matches_the_rfc_7636_test_vector() {
        // RFC 7636 appendix B.
        assert_eq!(
            Pkce::challenge_for("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        let pkce = Pkce::generate();
        assert!((43..=128).contains(&pkce.verifier.len()));
        assert!(
            pkce.verifier
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-._~".contains(c))
        );
        assert_eq!(pkce.challenge, Pkce::challenge_for(&pkce.verifier));
        assert_ne!(pkce.verifier, Pkce::generate().verifier);
    }

    #[test]
    fn authorize_url_carries_pkce_state_and_scopes() {
        let url = client()
            .authorize_url(
                "http://127.0.0.1:5555/callback",
                "st&ate",
                "chal",
                Some("a@x.org"),
            )
            .unwrap();
        let parsed = url::Url::parse(&url).unwrap();
        assert_eq!(parsed.host_str(), Some("accounts.google.com"));
        let q: std::collections::HashMap<_, _> = parsed.query_pairs().into_owned().collect();
        assert_eq!(q["client_id"], "client-123");
        assert_eq!(q["redirect_uri"], "http://127.0.0.1:5555/callback");
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["state"], "st&ate");
        assert_eq!(q["code_challenge"], "chal");
        assert_eq!(q["code_challenge_method"], "S256");
        assert_eq!(q["access_type"], "offline");
        assert_eq!(q["login_hint"], "a@x.org");
        let scopes: Vec<&str> = q["scope"].split(' ').collect();
        assert_eq!(scopes, DEFAULT_SCOPES);
        // The secret never appears in the URL.
        assert!(!url.contains("shh"));
    }

    #[test]
    fn explicit_scopes_are_respected_and_missing_client_id_is_a_config_error() {
        let mut config = GoogleConfig {
            client_id: Some("c".into()),
            ..GoogleConfig::default()
        };
        config.scopes = vec!["https://mail.google.com/".into()];
        let c = OAuthClient::new(config, Http::new());
        assert_eq!(c.scopes(), vec!["https://mail.google.com/".to_string()]);

        let none = OAuthClient::new(GoogleConfig::default(), Http::new());
        assert!(matches!(
            none.authorize_url("http://127.0.0.1:1/callback", "s", "c", None),
            Err(Error::Config(_))
        ));
        assert!(matches!(
            PendingAuth::begin(&none, None),
            Err(Error::Config(_))
        ));
    }

    #[test]
    fn userinfo_url_follows_the_api_base() {
        assert_eq!(
            client().userinfo_url(),
            "https://www.googleapis.com/oauth2/v3/userinfo"
        );
        let config = GoogleConfig {
            api_base_url: "http://127.0.0.1:9000/".into(),
            ..GoogleConfig::default()
        };
        assert_eq!(
            OAuthClient::new(config, Http::new()).userinfo_url(),
            "http://127.0.0.1:9000/oauth2/v3/userinfo"
        );
    }

    fn get(url: &str) -> u16 {
        Http::new()
            .send(Method::Get, url, None, Payload::None)
            .unwrap()
            .status
    }

    #[test]
    fn listener_binds_loopback_and_checks_state() {
        let listener = LoopbackListener::bind().unwrap();
        assert!(listener.redirect_uri().starts_with("http://127.0.0.1:"));
        assert_ne!(listener.port(), 0);
        let base = listener.redirect_uri();
        let driver = std::thread::spawn(move || {
            // Wrong path, wrong state, missing state: none may complete the flow.
            assert_eq!(get(&base.replace("/callback", "/favicon.ico")), 404);
            assert_eq!(get(&format!("{base}?code=evil&state=wrong")), 400);
            assert_eq!(get(&format!("{base}?code=evil")), 400);
            assert_eq!(get(&format!("{base}?state=good")), 400);
            assert_eq!(get(&format!("{base}?code=the%2Fcode&state=good")), 200);
        });
        let code = listener
            .wait_for_code("good", Duration::from_secs(10), &CancelToken::new())
            .unwrap();
        assert_eq!(code, "the/code");
        driver.join().unwrap();
    }

    #[test]
    fn listener_reports_denial_timeout_and_cancellation() {
        let listener = LoopbackListener::bind().unwrap();
        let base = listener.redirect_uri();
        let driver = std::thread::spawn(move || {
            get(&format!("{base}?error=access_denied&state=s1"));
        });
        let err = listener
            .wait_for_code("s1", Duration::from_secs(10), &CancelToken::new())
            .unwrap_err();
        assert!(
            matches!(err, Error::Auth(ref m) if m.contains("denied")),
            "{err}"
        );
        driver.join().unwrap();

        let err = listener
            .wait_for_code("s1", Duration::from_millis(150), &CancelToken::new())
            .unwrap_err();
        assert!(matches!(err, Error::Auth(ref m) if m.contains("timed out")));

        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(matches!(
            listener.wait_for_code("s1", Duration::from_secs(10), &cancel),
            Err(Error::Cancelled)
        ));
    }

    #[test]
    fn refreshed_tokens_keep_the_stored_refresh_token() {
        let stored = OAuthTokens {
            access_token: "old".into(),
            refresh_token: Some("r1".into()),
            expires_at: Timestamp(1),
            scope: "a b".into(),
        };
        let merged = merge_refreshed(
            &stored,
            OAuthTokens {
                access_token: "new".into(),
                refresh_token: None,
                expires_at: Timestamp(9),
                scope: String::new(),
            },
        );
        assert_eq!(merged.access_token, "new");
        assert_eq!(merged.refresh_token.as_deref(), Some("r1"));
        assert_eq!(merged.expires_at, Timestamp(9));
        assert_eq!(merged.scope, "a b");
        let rotated = merge_refreshed(
            &stored,
            OAuthTokens {
                access_token: "new".into(),
                refresh_token: Some("r2".into()),
                expires_at: Timestamp(9),
                scope: "c".into(),
            },
        );
        assert_eq!(rotated.refresh_token.as_deref(), Some("r2"));
        assert_eq!(rotated.scope, "c");
    }
}
