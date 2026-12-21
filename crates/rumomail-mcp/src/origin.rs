//! Request-source checks for the loopback endpoint.
//!
//! Two independent defences, both applied before the request body is read:
//!
//! * **Peer address**: the socket is bound to `127.0.0.1`, and the peer of
//!   every connection must be a loopback address as well.
//! * **`Origin` header** (DNS-rebinding / malicious web page defence, as the
//!   MCP Streamable HTTP transport requires): a browser always sends
//!   `Origin` on cross-origin requests, so a request that carries one is
//!   accepted only if it names a loopback origin or one the user listed.
//!   Requests without the header come from non-browser clients and are
//!   allowed (they still need the bearer token).
//!
//! `Host` is checked too ([`host_allowed`]): with DNS rebinding the browser
//! connects to 127.0.0.1 but sends the attacker's host name.

use std::net::{IpAddr, SocketAddr};

/// Whether the connection's peer is on this machine.
pub fn is_loopback_peer(peer: Option<&SocketAddr>) -> bool {
    peer.is_some_and(|addr| match addr.ip() {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    })
}

/// Split `scheme://host[:port]` into its parts; `None` unless it is exactly
/// that shape (no path, query, userinfo or whitespace).
fn split_origin(origin: &str) -> Option<(&str, &str, Option<&str>)> {
    let (scheme, rest) = origin.split_once("://")?;
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', ' ', '\\']) {
        return None;
    }
    let (host, port) = split_host_port(rest)?;
    Some((scheme, host, port))
}

/// Split `host[:port]`, understanding bracketed IPv6 literals.
fn split_host_port(authority: &str) -> Option<(&str, Option<&str>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        return match after {
            "" => Some((host, None)),
            _ => Some((host, Some(after.strip_prefix(':')?))),
        };
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => Some((host, Some(port))),
        Some(_) => None,
        None => Some((authority, None)),
    }
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .is_ok_and(|ip| is_loopback_peer(Some(&SocketAddr::new(ip, 0))))
}

fn valid_port(port: Option<&str>) -> bool {
    port.is_none_or(|p| !p.is_empty() && p.len() <= 5 && p.parse::<u16>().is_ok())
}

/// Whether a request with this `Origin` header may proceed.
///
/// * `None` (header absent): allowed.
/// * `http`/`https` origins whose host is `localhost`, `127.0.0.0/8` or
///   `[::1]`, any port: allowed.
/// * An exact (case-insensitive) match with an entry of `extra`
///   (`McpConfig::allowed_origins`): allowed.
/// * Everything else, including `null`, malformed values and look-alikes
///   such as `http://localhost.evil.example` or `http://127.0.0.1@evil`:
///   rejected.
pub fn origin_allowed(origin: Option<&str>, extra: &[String]) -> bool {
    let Some(origin) = origin else {
        return true;
    };
    let origin = origin.trim();
    if extra
        .iter()
        .any(|allowed| allowed.trim().eq_ignore_ascii_case(origin))
    {
        return true;
    }
    match split_origin(origin) {
        Some((scheme, host, port)) => {
            (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
                && is_loopback_host(host)
                && valid_port(port)
        }
        None => false,
    }
}

/// Whether the `Host` header names this machine's loopback interface. An
/// absent header is rejected (HTTP/1.1 requires it).
pub fn host_allowed(host: Option<&str>) -> bool {
    host.map(str::trim)
        .and_then(split_host_port)
        .is_some_and(|(host, port)| is_loopback_host(host) && valid_port(port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_peers() {
        let ok = [
            "127.0.0.1:5000",
            "127.8.9.10:1",
            "[::1]:5000",
            "[::ffff:127.0.0.1]:9",
        ];
        for addr in ok {
            let addr: SocketAddr = addr.parse().unwrap();
            assert!(is_loopback_peer(Some(&addr)), "{addr}");
        }
        let bad = [
            "192.168.1.5:5000",
            "10.0.0.1:1",
            "8.8.8.8:53",
            "[fe80::1]:1",
            "[::ffff:10.0.0.1]:9",
            "0.0.0.0:1",
        ];
        for addr in bad {
            let addr: SocketAddr = addr.parse().unwrap();
            assert!(!is_loopback_peer(Some(&addr)), "{addr}");
        }
        assert!(!is_loopback_peer(None));
    }

    #[test]
    fn origins() {
        let none: [String; 0] = [];
        assert!(origin_allowed(None, &none));
        let ok = [
            "http://localhost",
            "http://localhost:3000",
            "HTTP://LOCALHOST:3000",
            "https://localhost:8443",
            "http://127.0.0.1:47800",
            "http://127.1.2.3",
            "http://[::1]:5173",
            "http://[::1]",
        ];
        for origin in ok {
            assert!(origin_allowed(Some(origin), &none), "{origin}");
        }
        let bad = [
            "",
            "null",
            "localhost",
            "http://",
            "http://evil.example",
            "https://evil.example:47800",
            "http://localhost.evil.example",
            "http://evil.example.localhost.attacker.net",
            "http://127.0.0.1.evil.example",
            "http://127.0.0.1@evil.example",
            "http://evil.example@127.0.0.1",
            "http://localhost:3000/path",
            "http://localhost:notaport",
            "http://localhost:",
            "http://localhost:99999",
            "http://192.168.1.10:3000",
            "http://0.0.0.0:3000",
            "file://localhost",
            "chrome-extension://abcdef",
            "http://[::1",
            "http://::1",
            "http://localhost evil",
        ];
        for origin in bad {
            assert!(!origin_allowed(Some(origin), &none), "{origin}");
        }
    }

    #[test]
    fn extra_origins_match_exactly() {
        let extra = vec!["https://app.example.com".to_owned()];
        assert!(origin_allowed(Some("https://app.example.com"), &extra));
        assert!(origin_allowed(Some("HTTPS://APP.EXAMPLE.COM"), &extra));
        assert!(!origin_allowed(
            Some("https://app.example.com.evil.net"),
            &extra
        ));
        assert!(!origin_allowed(Some("https://evil.example.com"), &extra));
        assert!(!origin_allowed(Some("http://app.example.com"), &extra));
        assert!(origin_allowed(Some("http://localhost:1"), &extra));
    }

    #[test]
    fn hosts() {
        for host in [
            "127.0.0.1:47800",
            "localhost:47800",
            "LOCALHOST",
            "[::1]:47800",
            "127.0.0.1",
        ] {
            assert!(host_allowed(Some(host)), "{host}");
        }
        for host in [
            "",
            "evil.example",
            "evil.example:47800",
            "localhost.evil.example:47800",
            "192.168.1.10:47800",
            "127.0.0.1:port",
            "127.0.0.1:47800:1",
        ] {
            assert!(!host_allowed(Some(host)), "{host}");
        }
        assert!(!host_allowed(None));
    }
}
