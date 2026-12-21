//! The RFC 8058 one-click unsubscribe request.
//!
//! The target comes from untrusted mail, so the request is as anonymous and
//! as narrow as it can be:
//!
//! * `https` only, no credentials in the URL;
//! * a fresh agent per request: no cookie jar, no connection reuse, no
//!   `Authorization`, nothing that names RumoMail, Gmail or the account;
//! * redirects are **not followed** (a `3xx` is a refusal, reported as
//!   such), so the request cannot be bounced to another host;
//! * only to public addresses (round 4): local-only names (`.local`,
//!   `localhost`, single labels) are refused before any lookup; the host is
//!   resolved once, every address must be public
//!   (`rumomail_core::unsubscribe::is_public_address`: no loopback, private,
//!   CGNAT, link-local, ULA…), and the connection is made to exactly those
//!   addresses through a pinned resolver, so a second DNS answer cannot
//!   swap in an internal address (no rebinding window). Proxies from the
//!   environment are not used;
//! * bounded in time and in how much of the answer is read.
//!
//! It is only ever sent from `MailService::unsubscribe`, i.e. from the
//! user's own click.

use rumomail_core::unsubscribe::{
    ONE_CLICK_BODY, ONE_CLICK_CONTENT_TYPE, is_local_host_name, is_public_address, url_host,
};
use rumomail_core::{CancelToken, Error, Result};
use std::net::{SocketAddr, ToSocketAddrs};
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

/// How a host name becomes addresses (the system resolver in the app; a
/// table in tests).
pub type Resolve = dyn Fn(&str, u16) -> std::io::Result<Vec<SocketAddr>> + Send + Sync;

fn system_resolve(host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
    Ok((host, port).to_socket_addrs()?.collect())
}

/// The port of an `http(s)` URL (explicit, or the scheme's default).
fn url_port(url: &str) -> Option<u16> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    // After the host: `]:port` for IPv6 literals, `:port` otherwise.
    let tail = match authority.strip_prefix('[') {
        Some(v6) => v6.split_once(']')?.1,
        None => authority.find(':').map_or("", |i| &authority[i..]),
    };
    match tail.strip_prefix(':') {
        Some(port) => port.parse().ok(),
        None if !tail.is_empty() => None,
        None if scheme.eq_ignore_ascii_case("https") => Some(443),
        None => Some(80),
    }
}

/// Resolve the target once and accept it only if every address is public
/// (loopback too with the test seam). The addresses returned are the only
/// ones the request may connect to.
pub fn resolve_public(
    url: &str,
    allow_loopback: bool,
    resolve: &Resolve,
) -> Result<Vec<SocketAddr>> {
    let refuse = |why: String| Error::Invalid(format!("Cannot unsubscribe: {why}."));
    let host = url_host(url).ok_or_else(|| refuse("the sender's link has no host".into()))?;
    let port = url_port(url).ok_or_else(|| refuse("the sender's link is malformed".into()))?;
    let loopback_name = allow_loopback && host.eq_ignore_ascii_case("localhost");
    if is_local_host_name(host) && !loopback_name {
        return Err(refuse(format!("{host} is a name on your local network")));
    }
    let addrs = match host.parse::<std::net::IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => resolve(host, port)
            .map_err(|e| Error::Network(format!("the unsubscribe host was not found: {e}")))?,
    };
    if addrs.is_empty() {
        return Err(Error::Network("the unsubscribe host was not found".into()));
    }
    let allowed =
        |a: &SocketAddr| is_public_address(a.ip()) || (allow_loopback && a.ip().is_loopback());
    // One internal address is enough to refuse: a mixed answer is how a
    // rebinding attack would look.
    if let Some(bad) = addrs.iter().find(|a| !allowed(a)) {
        tracing::warn!(host, address = %bad.ip(), "one-click unsubscribe refused: not a public address");
        return Err(refuse(format!(
            "{host} points to a private or local network address"
        )));
    }
    Ok(addrs)
}

/// Hands ureq exactly the addresses that were checked.
#[derive(Debug)]
struct Pinned(Vec<SocketAddr>);

impl ureq::unversioned::resolver::Resolver for Pinned {
    fn resolve(
        &self,
        _uri: &ureq::http::Uri,
        _config: &ureq::config::Config,
        _timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let mut out = self.empty();
        for addr in self.0.iter().take(16) {
            out.push(*addr);
        }
        if out.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(out)
    }
}

/// `POST url` with the one-click body. `Ok` only for a `2xx` answer.
pub fn one_click_post(url: &str, allow_loopback_http: bool, cancel: &CancelToken) -> Result<()> {
    one_click_post_via(url, allow_loopback_http, cancel, &system_resolve)
}

/// [`one_click_post`] with the resolver given (tests).
pub fn one_click_post_via(
    url: &str,
    allow_loopback_http: bool,
    cancel: &CancelToken,
    resolve: &Resolve,
) -> Result<()> {
    check_target(url, allow_loopback_http)?;
    cancel.check()?;
    let addrs = resolve_public(url, allow_loopback_http, resolve)?;
    cancel.check()?;
    let https = url
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"));
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .https_only(https)
        .max_redirects(0)
        .max_idle_connections(0)
        .proxy(None)
        .timeout_global(Some(TIMEOUT))
        .timeout_connect(Some(Duration::from_secs(10)))
        .user_agent(NEUTRAL_USER_AGENT)
        .build();
    let agent = ureq::Agent::with_parts(
        config,
        ureq::unversioned::transport::DefaultConnector::new(),
        Pinned(addrs),
    );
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

    #[test]
    fn ports() {
        assert_eq!(url_port("https://a.example/u"), Some(443));
        assert_eq!(url_port("http://a.example/u"), Some(80));
        assert_eq!(url_port("https://a.example:8443/u"), Some(8443));
        assert_eq!(url_port("https://[2001:db8::1]/u"), Some(443));
        assert_eq!(url_port("https://[2001:db8::1]:9/u"), Some(9));
        assert_eq!(url_port("https://a.example:x/u"), None);
    }

    fn table(
        answers: &'static [(&'static str, &'static [&'static str])],
    ) -> impl Fn(&str, u16) -> std::io::Result<Vec<SocketAddr>> + Send + Sync {
        move |host, port| {
            let (_, ips) = answers
                .iter()
                .find(|(h, _)| *h == host)
                .ok_or_else(|| std::io::Error::other("NXDOMAIN"))?;
            Ok(ips
                .iter()
                .map(|ip| SocketAddr::new(ip.parse().unwrap(), port))
                .collect())
        }
    }

    #[test]
    fn only_public_resolved_addresses_are_used() {
        let dns = table(&[
            (
                "lists.example.com",
                &["93.184.216.34", "2606:2800:220:1::1"],
            ),
            ("evil.example", &["127.0.0.1"]),
            ("metadata.example", &["169.254.169.254"]),
            ("cgnat.example", &["100.64.1.1"]),
            ("ula.example", &["fd00::1"]),
            ("mapped.example", &["::ffff:10.0.0.1"]),
            ("mixed.example", &["93.184.216.34", "192.168.0.10"]),
        ]);
        let ok = resolve_public("https://lists.example.com/u", false, &dns).unwrap();
        assert_eq!(ok.len(), 2);
        assert!(ok.iter().all(|a| a.port() == 443));
        for url in [
            "https://evil.example/u",
            "https://metadata.example/latest",
            "https://cgnat.example/u",
            "https://ula.example/u",
            "https://mapped.example/u",
            "https://mixed.example/u",
            "https://127.0.0.1/u",
            "https://[::1]/u",
            "https://10.0.0.1/u",
            "https://printer.local/u",
            "https://localhost/u",
            "https://intranet/u",
        ] {
            let error = resolve_public(url, false, &dns).unwrap_err();
            assert!(matches!(error, Error::Invalid(_)), "{url}: {error:?}");
        }
        // Not found is a network error, not a refusal.
        assert!(matches!(
            resolve_public("https://nowhere.example/u", false, &dns),
            Err(Error::Network(_))
        ));
        // The test seam admits loopback and nothing else private.
        assert!(resolve_public("http://127.0.0.1:9/u", true, &dns).is_ok());
        assert!(resolve_public("https://metadata.example/u", true, &dns).is_err());
    }

    /// Rebinding: the first DNS answer is checked; a later answer pointing
    /// elsewhere must never be used. Two loopback listeners (through the
    /// loopback test seam) stand for the checked server and the internal
    /// service a rebinding answer would point at.
    #[test]
    fn the_request_goes_only_to_the_checked_address() {
        use std::io::{Read, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        let checked = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let checked_port = checked.local_addr().unwrap().port();
        let internal = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        internal.set_nonblocking(true).unwrap();
        let internal_port = internal.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = checked.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 1024];
            while !request.ends_with(ONE_CLICK_BODY.as_bytes()) {
                let n = stream.read(&mut buf).unwrap();
                assert!(n > 0, "request ended early");
                request.extend_from_slice(&buf[..n]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            String::from_utf8(request).unwrap()
        });
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = asked.clone();
        let rebinding = move |_host: &str, _port: u16| -> std::io::Result<Vec<SocketAddr>> {
            let port = if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                checked_port
            } else {
                internal_port
            };
            Ok(vec![SocketAddr::new("127.0.0.1".parse().unwrap(), port)])
        };
        let url = "http://localhost/unsubscribe?id=1";
        one_click_post_via(url, true, &CancelToken::new(), &rebinding).unwrap();
        let request = server.join().unwrap();
        assert!(
            request.starts_with("POST /unsubscribe?id=1 HTTP/1.1"),
            "{request}"
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1, "looked up exactly once");
        assert!(
            internal.accept().is_err(),
            "nothing reached the other address"
        );
    }

    /// Without the seam, a name answering with an internal address is
    /// refused before any connection.
    #[test]
    fn an_internal_answer_is_refused_before_connecting() {
        let internal = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        internal.set_nonblocking(true).unwrap();
        let port = internal.local_addr().unwrap().port();
        let dns = move |_: &str, _: u16| -> std::io::Result<Vec<SocketAddr>> {
            Ok(vec![SocketAddr::new("127.0.0.1".parse().unwrap(), port)])
        };
        let url = format!("https://lists.example.com:{port}/u");
        let result = one_click_post_via(&url, false, &CancelToken::new(), &dns);
        assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
        assert!(internal.accept().is_err());
    }
}
