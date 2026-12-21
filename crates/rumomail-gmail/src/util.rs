//! Small shared helpers: base64url, random tokens, backoff arithmetic.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use rumomail_core::{Error, Result};
use std::time::Duration;

/// Encode bytes the way Gmail expects `raw` and attachment data: base64url.
pub fn b64url_encode(bytes: &[u8]) -> String {
    URL_SAFE.encode(bytes)
}

/// Unpadded base64url (PKCE challenge, random tokens).
pub fn b64url_encode_nopad(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// Decode Gmail's base64url. Gmail is not consistent about padding and some
/// producers emit the standard alphabet, so this is lenient: padding and
/// whitespace are stripped and both alphabets are accepted.
pub fn b64url_decode(data: &str) -> Result<Vec<u8>> {
    let cleaned: String = data
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '=')
        .map(|c| match c {
            '+' => '-',
            '/' => '_',
            other => other,
        })
        .collect();
    URL_SAFE_NO_PAD
        .decode(cleaned.as_bytes())
        .map_err(|e| Error::Invalid(format!("bad base64 data: {e}")))
}

/// Standard base64 (used by the MIME builder for attachments).
pub fn b64_encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

/// `n` bytes from the operating system's CSPRNG (via UUID v4 generation,
/// which draws 122 random bits per call from `getrandom`).
pub fn random_bytes(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n + 16);
    while out.len() < n {
        out.extend_from_slice(uuid::Uuid::new_v4().as_bytes());
    }
    out.truncate(n);
    out
}

/// A URL-safe random token carrying roughly `bytes * 7.6` bits of entropy.
pub fn random_token(bytes: usize) -> String {
    b64url_encode_nopad(&random_bytes(bytes))
}

/// A random factor in `[1 - spread, 1 + spread]` for backoff jitter.
pub fn jitter(spread: f64) -> f64 {
    let b = random_bytes(4);
    let unit = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f64 / u32::MAX as f64;
    1.0 - spread + 2.0 * spread * unit
}

/// Exponential backoff: `base * 2^attempt`, capped at `max`, with +/-20 %
/// jitter. `attempt` starts at 0.
pub fn backoff_delay(attempt: u32, base: Duration, max: Duration) -> Duration {
    let exp = base.as_millis() as f64 * 2f64.powi(attempt.min(20) as i32);
    let capped = exp.min(max.as_millis() as f64);
    Duration::from_millis((capped * jitter(0.2)).max(1.0) as u64)
}

/// A tiny deterministic PRNG (SplitMix64) for reproducible demo data. Not
/// for anything security-relevant.
#[derive(Clone, Debug)]
pub struct Prng(u64);

impl Prng {
    pub fn new(seed: u64) -> Self {
        Prng(seed ^ 0x9E37_79B9_7F4A_7C15)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in `0..n` (`n` > 0).
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n.max(1)
    }
    /// Uniform in `lo..=hi`.
    pub fn range(&mut self, lo: u64, hi: u64) -> u64 {
        lo + self.below(hi.saturating_sub(lo) + 1)
    }
    /// True with probability `percent` / 100.
    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_round_trip_and_lenient_decode() {
        let data = b"\xfb\xff\xfe hello world?>";
        let enc = b64url_encode(data);
        assert!(!enc.contains('+') && !enc.contains('/'));
        assert_eq!(b64url_decode(&enc).unwrap(), data);
        assert_eq!(b64url_decode(&b64url_encode_nopad(data)).unwrap(), data);
        // Standard alphabet and embedded newlines are tolerated.
        assert_eq!(b64url_decode(&b64_encode(data)).unwrap(), data);
        assert_eq!(b64url_decode("aGVs\r\nbG8=").unwrap(), b"hello");
        assert!(matches!(b64url_decode("a"), Err(Error::Invalid(_))));
    }

    #[test]
    fn random_tokens_are_distinct_and_url_safe() {
        let a = random_token(32);
        let b = random_token(32);
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(
            a.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_eq!(random_bytes(5).len(), 5);
    }

    #[test]
    fn backoff_grows_is_capped_and_jittered() {
        let base = Duration::from_secs(1);
        let max = Duration::from_secs(300);
        for attempt in 0..12 {
            let d = backoff_delay(attempt, base, max).as_millis() as f64;
            let nominal = (1000.0 * 2f64.powi(attempt as i32)).min(300_000.0);
            assert!(d >= nominal * 0.79 && d <= nominal * 1.21, "{attempt}: {d}");
        }
        for _ in 0..100 {
            let j = jitter(0.2);
            assert!((0.8..=1.2).contains(&j));
        }
    }

    #[test]
    fn prng_is_deterministic() {
        let mut a = Prng::new(7);
        let mut b = Prng::new(7);
        let xs: Vec<u64> = (0..10).map(|_| a.below(1000)).collect();
        let ys: Vec<u64> = (0..10).map(|_| b.below(1000)).collect();
        assert_eq!(xs, ys);
        let mut c = Prng::new(8);
        let zs: Vec<u64> = (0..10).map(|_| c.below(1000)).collect();
        assert_ne!(xs, zs);
        for _ in 0..100 {
            let v = a.range(3, 5);
            assert!((3..=5).contains(&v));
        }
    }
}
