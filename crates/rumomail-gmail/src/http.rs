//! Thin blocking HTTP layer over `ureq`.
//!
//! * One shared [`Http`] (connection pool) per service.
//! * Non-2xx statuses are returned as data, not as transport errors, so the
//!   callers can map them onto [`rumomail_core::Error`] precisely.
//! * Nothing here logs request headers or bodies: both can carry tokens.

use rumomail_core::{Error, Result};
use serde_json::Value;
use std::time::Duration;

/// Upper bound for a response body we are willing to buffer (attachments are
/// at most 25 MB, base64 inside JSON makes that ~34 MB).
const MAX_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
    Put,
    Delete,
}

/// Request payload.
#[derive(Clone, Copy)]
pub enum Payload<'a> {
    None,
    Json(&'a Value),
    /// `application/x-www-form-urlencoded`.
    Form(&'a [(&'a str, &'a str)]),
    /// Arbitrary bytes with an explicit content type (media uploads).
    Raw {
        content_type: &'a str,
        bytes: &'a [u8],
    },
}

/// A complete HTTP response. No `Debug`: bodies of token endpoints are
/// secrets.
pub struct HttpResponse {
    pub status: u16,
    pub retry_after: Option<Duration>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn json(&self) -> Result<Value> {
        if self.body.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&self.body)
            .map_err(|e| Error::Invalid(format!("server sent malformed JSON: {e}")))
    }
}

/// Blocking HTTP client. Cheap to clone (shares the pool).
#[derive(Clone)]
pub struct Http {
    agent: ureq::Agent,
}

impl Default for Http {
    fn default() -> Self {
        Self::new()
    }
}

impl Http {
    pub fn new() -> Self {
        Self::with_timeout(Duration::from_secs(60))
    }

    pub fn with_timeout(timeout: Duration) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(timeout))
            .timeout_connect(Some(Duration::from_secs(15).min(timeout)))
            .user_agent(concat!("RumoMail/", env!("CARGO_PKG_VERSION")))
            .build();
        Http {
            agent: ureq::Agent::new_with_config(config),
        }
    }

    /// Perform a request. Transport failures become `Error::Network`; every
    /// HTTP status is returned to the caller.
    pub fn send(
        &self,
        method: Method,
        url: &str,
        bearer: Option<&str>,
        payload: Payload<'_>,
    ) -> Result<HttpResponse> {
        let auth = bearer.map(|token| format!("Bearer {token}"));
        let result = match method {
            Method::Get | Method::Delete => {
                let mut req = if method == Method::Get {
                    self.agent.get(url)
                } else {
                    self.agent.delete(url)
                };
                if let Some(auth) = &auth {
                    req = req.header("Authorization", auth);
                }
                req.call()
            }
            Method::Post | Method::Put => {
                let mut req = if method == Method::Post {
                    self.agent.post(url)
                } else {
                    self.agent.put(url)
                };
                if let Some(auth) = &auth {
                    req = req.header("Authorization", auth);
                }
                match payload {
                    Payload::None => req.send_empty(),
                    Payload::Json(value) => {
                        let bytes = serde_json::to_vec(value).map_err(Error::internal)?;
                        req.header("Content-Type", "application/json")
                            .send(&bytes[..])
                    }
                    Payload::Form(pairs) => req.send_form(pairs.iter().copied()),
                    Payload::Raw {
                        content_type,
                        bytes,
                    } => req.header("Content-Type", content_type).send(bytes),
                }
            }
        };
        let mut response = result.map_err(transport_error)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<f64>().ok())
            .filter(|secs| secs.is_finite() && *secs >= 0.0)
            .map(|secs| Duration::from_millis((secs * 1000.0) as u64));
        let body = response
            .body_mut()
            .with_config()
            .limit(MAX_RESPONSE_BYTES)
            .read_to_vec()
            .map_err(transport_error)?;
        Ok(HttpResponse {
            status,
            retry_after,
            body,
        })
    }
}

/// Describe a transport failure without echoing the URL (query strings are
/// not secret here, but there is no reason to copy them into logs).
fn transport_error(e: ureq::Error) -> Error {
    let text = match &e {
        ureq::Error::Timeout(_) => "request timed out".to_owned(),
        ureq::Error::HostNotFound => "host not found".to_owned(),
        ureq::Error::ConnectionFailed => "connection failed".to_owned(),
        ureq::Error::Io(io) => format!("connection error: {}", io.kind()),
        ureq::Error::BadUri(_) => return Error::Config("invalid server URL".into()),
        other => other.to_string(),
    };
    Error::Network(text)
}

/// Google's error envelope: `{"error":{"code":403,"message":"..","errors":[{"reason":".."}]}}`
/// or OAuth's `{"error":"invalid_grant","error_description":".."}`.
pub struct ApiError {
    pub message: String,
    pub reason: Option<String>,
}

pub fn parse_api_error(body: &[u8]) -> ApiError {
    let value: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    match &value["error"] {
        Value::Object(obj) => ApiError {
            message: obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("request failed")
                .to_owned(),
            reason: obj
                .get("errors")
                .and_then(|e| e.get(0))
                .and_then(|e| e.get("reason"))
                .and_then(Value::as_str)
                .or_else(|| obj.get("status").and_then(Value::as_str))
                .map(str::to_owned),
        },
        Value::String(code) => ApiError {
            message: value["error_description"]
                .as_str()
                .map(|d| format!("{code}: {d}"))
                .unwrap_or_else(|| code.clone()),
            reason: Some(code.clone()),
        },
        _ => ApiError {
            message: truncate(&String::from_utf8_lossy(body), 200),
            reason: None,
        },
    }
}

fn truncate(s: &str, max: usize) -> String {
    let trimmed = s.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_owned()
    } else {
        trimmed.chars().take(max).collect::<String>() + "…"
    }
}

/// Map a non-2xx API response to the error contract of `MailBackend`.
/// 401 is mapped to `Http { status: 401 }`; the client turns that into a
/// token refresh or `AuthRequired`.
pub fn error_for_response(response: &HttpResponse) -> Error {
    let api = parse_api_error(&response.body);
    let rate_reason = matches!(
        api.reason.as_deref(),
        Some("rateLimitExceeded" | "userRateLimitExceeded" | "RESOURCE_EXHAUSTED")
    );
    match response.status {
        429 => Error::RateLimited {
            retry_after: response.retry_after,
        },
        403 if rate_reason => Error::RateLimited {
            retry_after: response.retry_after,
        },
        404 => Error::NotFound(api.message),
        status => Error::Http {
            status,
            message: api.message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(status: u16, body: &str) -> HttpResponse {
        HttpResponse {
            status,
            retry_after: Some(Duration::from_secs(3)),
            body: body.as_bytes().to_vec(),
        }
    }

    #[test]
    fn google_error_envelope_is_parsed() {
        let body = r#"{"error":{"code":403,"message":"Rate Limit Exceeded","errors":[{"reason":"rateLimitExceeded","domain":"usageLimits"}]}}"#;
        let api = parse_api_error(body.as_bytes());
        assert_eq!(api.message, "Rate Limit Exceeded");
        assert_eq!(api.reason.as_deref(), Some("rateLimitExceeded"));
        assert!(matches!(
            error_for_response(&resp(403, body)),
            Error::RateLimited { retry_after: Some(d) } if d == Duration::from_secs(3)
        ));
    }

    #[test]
    fn status_mapping_follows_the_backend_contract() {
        assert!(matches!(
            error_for_response(&resp(429, "{}")),
            Error::RateLimited { .. }
        ));
        assert!(matches!(
            error_for_response(&resp(404, r#"{"error":{"message":"Not Found"}}"#)),
            Error::NotFound(m) if m == "Not Found"
        ));
        let forbidden = error_for_response(&resp(
            403,
            r#"{"error":{"message":"Insufficient Permission","errors":[{"reason":"insufficientPermissions"}]}}"#,
        ));
        assert!(matches!(forbidden, Error::Http { status: 403, .. }));
        assert!(!forbidden.is_transient());
        assert!(error_for_response(&resp(503, "<html>oops</html>")).is_transient());
    }

    #[test]
    fn oauth_error_shape_is_parsed() {
        let api = parse_api_error(br#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#);
        assert_eq!(api.reason.as_deref(), Some("invalid_grant"));
        assert!(api.message.contains("revoked"));
    }

    #[test]
    fn unreachable_host_is_a_network_error() {
        let http = Http::with_timeout(Duration::from_secs(2));
        // Port 1 on loopback: nothing listens there.
        let err = http
            .send(Method::Get, "http://127.0.0.1:1/x", None, Payload::None)
            .err()
            .expect("must fail");
        assert!(matches!(err, Error::Network(_)), "{err}");
        assert!(err.is_transient());
    }
}
