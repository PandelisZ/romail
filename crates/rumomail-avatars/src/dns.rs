//! A minimal DNS TXT lookup for BIMI (`default._bimi.<domain>`).
//!
//! Production asks the system resolver through libresolv's `res_9_query`
//! (so VPN / scoped resolvers and the system cache apply); tests point
//! [`crate::sources::Endpoints::dns_override`] at a loopback UDP server and
//! the same wire-format code talks to it directly. Only the answer section's
//! TXT records are read; everything is bounds-checked (hostile resolvers
//! cannot make the parser panic or loop).

use rumomail_core::{Error, Result};
use std::time::Duration;

const TYPE_TXT: u16 = 16;
const CLASS_IN: u16 = 1;
/// Largest answer read.
const MAX_ANSWER: usize = 8192;

/// TXT strings of `name` (each record's character-strings joined), or an
/// empty list when the name has no TXT records (NXDOMAIN included).
pub fn txt_lookup(name: &str, server: Option<&str>) -> Result<Vec<String>> {
    if !valid_name(name) {
        return Err(Error::invalid("dns: invalid name"));
    }
    let answer = match server {
        Some(server) => udp_query(name, server)?,
        None => system_query(name)?,
    };
    match answer {
        Some(bytes) => parse_txt_answer(&bytes),
        None => Ok(Vec::new()),
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

/// Wire-format query for `name` IN TXT with id `id` and RD set.
pub fn build_query(name: &str, id: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(name.len() + 18);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&[0x01, 0x00]); // RD
    out.extend_from_slice(&[0, 1, 0, 0, 0, 0, 0, 0]); // 1 question
    for label in name.trim_end_matches('.').split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out.extend_from_slice(&TYPE_TXT.to_be_bytes());
    out.extend_from_slice(&CLASS_IN.to_be_bytes());
    out
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at + 1)?]))
}

/// Skip a (possibly compressed) name starting at `at`; returns the offset
/// after it.
fn skip_name(b: &[u8], mut at: usize) -> Option<usize> {
    for _ in 0..128 {
        let len = *b.get(at)?;
        match len {
            0 => return Some(at + 1),
            l if l & 0xC0 == 0xC0 => return Some(at + 2),
            l if l & 0xC0 == 0 => at += 1 + usize::from(l),
            _ => return None,
        }
    }
    None
}

/// TXT records of a DNS answer. `Ok(vec![])` for NXDOMAIN / no data;
/// an error for malformed answers or server failures.
pub fn parse_txt_answer(b: &[u8]) -> Result<Vec<String>> {
    let bad = || Error::network("dns: malformed answer");
    if b.len() < 12 {
        return Err(bad());
    }
    let flags = u16_at(b, 2).ok_or_else(bad)?;
    let rcode = flags & 0x000F;
    match rcode {
        0 => {}
        3 => return Ok(Vec::new()), // NXDOMAIN
        _ => {
            return Err(Error::network(format!(
                "dns: server answered rcode {rcode}"
            )));
        }
    }
    let qd = u16_at(b, 4).ok_or_else(bad)?;
    let an = u16_at(b, 6).ok_or_else(bad)?;
    let mut at = 12;
    for _ in 0..qd.min(8) {
        at = skip_name(b, at).ok_or_else(bad)? + 4;
    }
    let mut out = Vec::new();
    for _ in 0..an.min(32) {
        at = skip_name(b, at).ok_or_else(bad)?;
        let rtype = u16_at(b, at).ok_or_else(bad)?;
        let rdlen = usize::from(u16_at(b, at + 8).ok_or_else(bad)?);
        let start = at + 10;
        let rdata = b.get(start..start + rdlen).ok_or_else(bad)?;
        at = start + rdlen;
        if rtype != TYPE_TXT {
            continue; // CNAMEs and the like
        }
        let mut text = Vec::new();
        let mut i = 0;
        while i < rdata.len() {
            let len = usize::from(rdata[i]);
            let chunk = rdata.get(i + 1..i + 1 + len).ok_or_else(bad)?;
            text.extend_from_slice(chunk);
            i += 1 + len;
        }
        out.push(String::from_utf8_lossy(&text).into_owned());
    }
    Ok(out)
}

fn udp_query(name: &str, server: &str) -> Result<Option<Vec<u8>>> {
    use std::net::UdpSocket;
    let socket = UdpSocket::bind("127.0.0.1:0")
        .or_else(|_| UdpSocket::bind("0.0.0.0:0"))
        .map_err(|e| Error::network(format!("dns: {e}")))?;
    socket
        .set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| Error::network(format!("dns: {e}")))?;
    let id = (std::process::id() as u16) ^ (name.len() as u16).rotate_left(7);
    socket
        .send_to(&build_query(name, id), server)
        .map_err(|e| Error::network(format!("dns: {e}")))?;
    let mut buf = vec![0u8; MAX_ANSWER];
    let (n, _) = socket
        .recv_from(&mut buf)
        .map_err(|e| Error::network(format!("dns: {e}")))?;
    buf.truncate(n);
    if u16_at(&buf, 0) != Some(id) {
        return Err(Error::network("dns: mismatched answer"));
    }
    Ok(Some(buf))
}

#[cfg(target_os = "macos")]
fn system_query(name: &str) -> Result<Option<Vec<u8>>> {
    use std::ffi::{CString, c_char, c_int};
    #[link(name = "resolv")]
    unsafe extern "C" {
        fn res_9_query(
            dname: *const c_char,
            class: c_int,
            kind: c_int,
            answer: *mut u8,
            anslen: c_int,
        ) -> c_int;
    }
    let cname = CString::new(name).map_err(|_| Error::invalid("dns: invalid name"))?;
    let mut buf = vec![0u8; MAX_ANSWER];
    // SAFETY: `cname` is NUL-terminated, `buf` is writable for its length.
    let n = unsafe {
        res_9_query(
            cname.as_ptr(),
            c_int::from(CLASS_IN),
            c_int::from(TYPE_TXT),
            buf.as_mut_ptr(),
            buf.len() as c_int,
        )
    };
    if n < 0 {
        unsafe extern "C" {
            static h_errno: c_int;
        }
        // SAFETY: plain read of libSystem's global; only this thread queries.
        let code = unsafe { h_errno };
        // HOST_NOT_FOUND (NXDOMAIN) and NO_DATA: no record, a cacheable
        // answer. TRY_AGAIN / NO_RECOVERY (offline, SERVFAIL): an error, so
        // an unreachable network never caches "this domain has no BIMI".
        return match code {
            1 | 4 => Ok(None),
            _ => Err(Error::network(format!("dns: lookup failed ({code})"))),
        };
    }
    buf.truncate((n as usize).min(MAX_ANSWER));
    Ok(Some(buf))
}

#[cfg(not(target_os = "macos"))]
fn system_query(_name: &str) -> Result<Option<Vec<u8>>> {
    Ok(None)
}

/// Test helper: a wire-format answer to `query` carrying `txt` records.
pub fn build_txt_answer(query: &[u8], txt: &[&str], rcode: u8) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(query.get(..2).unwrap_or(&[0, 0]));
    out.extend_from_slice(&[0x81, 0x80 | (rcode & 0x0F)]);
    out.extend_from_slice(&[0, 1]);
    out.extend_from_slice(&(txt.len() as u16).to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(query.get(12..).unwrap_or(&[]));
    for record in txt {
        out.extend_from_slice(&[0xC0, 12]);
        out.extend_from_slice(&TYPE_TXT.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out.extend_from_slice(&300u32.to_be_bytes());
        let chunks: Vec<&[u8]> = record.as_bytes().chunks(255).collect();
        let rdlen: usize = chunks.iter().map(|c| c.len() + 1).sum();
        out.extend_from_slice(&(rdlen as u16).to_be_bytes());
        for chunk in chunks {
            out.push(chunk.len() as u8);
            out.extend_from_slice(chunk);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_and_answer_round_trip() {
        let q = build_query("default._bimi.example.com", 0x1234);
        assert_eq!(&q[..2], &[0x12, 0x34]);
        let long = "v=BIMI1; l=https://example.com/".to_owned() + &"x".repeat(300);
        let a = build_txt_answer(&q, &["v=BIMI1; l=https://example.com/logo.svg", &long], 0);
        let txt = parse_txt_answer(&a).unwrap();
        assert_eq!(txt[0], "v=BIMI1; l=https://example.com/logo.svg");
        assert_eq!(txt[1], long, "multi-string records are joined");
        assert!(
            parse_txt_answer(&build_txt_answer(&q, &[], 3))
                .unwrap()
                .is_empty()
        );
        assert!(parse_txt_answer(&build_txt_answer(&q, &[], 2)).is_err());
    }

    #[test]
    fn hostile_answers_are_errors_not_panics() {
        assert!(parse_txt_answer(&[]).is_err());
        assert!(parse_txt_answer(&[0; 11]).is_err());
        let q = build_query("a.example", 1);
        let mut a = build_txt_answer(&q, &["hello"], 0);
        // Claim a huge rdata length.
        let len = a.len();
        a[len - 7] = 0xFF;
        assert!(parse_txt_answer(&a).is_err());
        // Compression loop / garbage: bounded.
        let mut loopy = vec![0, 1, 0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0];
        loopy.extend_from_slice(&[0x40; 300]);
        assert!(parse_txt_answer(&loopy).is_err());
        for n in 0..a.len() {
            let _ = parse_txt_answer(&a[..n]);
        }
    }

    #[test]
    fn names_are_validated() {
        assert!(valid_name("default._bimi.example.com"));
        assert!(!valid_name("a..b"));
        assert!(!valid_name("evil\0.com"));
        assert!(!valid_name(&"a".repeat(64)));
        assert!(txt_lookup("bad name", Some("127.0.0.1:9")).is_err());
    }

    #[test]
    fn udp_lookup_against_a_loopback_server() {
        let server = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap().to_string();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            let (n, from) = server.recv_from(&mut buf).unwrap();
            let answer = build_txt_answer(&buf[..n], &["v=BIMI1; l=https://x.example/l.svg"], 0);
            server.send_to(&answer, from).unwrap();
        });
        let txt = txt_lookup("default._bimi.x.example", Some(&addr)).unwrap();
        assert_eq!(txt, vec!["v=BIMI1; l=https://x.example/l.svg".to_owned()]);
        handle.join().unwrap();
    }
}
