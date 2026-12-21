//! The bearer token MCP clients must present.
//!
//! Generated on first use, kept in the Keychain through
//! [`rumomail_core::mcp::SecretStore`], shown/copied/regenerated in Settings.
//! It must never be logged or written to the audit trail.

use rumomail_core::Result;
use rumomail_core::mcp::{MCP_TOKEN_SECRET, SecretStore};

/// Prefix that makes the token recognisable (secret scanners, support).
pub const TOKEN_PREFIX: &str = "rumomail_mcp_";
/// The prefix of tokens Romail 0.2.x generated. A stored token with it is
/// still the token: agents were configured with it, and replacing it would
/// disconnect every one of them.
pub const LEGACY_TOKEN_PREFIX: &str = "romail_mcp_";

/// Whether `token` looks like one RumoMail (or Romail 0.2.x) generated.
fn is_generated_token(token: &str) -> bool {
    [TOKEN_PREFIX, LEGACY_TOKEN_PREFIX]
        .iter()
        .any(|prefix| token.starts_with(prefix) && token.len() >= prefix.len() + 32)
}

/// A fresh random token: the prefix plus 64 hex characters carrying 244 bits
/// from the operating system's CSPRNG (two version-4 UUIDs).
pub fn generate_token() -> String {
    format!(
        "{TOKEN_PREFIX}{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// Compare a presented token with the expected one without leaking, through
/// timing, how many leading bytes matched. (The length is not secret.)
pub fn tokens_match(presented: &str, expected: &str) -> bool {
    let (a, b) = (presented.as_bytes(), expected.as_bytes());
    if a.len() != b.len() || b.is_empty() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    std::hint::black_box(diff) == 0
}

/// Extract the token from an `Authorization` header value
/// (`Bearer <token>`, scheme case-insensitive). `None` if it is not a bearer
/// credential.
pub fn bearer_from_header(value: &str) -> Option<&str> {
    let value = value.trim();
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// The stored token, creating and storing one if there is none yet.
pub fn load_or_create_token(secrets: &dyn SecretStore) -> Result<String> {
    if let Some(token) = secrets.get(MCP_TOKEN_SECRET)?
        && is_generated_token(&token)
    {
        return Ok(token);
    }
    regenerate_token(secrets)
}

/// Replace the stored token (Settings > MCP > Regenerate). Existing clients
/// stop working until reconfigured.
pub fn regenerate_token(secrets: &dyn SecretStore) -> Result<String> {
    let token = generate_token();
    secrets.set(MCP_TOKEN_SECRET, &token)?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_from_romail_0_2_is_kept() {
        let secrets = rumomail_core::mcp::MemorySecretStore::default();
        let old = format!("{LEGACY_TOKEN_PREFIX}{}", "0123456789abcdef".repeat(4));
        secrets.set(MCP_TOKEN_SECRET, &old).unwrap();
        assert_eq!(load_or_create_token(&secrets).unwrap(), old);
        assert!(generate_token().starts_with(TOKEN_PREFIX));
    }
    use rumomail_core::mcp::MemorySecretStore;

    #[test]
    fn generated_tokens_are_long_unique_and_header_safe() {
        let a = generate_token();
        let b = generate_token();
        assert_ne!(a, b);
        assert!(a.starts_with(TOKEN_PREFIX));
        assert_eq!(a.len(), TOKEN_PREFIX.len() + 64);
        assert!(
            a[TOKEN_PREFIX.len()..]
                .chars()
                .all(|c| c.is_ascii_hexdigit())
        );
    }

    #[test]
    fn comparison() {
        let t = generate_token();
        assert!(tokens_match(&t, &t.clone()));
        assert!(!tokens_match(&t[..t.len() - 1], &t));
        assert!(!tokens_match(&format!("{t}0"), &t));
        let mut wrong = t.clone().into_bytes();
        let last = wrong.len() - 1;
        wrong[last] = if wrong[last] == b'0' { b'1' } else { b'0' };
        assert!(!tokens_match(std::str::from_utf8(&wrong).unwrap(), &t));
        // An empty expected token never matches, not even an empty one.
        assert!(!tokens_match("", ""));
    }

    #[test]
    fn bearer_header_parsing() {
        assert_eq!(bearer_from_header("Bearer abc"), Some("abc"));
        assert_eq!(bearer_from_header("  bearer   abc  "), Some("abc"));
        assert_eq!(bearer_from_header("BEARER abc"), Some("abc"));
        assert_eq!(bearer_from_header("Basic abc"), None);
        assert_eq!(bearer_from_header("Bearer"), None);
        assert_eq!(bearer_from_header("Bearer   "), None);
        assert_eq!(bearer_from_header(""), None);
    }

    #[test]
    fn load_or_create_is_stable_and_regenerate_replaces() {
        let secrets = MemorySecretStore::new();
        let first = load_or_create_token(&secrets).unwrap();
        assert_eq!(load_or_create_token(&secrets).unwrap(), first);
        assert_eq!(
            secrets.get(MCP_TOKEN_SECRET).unwrap().as_deref(),
            Some(first.as_str())
        );
        let second = regenerate_token(&secrets).unwrap();
        assert_ne!(second, first);
        assert_eq!(load_or_create_token(&secrets).unwrap(), second);
        assert!(!tokens_match(&first, &second));

        // A corrupt or truncated stored value is replaced, not served.
        secrets.set(MCP_TOKEN_SECRET, "short").unwrap();
        let healed = load_or_create_token(&secrets).unwrap();
        assert!(healed.starts_with(TOKEN_PREFIX) && healed.len() > 40);
    }
}
