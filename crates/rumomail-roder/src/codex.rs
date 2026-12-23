//! ChatGPT through the sign-in of a Codex on this computer.
//!
//! Only its access token is taken, which lasts some days, and never the
//! refresh token: that one works once, so using it here would sign the user
//! out of Codex. Codex renews its own; [`renew`] then takes the new one.
//! Nothing of Codex is ever written to.

use base64::Engine as _;
use roder_codex_auth::{Store, Tokens};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// A token that ends sooner is not worth starting with.
const LEFT: i64 = 5 * 60 * 1000;

fn file() -> Option<PathBuf> {
    let home = std::env::var_os("CODEX_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(std::env::home_dir()?.join(".codex")))?;
    Some(home.join("auth.json"))
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |it| it.as_millis() as i64)
}

/// When a token ends, in milliseconds. It is only read, not verified: that
/// is the server's part.
fn expires(token: &str) -> Option<i64> {
    let claims = token.split('.').nth(1)?.trim_end_matches('=');
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims)
        .ok()?;
    let claims: Value = serde_json::from_slice(&claims).ok()?;
    claims["exp"].as_i64()?.checked_mul(1000)
}

/// Codex's ChatGPT access, if it has one that still works. A Codex that uses
/// an API key, or keeps its sign-in in the Keychain, has none here.
fn read(file: &Path, now: i64) -> Option<Tokens> {
    let auth: Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
    let tokens = &auth["tokens"];
    let access = tokens["access_token"].as_str()?.to_owned();
    let expires = expires(&access).filter(|at| *at > now + LEFT)?;
    Some(Tokens {
        token_type: "oauth".into(),
        refresh: String::new(),
        access,
        expires,
        account_id: tokens["account_id"].as_str().unwrap_or_default().into(),
    })
}

/// Whether these work on their own, now or after a refresh.
fn works(tokens: &Tokens, now: i64) -> bool {
    !tokens.refresh.trim().is_empty()
        || (!tokens.access.trim().is_empty() && tokens.expires > now + LEFT)
}

/// What to keep instead of `kept`, which came from Codex before.
fn newer(kept: &Tokens, codex: Option<Tokens>) -> Option<Tokens> {
    let borrowed = kept.refresh.trim().is_empty() && !kept.access.trim().is_empty();
    codex.filter(|it| borrowed && it.expires > kept.expires && it.account_id == kept.account_id)
}

fn kept(store: &Store) -> Tokens {
    match store.has_tokens() {
        true => store.load().unwrap_or_default(),
        false => Tokens::default(),
    }
}

/// Whether ChatGPT can be used through Codex's sign-in.
pub fn available() -> bool {
    file().is_some_and(|file| read(&file, now()).is_some())
}

/// Use Codex's sign-in from now on. `false`: it has none that works. A
/// sign-in of Roder's own is left as it is.
pub fn adopt() -> bool {
    let store = Store::new();
    if works(&kept(&store), now()) {
        return true;
    }
    file()
        .and_then(|file| read(&file, now()))
        .is_some_and(|tokens| store.save(tokens).is_ok())
}

/// Take over the token Codex has renewed since [`adopt`]. Does nothing for a
/// sign-in of Roder's own, or if Codex's was never adopted. Whether there is
/// a sign-in that works.
pub fn renew() -> bool {
    let store = Store::new();
    let kept = kept(&store);
    if works(&kept, now()) {
        return true;
    }
    newer(&kept, file().and_then(|file| read(&file, now())))
        .is_some_and(|tokens| store.save(tokens).is_ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn token(expires: i64) -> String {
        let claims = serde_json::json!({ "exp": expires / 1000 }).to_string();
        let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
        format!("head.{claims}.signature")
    }

    fn auth(json: Value) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("auth.json");
        std::fs::write(&file, json.to_string()).unwrap();
        (dir, file)
    }

    #[test]
    fn a_signed_in_codex_lends_its_access_and_nothing_else() {
        let access = token(NOW + 86_400_000);
        let (_dir, file) = auth(serde_json::json!({
            "auth_mode": "chatgpt",
            "tokens": { "access_token": access, "refresh_token": "once", "account_id": "a" },
        }));
        let before = std::fs::read(&file).unwrap();
        let tokens = read(&file, NOW).unwrap();
        assert_eq!(tokens.access, access);
        assert_eq!(tokens.account_id, "a");
        assert_eq!(tokens.expires, NOW + 86_400_000);
        assert!(tokens.refresh.is_empty(), "Codex would be signed out");
        assert!(works(&tokens, NOW) && !works(&tokens, NOW + 86_400_000));
        assert_eq!(std::fs::read(&file).unwrap(), before);
    }

    #[test]
    fn a_codex_without_a_working_sign_in_lends_nothing() {
        let expired = serde_json::json!({ "tokens": { "access_token": token(NOW - 1000) } });
        let api_key =
            serde_json::json!({ "auth_mode": "apikey", "OPENAI_API_KEY": "sk", "tokens": null });
        let odd = serde_json::json!({ "tokens": { "access_token": "not-a-token" } });
        for json in [expired, api_key, odd] {
            let (_dir, file) = auth(json);
            assert!(read(&file, NOW).is_none());
        }
        assert!(read(Path::new("/no/such/auth.json"), NOW).is_none());
    }

    #[test]
    fn only_a_borrowed_sign_in_is_replaced_by_a_newer_one() {
        let tokens = |refresh: &str, expires, account: &str| Tokens {
            token_type: "oauth".into(),
            refresh: refresh.into(),
            access: "access".into(),
            expires,
            account_id: account.into(),
        };
        let codex = || Some(tokens("", NOW + 9, "a"));
        assert!(newer(&tokens("", NOW, "a"), codex()).is_some());
        assert!(newer(&tokens("own", NOW, "a"), codex()).is_none());
        assert!(newer(&tokens("", NOW + 9, "a"), codex()).is_none());
        assert!(
            newer(&tokens("", NOW, "b"), codex()).is_none(),
            "someone else signed in to Codex: mail does not follow"
        );
        assert!(
            newer(&Tokens::default(), codex()).is_none(),
            "never adopted"
        );
    }
}
