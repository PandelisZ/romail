//! `romail://` deep links (widget taps, notifications, other apps).
//!
//! ```text
//! romail://inbox[?account=<email>]
//! romail://thread/<email>/<thread-id>
//! romail://label/<email>/<label-id>
//! romail://compose[?account=<email>&to=<list>&cc=<list>&subject=<s>&body=<s>]
//! ```
//!
//! Accounts are named by e-mail address (stable across reinstalls, and what
//! the widget snapshot has). Components are percent-encoded UTF-8.
//!
//! **Links are untrusted input**: any app or web page can ask macOS to open
//! one. Parsing is strict, sizes are capped, and a link only ever
//! *navigates* or *pre-fills*: `compose` opens the composer with the fields
//! filled in and never sends; nothing in a link can trigger a mail action.

use std::fmt;

/// The URL scheme registered by `Romail.app` (`CFBundleURLSchemes`).
pub const URL_SCHEME: &str = "romail";

/// Caps on what a link may carry.
pub const MAX_LINK_BYTES: usize = 16 * 1024;
const MAX_ID_CHARS: usize = 256;
const MAX_SUBJECT_CHARS: usize = 998;
const MAX_BODY_CHARS: usize = 8000;

/// A parsed `romail://` link.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DeepLink {
    /// Show the Inbox (of one account, or unified).
    Inbox { account: Option<String> },
    /// Open a thread in the reader.
    Thread { account: String, thread_id: String },
    /// Show a label's thread list.
    Label { account: String, label_id: String },
    /// Open the composer, pre-filled. Never sends.
    Compose {
        account: Option<String>,
        /// Raw recipient lists as typed (comma-separated); the composer
        /// parses them with `Address::parse_list`.
        to: String,
        cc: String,
        subject: String,
        body: String,
    },
}

impl DeepLink {
    pub fn thread(account_email: &str, thread_id: &str) -> DeepLink {
        DeepLink::Thread {
            account: account_email.to_lowercase(),
            thread_id: thread_id.to_owned(),
        }
    }

    pub fn compose() -> DeepLink {
        DeepLink::Compose {
            account: None,
            to: String::new(),
            cc: String::new(),
            subject: String::new(),
            body: String::new(),
        }
    }

    /// **(A3, round 4)** Parse an RFC 6068 `mailto:` URL into a
    /// [`DeepLink::Compose`] (pre-fill only, never sends). Same caps and
    /// header-injection rules as `romail://compose`: only `to`, `cc`, `bcc`,
    /// `subject` and `body` hfields are accepted (others are ignored), CR/LF
    /// in any hfield other than `body` rejects the link, sizes are capped,
    /// and the recipient count is capped. The composer adds `bcc` to
    /// `DeepLink::Compose` when it implements this.
    ///
    /// STUB (app-items: composer): returns `None` (refused) until then.
    pub fn parse_mailto(url: &str) -> Option<DeepLink> {
        let _ = url;
        None
    }

    /// Parse a link. `None` for anything that is not a well-formed Romail
    /// link (wrong scheme, unknown host, missing parts, bad encoding,
    /// oversized fields, control characters in ids).
    pub fn parse(url: &str) -> Option<DeepLink> {
        if url.len() > MAX_LINK_BYTES {
            return None;
        }
        let url = url.trim();
        let (scheme, rest) = url.split_once(':')?;
        if !scheme.eq_ignore_ascii_case(URL_SCHEME) {
            return None;
        }
        let rest = rest.strip_prefix("//")?;
        let rest = rest.split('#').next().unwrap_or(rest);
        let (path, query) = match rest.split_once('?') {
            Some((p, q)) => (p, q),
            None => (rest, ""),
        };
        let mut segments = path.split('/').filter(|s| !s.is_empty());
        let host = segments.next()?.to_ascii_lowercase();
        let parts: Vec<String> = segments.map(decode).collect::<Option<_>>()?;

        let mut params: Vec<(String, String)> = Vec::new();
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            params.push((decode(k)?, decode(&v.replace('+', " "))?));
        }
        let param = |name: &str| {
            params
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        };
        let account_param = || match param("account") {
            Some(a) => valid_email(&a).map(Some),
            None => Some(None),
        };

        match (host.as_str(), parts.as_slice()) {
            ("inbox", []) => Some(DeepLink::Inbox {
                account: account_param()?,
            }),
            ("thread", [account, id]) => Some(DeepLink::Thread {
                account: valid_email(account)?,
                thread_id: valid_id(id)?,
            }),
            ("label", [account, id]) => Some(DeepLink::Label {
                account: valid_email(account)?,
                label_id: valid_id(id)?,
            }),
            ("compose", []) => {
                let text = |name: &str, max: usize| {
                    let v = param(name).unwrap_or_default();
                    (v.chars().count() <= max).then_some(v)
                };
                let line = |name: &str, max: usize| {
                    text(name, max).filter(|v| !v.chars().any(char::is_control))
                };
                Some(DeepLink::Compose {
                    account: account_param()?,
                    to: line("to", MAX_BODY_CHARS)?,
                    cc: line("cc", MAX_BODY_CHARS)?,
                    subject: line("subject", MAX_SUBJECT_CHARS)?,
                    body: text("body", MAX_BODY_CHARS)?,
                })
            }
            _ => None,
        }
    }
}

/// Canonical URL form; `DeepLink::parse(&link.to_string()) == Some(link)`
/// for every link that `parse` can produce.
impl fmt::Display for DeepLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{URL_SCHEME}://")?;
        match self {
            DeepLink::Inbox { account } => {
                f.write_str("inbox")?;
                if let Some(a) = account {
                    write!(f, "?account={}", encode(a))?;
                }
                Ok(())
            }
            DeepLink::Thread { account, thread_id } => {
                write!(f, "thread/{}/{}", encode(account), encode(thread_id))
            }
            DeepLink::Label { account, label_id } => {
                write!(f, "label/{}/{}", encode(account), encode(label_id))
            }
            DeepLink::Compose {
                account,
                to,
                cc,
                subject,
                body,
            } => {
                f.write_str("compose")?;
                let mut sep = '?';
                let fields = [
                    ("account", account.as_deref().unwrap_or("")),
                    ("to", to.as_str()),
                    ("cc", cc.as_str()),
                    ("subject", subject.as_str()),
                    ("body", body.as_str()),
                ];
                for (name, value) in fields {
                    if !value.is_empty() {
                        write!(f, "{sep}{name}={}", encode(value))?;
                        sep = '&';
                    }
                }
                Ok(())
            }
        }
    }
}

fn valid_email(s: &str) -> Option<String> {
    let s = s.trim();
    let (local, domain) = s.split_once('@')?;
    let ok = !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && s.chars().count() <= MAX_ID_CHARS
        && !s.chars().any(|c| c.is_whitespace() || c.is_control());
    ok.then(|| s.to_lowercase())
}

fn valid_id(s: &str) -> Option<String> {
    let ok = !s.is_empty()
        && s.chars().count() <= MAX_ID_CHARS
        && !s.chars().any(|c| c.is_whitespace() || c.is_control());
    ok.then(|| s.to_owned())
}

/// Percent-encode everything except RFC 3986 unreserved characters.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Percent-decode; `None` on a malformed escape or invalid UTF-8.
fn decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = bytes.get(i + 1..i + 3)?;
            let hex = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_form() {
        assert_eq!(
            DeepLink::parse("romail://inbox"),
            Some(DeepLink::Inbox { account: None })
        );
        assert_eq!(
            DeepLink::parse("ROMAIL://inbox/?account=Ada%40Example.com"),
            Some(DeepLink::Inbox {
                account: Some("ada@example.com".into())
            })
        );
        assert_eq!(
            DeepLink::parse("romail://thread/ada%40example.com/18c2f0a1"),
            Some(DeepLink::thread("ada@example.com", "18c2f0a1"))
        );
        assert_eq!(
            DeepLink::parse("romail://label/ada@example.com/Label_12"),
            Some(DeepLink::Label {
                account: "ada@example.com".into(),
                label_id: "Label_12".into()
            })
        );
        assert_eq!(
            DeepLink::parse("romail://compose"),
            Some(DeepLink::compose())
        );
        assert_eq!(
            DeepLink::parse(
                "romail://compose?to=bob%40x.org,%20eve%40y.org&subject=Hello+there&body=Line%201%0ALine%202&account=ada%40example.com&ignored=1"
            ),
            Some(DeepLink::Compose {
                account: Some("ada@example.com".into()),
                to: "bob@x.org, eve@y.org".into(),
                cc: String::new(),
                subject: "Hello there".into(),
                body: "Line 1\nLine 2".into(),
            })
        );
    }

    #[test]
    fn rejects_malformed_and_hostile_links() {
        let long_body = format!("romail://compose?body={}", "a".repeat(MAX_BODY_CHARS + 1));
        let huge = format!("romail://compose?body={}", "a".repeat(MAX_LINK_BYTES));
        let bad = [
            "",
            "romail:",
            "romail:inbox",
            "romail://",
            "https://inbox",
            "mailto:ada@example.com",
            "romail://unknown",
            "romail://send?to=a@b.c",
            "romail://thread",
            "romail://thread/ada@example.com",
            "romail://thread/ada@example.com/t1/extra",
            "romail://thread/not-an-email/t1",
            "romail://thread/ada@example.com/bad%0Aid",
            "romail://thread/ada@example.com/%ZZ",
            "romail://thread/ada@example.com/%FF",
            "romail://thread/ada@example.com/trunc%2",
            "romail://inbox?account=nope",
            "romail://inbox/extra",
            "romail://compose/extra",
            "romail://compose?subject=two%0D%0ABcc:%20x@y.z",
            "romail://compose?to=a@b.c%0Abcc",
            long_body.as_str(),
            huge.as_str(),
        ];
        for url in bad {
            assert_eq!(DeepLink::parse(url), None, "{url:?}");
        }
    }

    #[test]
    fn display_round_trips() {
        let links = [
            DeepLink::Inbox { account: None },
            DeepLink::Inbox {
                account: Some("ada@example.com".into()),
            },
            DeepLink::thread("Ada+tag@Example.com", "18c2/odd"),
            DeepLink::Label {
                account: "ada@example.com".into(),
                label_id: "Label_12".into(),
            },
            DeepLink::compose(),
            DeepLink::Compose {
                account: Some("ada@example.com".into()),
                to: "\"Bob, Jr.\" <bob@x.org>".into(),
                cc: "ève@y.org".into(),
                subject: "Ünïcode & symbols = 100%?".into(),
                body: "Hello,\n\nline two + three\n".into(),
            },
        ];
        for link in links {
            let url = link.to_string();
            assert!(url.starts_with("romail://"), "{url}");
            assert!(url.is_ascii(), "{url}");
            assert_eq!(DeepLink::parse(&url), Some(link.clone()), "{url}");
        }
        assert_eq!(
            DeepLink::thread("ada@example.com", "18c2").to_string(),
            "romail://thread/ada%40example.com/18c2"
        );
        assert_eq!(DeepLink::compose().to_string(), "romail://compose");
    }
}
