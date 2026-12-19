//! The RFC 8058 one-click unsubscribe request.
//!
//! The target comes from untrusted mail, so the request is as anonymous and
//! as narrow as it can be:
//!
//! * `https` only, no credentials in the URL;
//! * a fresh agent per request: no cookie jar, no connection reuse, no
//!   `Authorization`, nothing that names Romail, Gmail or the account;
//! * redirects are **not followed** (a `3xx` is a refusal, reported as
//!   such), so the request cannot be bounced to another host;
//! * bounded in time and in how much of the answer is read.
//!
//! It is only ever sent from `MailService::unsubscribe`, i.e. from the
//! user's own click.

use romail_core::unsubscribe::{ONE_CLICK_BODY, ONE_CLICK_CONTENT_TYPE, url_host};
use romail_core::{CancelToken, Error, Result};
use std::time::Duration;

/// Sent instead of the service's own user agent: says what this is without
/// saying who.
const NEUTRAL_USER_AGENT: &str = "Mozilla/5.0 (compatible; one-click-unsubscribe)";
const TIMEOUT: Duration = Duration::from_secs(20);

fn is_loopback(host: &str) -> bool {
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Whether `url` may receive a one-click request. `allow_loopback_http`
/// additionally admits `http://127.0.0.1…` (the mock server in tests; real
/// mail can gain nothing from it, since such a request never leaves the
/// machine and carries no secret).
pub fn check_target(url: &str, allow_loopback_http: bool) -> Result<()> {
    let refuse = |why: &str| Err(Error::Invalid(format!("Cannot unsubscribe: {why}.")));
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return refuse("the sender's link is malformed");
    }
    let Some((scheme, rest)) = url.split_once("://") else {
        return refuse("the sender's link is malformed");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return refuse("the sender's link carries credentials");
    }
    let Some(host) = url_host(url) else {
        return refuse("the sender's link has no host");
    };
    match scheme.to_ascii_lowercase().as_str() {
        "https" => Ok(()),
        "http" if allow_loopback_http && is_loopback(host) => Ok(()),
        _ => refuse("the sender's link is not secure (https)"),
    }
}

/// `POST url` with the one-click body. `Ok` only for a `2xx` answer.
pub fn one_click_post(url: &str, allow_loopback_http: bool, cancel: &CancelToken) -> Result<()> {
    check_target(url, allow_loopback_http)?;
    cancel.check()?;
    let https = url
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"));
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .https_only(https)
        .max_redirects(0)
        .max_idle_connections(0)
        .timeout_global(Some(TIMEOUT))
        .timeout_connect(Some(Duration::from_secs(10)))
        .user_agent(NEUTRAL_USER_AGENT)
        .build();
    let agent = ureq::Agent::new_with_config(config);
    let response = agent
        .post(url)
        .header("Content-Type", ONE_CLICK_CONTENT_TYPE)
        .send(ONE_CLICK_BODY.as_bytes())
        .map_err(|e| Error::Network(format!("the unsubscribe request failed: {e}")))?;
    cancel.check()?;
    let status = response.status().as_u16();
    match status {
        200..=299 => Ok(()),
        300..=399 => Err(Error::Http {
            status,
            message: "the sender's unsubscribe link redirects elsewhere; nothing was sent there"
                .into(),
        }),
        _ => Err(Error::Http {
            status,
            message: "the sender's server did not accept the unsubscribe request".into(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_https_targets_without_credentials() {
        assert!(check_target("https://lists.example.com/u?id=1", false).is_ok());
        assert!(check_target("HTTPS://lists.example.com/u", false).is_ok());
        for bad in [
            "http://lists.example.com/u",
            "http://127.0.0.1:8080/u",
            "ftp://lists.example.com/u",
            "https://user:pw@lists.example.com/u",
            "https:///u",
            "https://lists.example.com/u\r\nX-Injected: 1",
            "lists.example.com/u",
            "javascript:alert(1)",
        ] {
            assert!(check_target(bad, false).is_err(), "{bad}");
        }
        // The test seam is loopback only.
        assert!(check_target("http://127.0.0.1:8080/u", true).is_ok());
        assert!(check_target("http://localhost:8080/u", true).is_ok());
        assert!(check_target("http://lists.example.com/u", true).is_err());
        assert!(check_target("http://127.0.0.1.example.com/u", true).is_err());
    }
}
