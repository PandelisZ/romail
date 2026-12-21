//! The one HTTP client the fetcher thread uses.
//!
//! * `https` only (plain `http` to loopback only when the endpoints say so,
//!   for the mock servers in tests), no credentials in URLs.
//! * No cookies: ureq is built without its `cookies` feature, so there is
//!   no cookie jar and no `Cookie` header is ever sent (a test pins it); a
//!   neutral User-Agent; no Referer.
//! * Hosts that resolve to private, loopback, link-local or otherwise
//!   non-public addresses are refused at connect time (on every redirect
//!   hop too), so a sender's domain cannot make RumoMail probe the local
//!   network.
//! * Redirects: at most 3. Bodies are capped (`max_bytes`).
//! * Timeouts: 5 s to connect, 10 s overall.

use rumomail_core::{Error, Result};
use std::io::Read;
use std::net::IpAddr;
use std::time::Duration;

pub const USER_AGENT: &str = "RumoMail";

/// A response body and the caching headers we use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Body {
    pub bytes: Vec<u8>,
    pub content_type: String,
    /// `Cache-Control: max-age` when given.
    pub max_age_secs: Option<u64>,
    pub etag: Option<String>,
}

/// Result of a conditional GET.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fetch {
    Body(Body),
    /// 404 / 410: nothing there (a cacheable miss).
    Missing,
    /// 304 to an `If-None-Match`.
    NotModified,
}

/// Accept `url` as a fetch target.
pub fn check_url(url: &str, allow_loopback_http: bool) -> Result<url::Url> {
    let parsed = url::Url::parse(url).map_err(|_| Error::invalid("avatar URL is invalid"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::invalid("avatar URL carries credentials"));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| Error::invalid("avatar URL has no host"))?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" if allow_loopback_http && is_loopback_host(host) => Ok(parsed),
        _ => Err(Error::invalid("avatar URL is not https")),
    }
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(|c| c == '[' || c == ']')
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Addresses RumoMail never connects to for a picture.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1])) // CGNAT
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 240)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_public(IpAddr::V4(v4));
            }
            let s = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00 // unique local
                || (s[0] & 0xffc0) == 0xfe80 // link local
                || (s[0] == 0x2001 && s[1] == 0x0db8)) // documentation
        }
    }
}

/// ureq resolver that drops non-public addresses (loopback allowed only in
/// test mode).
#[derive(Debug)]
struct PublicOnly {
    allow_loopback: bool,
}

impl ureq::unversioned::resolver::Resolver for PublicOnly {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: ureq::unversioned::transport::NextTimeout,
    ) -> std::result::Result<ureq::unversioned::resolver::ResolvedSocketAddrs, ureq::Error> {
        let all = ureq::unversioned::resolver::DefaultResolver::default()
            .resolve(uri, config, timeout)?;
        let mut kept = self.empty();
        for addr in all.iter() {
            let ip = addr.ip();
            if is_public(ip) || (self.allow_loopback && ip.is_loopback()) {
                kept.push(*addr);
            }
        }
        if kept.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(kept)
    }
}

/// The fetcher's client.
pub struct Client {
    agent: ureq::Agent,
    allow_loopback_http: bool,
}

impl Client {
    pub fn new(allow_loopback_http: bool) -> Client {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .https_only(!allow_loopback_http)
            .max_redirects(3)
            .max_idle_connections(4)
            .max_idle_connections_per_host(1)
            .timeout_global(Some(Duration::from_secs(10)))
            .timeout_connect(Some(Duration::from_secs(5)))
            .user_agent(USER_AGENT)
            .save_redirect_history(false)
            .build();
        let agent = ureq::Agent::with_parts(
            config,
            ureq::unversioned::transport::DefaultConnector::new(),
            PublicOnly {
                allow_loopback: allow_loopback_http,
            },
        );
        Client {
            agent,
            allow_loopback_http,
        }
    }

    /// `GET url`, at most `max_bytes` of body.
    pub fn get(&self, url: &str, max_bytes: usize, etag: Option<&str>) -> Result<Fetch> {
        check_url(url, self.allow_loopback_http)?;
        let mut request = self.agent.get(url).header("Accept", "image/*, */*;q=0.5");
        if let Some(etag) = etag.filter(|e| e.is_ascii() && !e.contains(['\r', '\n'])) {
            request = request.header("If-None-Match", etag);
        }
        let response = request.call().map_err(transport_error)?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        match status {
            200 => {}
            304 => return Ok(Fetch::NotModified),
            404 | 410 => return Ok(Fetch::Missing),
            429 => {
                return Err(Error::RateLimited { retry_after: None });
            }
            _ => {
                return Err(Error::Http {
                    status,
                    message: "picture lookup failed".into(),
                });
            }
        }
        let content_type = header("content-type").unwrap_or_default();
        let max_age_secs = header("cache-control").and_then(|cc| {
            cc.split(',').find_map(|d| {
                d.trim()
                    .strip_prefix("max-age=")
                    .and_then(|v| v.trim().parse::<u64>().ok())
            })
        });
        let etag = header("etag").filter(|e| e.len() <= 256);
        let mut bytes = Vec::new();
        response
            .into_body()
            .into_reader()
            .take(max_bytes as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Error::network(format!("picture download: {}", e.kind())))?;
        if bytes.len() > max_bytes {
            return Err(Error::invalid("picture is too large"));
        }
        Ok(Fetch::Body(Body {
            bytes,
            content_type,
            max_age_secs,
            etag,
        }))
    }
}

fn transport_error(e: ureq::Error) -> Error {
    match e {
        ureq::Error::HostNotFound => Error::network("host not found or not public"),
        ureq::Error::Timeout(_) => Error::network("timed out"),
        ureq::Error::ConnectionFailed => Error::network("connection failed"),
        ureq::Error::Io(io) => Error::network(format!("connection error: {}", io.kind())),
        ureq::Error::TooManyRedirects => Error::network("too many redirects"),
        other => Error::network(format!("picture lookup: {other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_and_addresses() {
        assert!(check_url("https://gravatar.com/avatar/x", false).is_ok());
        assert!(check_url("http://gravatar.com/avatar/x", false).is_err());
        assert!(check_url("http://127.0.0.1:1/x", false).is_err());
        assert!(check_url("http://127.0.0.1:1/x", true).is_ok());
        assert!(check_url("http://10.0.0.1/x", true).is_err());
        assert!(check_url("https://user:pw@example.com/x", false).is_err());
        assert!(check_url("file:///etc/passwd", true).is_err());
        for private in [
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "127.0.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:192.168.0.1",
        ] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in ["1.1.1.1", "142.250.1.1", "2606:4700::1111"] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
    }

    #[test]
    fn get_against_loopback_sends_no_cookies_and_caps_bodies() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for _ in 0..4 {
                let request = server.recv().unwrap();
                let cookie = request.headers().iter().any(|h| h.field.equiv("Cookie"));
                let referer = request.headers().iter().any(|h| h.field.equiv("Referer"));
                seen.push((request.url().to_owned(), cookie, referer));
                let response = match request.url() {
                    "/set" => tiny_http::Response::from_data(b"ok".to_vec())
                        .with_header(
                            "Set-Cookie: track=1; Path=/"
                                .parse::<tiny_http::Header>()
                                .unwrap(),
                        )
                        .with_header(
                            "Cache-Control: max-age=600"
                                .parse::<tiny_http::Header>()
                                .unwrap(),
                        )
                        .with_header("ETag: \"v1\"".parse::<tiny_http::Header>().unwrap()),
                    "/big" => tiny_http::Response::from_data(vec![1u8; 5000]),
                    _ => tiny_http::Response::from_data(Vec::new()).with_status_code(404),
                };
                request.respond(response).unwrap();
            }
            seen
        });
        let client = Client::new(true);
        let base = format!("http://127.0.0.1:{port}");
        let Fetch::Body(body) = client.get(&format!("{base}/set"), 100, None).unwrap() else {
            panic!("expected a body");
        };
        assert_eq!(body.bytes, b"ok");
        assert_eq!(body.max_age_secs, Some(600));
        assert_eq!(body.etag.as_deref(), Some("\"v1\""));
        assert_eq!(
            client.get(&format!("{base}/missing"), 100, None).unwrap(),
            Fetch::Missing
        );
        assert!(client.get(&format!("{base}/big"), 100, None).is_err());
        let _ = client.get(&format!("{base}/again"), 100, None);
        let seen = handle.join().unwrap();
        assert!(
            seen.iter().all(|(_, cookie, referer)| !cookie && !referer),
            "no cookies or referers: {seen:?}"
        );
    }
}
