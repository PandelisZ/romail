//! Talking to rumomail.com: signing in through the browser (OAuth with PKCE
//! and a loopback redirect) and the API (`docs/API.md` of the platform).

use crate::engine::{Change, Page, Pushed, Remote};
use parking_lot::Mutex;
use rand::Rng as _;
use rumomail_core::mcp::SecretStore;
use rumomail_core::{CancelToken, Error, Result};
use rumomail_gmail::http::{Http, HttpResponse, Method, Payload, error_for_response};
use rumomail_gmail::oauth::{LoopbackListener, Pkce};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const ORIGIN: &str = "https://rumomail.com";
/// Another server, for development: only one on this computer is accepted.
pub const ENV_ORIGIN: &str = "RUMOMAIL_ACCOUNT_URL";

const CLIENT_ID: &str = "rumomail-desktop";
/// Name of the refresh token in the Keychain.
const SECRET: &str = "rumomail-account";
const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(600);

/// The signed-in user.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Me {
    pub id: String,
    pub email: String,
}

struct Access {
    token: String,
    until: Instant,
}

pub struct Client {
    http: Http,
    origin: String,
    secrets: Arc<dyn SecretStore>,
    access: Mutex<Option<Access>>,
}

/// The server to use: rumomail.com, or `wanted` if it is on this computer.
pub fn origin(wanted: Option<&str>) -> String {
    let local = wanted.and_then(|w| url::Url::parse(w).ok()).filter(|url| {
        url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "localhost"))
    });
    match local {
        Some(url) => url.origin().ascii_serialization(),
        None => ORIGIN.to_owned(),
    }
}

fn signed_out() -> Error {
    Error::AuthRequired {
        account_id: None,
        message: "sign in to rumomail.com again".into(),
    }
}

impl Client {
    pub fn new(origin: String, secrets: Arc<dyn SecretStore>) -> Self {
        Self {
            http: Http::with_timeout(Duration::from_secs(30)),
            origin,
            secrets,
            access: Mutex::new(None),
        }
    }

    /// The page where the user manages devices and synced data.
    pub fn account_url(&self) -> String {
        format!("{}/account", self.origin)
    }

    /// Sign in in the browser, which `open` opens. Blocking, until the user
    /// is back or `cancel`. `accept` hears who it is before the sign-in is
    /// kept: nothing of the user before may meet the tokens of this one.
    pub fn sign_in(
        &self,
        device: &str,
        open: &dyn Fn(&str),
        cancel: &CancelToken,
        accept: &dyn Fn(&Me) -> Result<()>,
    ) -> Result<Me> {
        let listener = LoopbackListener::bind()?;
        let pkce = Pkce::generate();
        let mut bytes = [0u8; 24];
        rand::rng().fill_bytes(&mut bytes);
        let state: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let redirect = listener.redirect_uri();
        let mut url = url::Url::parse(&format!("{}/oauth/authorize", self.origin))
            .map_err(|e| Error::Config(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("client_id", CLIENT_ID)
            .append_pair("redirect_uri", &redirect)
            .append_pair("response_type", "code")
            .append_pair("code_challenge", &pkce.challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("state", &state)
            .append_pair("device_name", device);
        open(url.as_str());
        let code = listener.wait_for_code(&state, SIGN_IN_TIMEOUT, cancel)?;
        let (access, refresh) = self.token(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", &code),
            ("code_verifier", &pkce.verifier),
            ("redirect_uri", &redirect),
        ])?;
        let url = format!("{}/v1/me", self.origin);
        let answer = self
            .http
            .send(Method::Get, &url, Some(&access.token), Payload::None)?;
        if !answer.is_success() {
            return Err(failure(&answer));
        }
        let me: Me =
            serde_json::from_value(answer.json()?).map_err(|e| Error::Invalid(e.to_string()))?;
        // Stopping anywhere in between leaves nobody signed in.
        self.forget()?;
        accept(&me)?;
        self.secrets.set(SECRET, &refresh)?;
        *self.access.lock() = Some(access);
        Ok(me)
    }

    fn forget(&self) -> Result<()> {
        *self.access.lock() = None;
        self.secrets.delete(SECRET)
    }

    /// Forget the sign-in here, and at the server if it can be reached.
    pub fn sign_out(&self) -> Result<()> {
        if let Err(error) = self.call(Method::Delete, "/v1/sessions/current", None) {
            tracing::warn!(%error, "rumomail.com was not told about signing out");
        }
        self.forget()
    }

    /// A token for the API, valid for a while. New ones are made as needed.
    fn access_token(&self, refused: Option<&str>) -> Result<String> {
        let mut access = self.access.lock();
        if let Some(access) = access.as_ref()
            && access.until > Instant::now()
            && refused != Some(access.token.as_str())
        {
            return Ok(access.token.clone());
        }
        let refresh = self.secrets.get(SECRET)?.ok_or_else(signed_out)?;
        let (new, refresh) = self.token(&[
            ("grant_type", "refresh_token"),
            ("client_id", CLIENT_ID),
            ("refresh_token", &refresh),
        ])?;
        // Before anything uses the other: the old one is spent by then.
        self.secrets.set(SECRET, &refresh)?;
        let token = new.token.clone();
        *access = Some(new);
        Ok(token)
    }

    /// Ask for an access token and the refresh token that goes with it.
    fn token(&self, form: &[(&str, &str)]) -> Result<(Access, String)> {
        #[derive(Deserialize)]
        struct Tokens {
            access_token: String,
            refresh_token: String,
            expires_in: u64,
        }
        let url = format!("{}/oauth/token", self.origin);
        let answer = self
            .http
            .send(Method::Post, &url, None, Payload::Form(form))?;
        if !answer.is_success() {
            let spent = answer
                .json()
                .is_ok_and(|body| body["error"] == "invalid_grant");
            return Err(if spent {
                signed_out()
            } else {
                failure(&answer)
            });
        }
        let tokens: Tokens = serde_json::from_slice(&answer.body)
            .map_err(|_| Error::Invalid("the sign-in answer was not understood".into()))?;
        let lasts = Duration::from_secs(tokens.expires_in.saturating_sub(60));
        let access = Access {
            token: tokens.access_token,
            until: Instant::now() + lasts,
        };
        Ok((access, tokens.refresh_token))
    }

    fn call(&self, method: Method, path: &str, body: Option<&Value>) -> Result<Value> {
        let url = format!("{}{path}", self.origin);
        let payload = body.map_or(Payload::None, Payload::Json);
        let token = self.access_token(None)?;
        let mut answer = self.http.send(method, &url, Some(&token), payload)?;
        if answer.status == 401 {
            let token = self.access_token(Some(&token))?;
            answer = self.http.send(method, &url, Some(&token), payload)?;
        }
        if answer.status == 401 {
            return Err(signed_out());
        }
        if !answer.is_success() {
            return Err(failure(&answer));
        }
        answer.json()
    }
}

fn failure(answer: &HttpResponse) -> Error {
    match error_for_response(answer) {
        Error::Http { status, .. } if status >= 500 => {
            Error::Network(format!("rumomail.com has a problem (HTTP {status})"))
        }
        other => other,
    }
}

impl Remote for Client {
    fn pull(&self, since: u64) -> Result<Page> {
        let answer = self.call(Method::Get, &format!("/v1/sync?since={since}"), None)?;
        serde_json::from_value(answer).map_err(|e| Error::Invalid(e.to_string()))
    }

    fn push(&self, changes: &[Change]) -> Result<Vec<Pushed>> {
        #[derive(Deserialize)]
        struct Answer {
            results: Vec<Pushed>,
        }
        let body = json!({ "changes": changes });
        let answer = self.call(Method::Post, "/v1/sync", Some(&body))?;
        let answer: Answer =
            serde_json::from_value(answer).map_err(|e| Error::Invalid(e.to_string()))?;
        Ok(answer.results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_server_on_this_computer_can_stand_in() {
        for wanted in [
            None,
            Some("https://evil.example"),
            Some("http://127.0.0.1.evil.example"),
            Some("http://localhost@evil.example/"),
            Some("nonsense"),
        ] {
            assert_eq!(origin(wanted), ORIGIN, "{wanted:?}");
        }
        assert_eq!(
            origin(Some("http://localhost:5173/x")),
            "http://localhost:5173"
        );
    }
}
