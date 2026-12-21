//! `rumomail://` deep links (widget taps, notifications, other apps).
//!
//! ```text
//! rumomail://inbox[?account=<email>]
//! rumomail://thread/<email>/<thread-id>
//! rumomail://label/<email>/<label-id>
//! rumomail://compose[?account=<email>&to=<list>&cc=<list>&bcc=<list>&subject=<s>&body=<s>]
//! mailto:<list>[?to=<list>&cc=<list>&bcc=<list>&subject=<s>&body=<s>]   (RFC 6068)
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

/// The URL scheme registered by `RumoMail.app` (`CFBundleURLSchemes`).
/// Links RumoMail makes use it.
pub const URL_SCHEME: &str = "rumomail";
/// The scheme of Romail 0.2.x, before the rename. Still registered by the
/// bundle and parsed exactly like [`URL_SCHEME`], so links that people,
/// agents and canvases saved before the rename keep opening.
pub const LEGACY_URL_SCHEME: &str = "romail";

/// Caps on what a link may carry.
pub const MAX_LINK_BYTES: usize = 16 * 1024;
const MAX_ID_CHARS: usize = 256;
const MAX_SUBJECT_CHARS: usize = 998;
const MAX_BODY_CHARS: usize = 8000;
/// The scheme RumoMail handles when the user makes it the default mail app.
pub const MAILTO_SCHEME: &str = "mailto";
/// At most this many recipients (to + cc + bcc) in one `mailto:` link.
pub const MAX_MAILTO_RECIPIENTS: usize = 50;

/// A parsed `rumomail://` link.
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
        /// Blind copies (`mailto:?bcc=`), same form as `to`.
        bcc: String,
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
            bcc: String::new(),
            subject: String::new(),
            body: String::new(),
        }
    }

    /// **(A3)** Parse an RFC 6068 `mailto:` URL into a [`DeepLink::Compose`]
    /// (pre-fill only, never sends; `account` is `None`, the caller picks
    /// it). The same caps and header-injection rules as `rumomail://compose`:
    ///
    /// * only the `to`, `cc`, `bcc`, `subject` and `body` hfields are taken
    ///   (names are case-insensitive, repeated recipient fields add up);
    ///   every other hfield (`from`, `in-reply-to`, `x-*` …) is ignored, so
    ///   a link can never set a header of its own;
    /// * a control character (CR, LF, NUL …) in a recipient or the subject
    ///   refuses the whole link; the body keeps line breaks (CRLF becomes
    ///   LF) and tabs and refuses other control characters;
    /// * the link is at most [`MAX_LINK_BYTES`], the subject 998 and the
    ///   body 8000 characters, an address 256, and to + cc + bcc together at
    ///   most [`MAX_MAILTO_RECIPIENTS`] addresses; anything over refuses the
    ///   link rather than truncating what the user would send;
    /// * `+` is a literal plus (RFC 6068), not a space.
    pub fn parse_mailto(url: &str) -> Option<DeepLink> {
        if url.len() > MAX_LINK_BYTES {
            return None;
        }
        let url = url.trim();
        let (scheme, rest) = url.split_once(':')?;
        if !scheme.eq_ignore_ascii_case(MAILTO_SCHEME) {
            return None;
        }
        let rest = rest.split('#').next().unwrap_or(rest);
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));

        let mut to: Vec<String> = Vec::new();
        let mut cc: Vec<String> = Vec::new();
        let mut bcc: Vec<String> = Vec::new();
        let mut subject: Option<String> = None;
        let mut body: Option<String> = None;
        mailto_recipients(&decode(path)?, &mut to)?;
        for pair in query.split('&').filter(|p| !p.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let name = decode(name)?.to_ascii_lowercase();
            let value = decode(value)?;
            match name.as_str() {
                "to" => mailto_recipients(&value, &mut to)?,
                "cc" => mailto_recipients(&value, &mut cc)?,
                "bcc" => mailto_recipients(&value, &mut bcc)?,
                "subject" => {
                    if value.chars().any(char::is_control)
                        || value.chars().count() > MAX_SUBJECT_CHARS
                    {
                        return None;
                    }
                    subject.get_or_insert(value);
                }
                "body" => {
                    let value = value.replace("\r\n", "\n").replace('\r', "\n");
                    if value
                        .chars()
                        .any(|c| c.is_control() && c != '\n' && c != '\t')
                        || value.chars().count() > MAX_BODY_CHARS
                    {
                        return None;
                    }
                    body.get_or_insert(value);
                }
                // Not a field a link may set; dropped.
                _ => {}
            }
        }
        if to.len() + cc.len() + bcc.len() > MAX_MAILTO_RECIPIENTS {
            return None;
        }
        Some(DeepLink::Compose {
            account: None,
            to: to.join(", "),
            cc: cc.join(", "),
            bcc: bcc.join(", "),
            subject: subject.unwrap_or_default(),
            body: body.unwrap_or_default(),
        })
    }

    /// Parse either form RumoMail opens: a `rumomail://` link or a `mailto:`.
    pub fn parse_any(url: &str) -> Option<DeepLink> {
        DeepLink::parse(url).or_else(|| DeepLink::parse_mailto(url))
    }

    /// Parse a link. `None` for anything that is not a well-formed RumoMail
    /// link (wrong scheme, unknown host, missing parts, bad encoding,
    /// oversized fields, control characters in ids).
    pub fn parse(url: &str) -> Option<DeepLink> {
        if url.len() > MAX_LINK_BYTES {
            return None;
        }
        let url = url.trim();
        let (scheme, rest) = url.split_once(':')?;
        if !scheme.eq_ignore_ascii_case(URL_SCHEME)
            && !scheme.eq_ignore_ascii_case(LEGACY_URL_SCHEME)
        {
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
                    bcc: line("bcc", MAX_BODY_CHARS)?,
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
                bcc,
                subject,
                body,
            } => {
                f.write_str("compose")?;
                let mut sep = '?';
                let fields = [
                    ("account", account.as_deref().unwrap_or("")),
                    ("to", to.as_str()),
                    ("cc", cc.as_str()),
                    ("bcc", bcc.as_str()),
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

/// Add the comma-separated addresses of one `mailto:` field to `out`;
/// `None` (refuse the link) for a control character, an entry without `@`
/// or an oversized address.
fn mailto_recipients(field: &str, out: &mut Vec<String>) -> Option<()> {
    // Before trimming: a line break at either end is an injection attempt,
    // not whitespace.
    if field.chars().any(char::is_control) {
        return None;
    }
    for entry in field.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry.chars().any(char::is_control)
            || !entry.contains('@')
            || entry.chars().count() > MAX_ID_CHARS
        {
            return None;
        }
        out.push(entry.to_owned());
        if out.len() > MAX_MAILTO_RECIPIENTS {
            return None;
        }
    }
    Some(())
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
    fn legacy_scheme_links_still_parse() {
        // Saved by Romail 0.2.x (widget snapshots, canvases, agents).
        for (old, new) in [
            ("romail://inbox", "rumomail://inbox"),
            (
                "romail://thread/ada%40example.com/18c2f0a1",
                "rumomail://thread/ada%40example.com/18c2f0a1",
            ),
            (
                "ROMAIL://compose?subject=Hi",
                "rumomail://compose?subject=Hi",
            ),
        ] {
            assert!(DeepLink::parse(old).is_some(), "{old}");
            assert_eq!(DeepLink::parse(old), DeepLink::parse(new), "{old}");
        }
        // Links RumoMail makes use the new scheme.
        assert!(DeepLink::compose().to_string().starts_with("rumomail://"));
        assert_eq!(DeepLink::parse("romailx://inbox"), None);
    }

    #[test]
    fn parses_every_form() {
        assert_eq!(
            DeepLink::parse("rumomail://inbox"),
            Some(DeepLink::Inbox { account: None })
        );
        assert_eq!(
            DeepLink::parse("RUMOMAIL://inbox/?account=Ada%40Example.com"),
            Some(DeepLink::Inbox {
                account: Some("ada@example.com".into())
            })
        );
        assert_eq!(
            DeepLink::parse("rumomail://thread/ada%40example.com/18c2f0a1"),
            Some(DeepLink::thread("ada@example.com", "18c2f0a1"))
        );
        assert_eq!(
            DeepLink::parse("rumomail://label/ada@example.com/Label_12"),
            Some(DeepLink::Label {
                account: "ada@example.com".into(),
                label_id: "Label_12".into()
            })
        );
        assert_eq!(
            DeepLink::parse("rumomail://compose"),
            Some(DeepLink::compose())
        );
        assert_eq!(
            DeepLink::parse(
                "rumomail://compose?to=bob%40x.org,%20eve%40y.org&subject=Hello+there&body=Line%201%0ALine%202&account=ada%40example.com&ignored=1"
            ),
            Some(DeepLink::Compose {
                account: Some("ada@example.com".into()),
                to: "bob@x.org, eve@y.org".into(),
                cc: String::new(),
                bcc: String::new(),
                subject: "Hello there".into(),
                body: "Line 1\nLine 2".into(),
            })
        );
    }

    #[test]
    fn rejects_malformed_and_hostile_links() {
        let long_body = format!("rumomail://compose?body={}", "a".repeat(MAX_BODY_CHARS + 1));
        let huge = format!("rumomail://compose?body={}", "a".repeat(MAX_LINK_BYTES));
        let bad = [
            "",
            "rumomail:",
            "rumomail:inbox",
            "rumomail://",
            "https://inbox",
            "mailto:ada@example.com",
            "rumomail://unknown",
            "rumomail://send?to=a@b.c",
            "rumomail://thread",
            "rumomail://thread/ada@example.com",
            "rumomail://thread/ada@example.com/t1/extra",
            "rumomail://thread/not-an-email/t1",
            "rumomail://thread/ada@example.com/bad%0Aid",
            "rumomail://thread/ada@example.com/%ZZ",
            "rumomail://thread/ada@example.com/%FF",
            "rumomail://thread/ada@example.com/trunc%2",
            "rumomail://inbox?account=nope",
            "rumomail://inbox/extra",
            "rumomail://compose/extra",
            "rumomail://compose?subject=two%0D%0ABcc:%20x@y.z",
            "rumomail://compose?to=a@b.c%0Abcc",
            long_body.as_str(),
            huge.as_str(),
        ];
        for url in bad {
            assert_eq!(DeepLink::parse(url), None, "{url:?}");
        }
    }

    fn compose(to: &str, cc: &str, bcc: &str, subject: &str, body: &str) -> DeepLink {
        DeepLink::Compose {
            account: None,
            to: to.into(),
            cc: cc.into(),
            bcc: bcc.into(),
            subject: subject.into(),
            body: body.into(),
        }
    }

    #[test]
    fn mailto_fills_the_composer_fields() {
        assert_eq!(
            DeepLink::parse_mailto("mailto:ada@example.com"),
            Some(compose("ada@example.com", "", "", "", ""))
        );
        assert_eq!(
            DeepLink::parse_mailto(
                "MAILTO:ada@example.com,bob%40x.org?CC=carol@y.org&bcc=dan@z.org&to=eve@w.org\
                 &subject=Hello%20there&body=Line%201%0D%0ALine%202%09tab&in-reply-to=%3Cx%3E\
                 &from=mallory@evil.test&x-mailer=1"
            ),
            Some(compose(
                "ada@example.com, bob@x.org, eve@w.org",
                "carol@y.org",
                "dan@z.org",
                "Hello there",
                "Line 1\nLine 2\ttab",
            ))
        );
        // No address, only fields; `+` stays a plus; a fragment is ignored.
        assert_eq!(
            DeepLink::parse_mailto("mailto:?subject=1+1%3D2&body=a+b#frag"),
            Some(compose("", "", "", "1+1=2", "a+b"))
        );
        assert_eq!(
            DeepLink::parse_any("mailto:ada@example.com?subject=Hi"),
            Some(compose("ada@example.com", "", "", "Hi", ""))
        );
        assert_eq!(
            DeepLink::parse_any("rumomail://inbox"),
            Some(DeepLink::Inbox { account: None })
        );
        // A mailto is never a `rumomail://` link and vice versa.
        assert_eq!(DeepLink::parse("mailto:ada@example.com"), None);
        assert_eq!(DeepLink::parse_mailto("rumomail://compose"), None);
    }

    #[test]
    fn hostile_mailto_links_are_refused() {
        let many: Vec<String> = (0..=MAX_MAILTO_RECIPIENTS)
            .map(|i| format!("u{i}@example.com"))
            .collect();
        let many_to = format!("mailto:{}", many.join(","));
        let many_split = format!(
            "mailto:{}?cc={}&bcc={}",
            many[..20].join(","),
            many[20..40].join(","),
            many[40..].join(",")
        );
        let long_body = format!("mailto:a@b.co?body={}", "a".repeat(MAX_BODY_CHARS + 1));
        let long_subject = format!(
            "mailto:a@b.co?subject={}",
            "s".repeat(MAX_SUBJECT_CHARS + 1)
        );
        let huge = format!("mailto:a@b.co?body={}", "a".repeat(MAX_LINK_BYTES));
        let long_address = format!("mailto:{}@b.co", "x".repeat(300));
        let bad = [
            "mailto:a@b.co?subject=Hi%0D%0ABcc:%20eve@evil.test",
            "mailto:a@b.co?subject=Hi%0ABcc:eve@evil.test",
            "mailto:a@b.co%0D%0ABcc:eve@evil.test",
            "mailto:a@b.co?to=b@c.co%0D%0AX-Header:1",
            "mailto:a@b.co?cc=c@d.co%00",
            "mailto:a@b.co?bcc=%0Ae@f.co",
            "mailto:a@b.co?body=nul%00byte",
            "mailto:a@b.co?body=bell%07",
            "mailto:not-an-address",
            "mailto:a@b.co?to=nobody",
            "mailto:a@b.co?subject=%ZZ",
            "mailto:a@b.co?body=%FF",
            "mailto:%E0%A4",
            "https://a@b.co",
            "mailto",
            "",
            many_to.as_str(),
            many_split.as_str(),
            long_body.as_str(),
            long_subject.as_str(),
            huge.as_str(),
            long_address.as_str(),
        ];
        for url in bad {
            assert_eq!(DeepLink::parse_mailto(url), None, "{url:?}");
        }
        // Exactly at the caps is fine.
        let at_cap = format!(
            "mailto:{}?body={}",
            many[..MAX_MAILTO_RECIPIENTS].join(","),
            "b".repeat(MAX_BODY_CHARS)
        );
        let Some(DeepLink::Compose { to, body, .. }) = DeepLink::parse_mailto(&at_cap) else {
            panic!("a link at the caps parses");
        };
        assert_eq!(to.split(", ").count(), MAX_MAILTO_RECIPIENTS);
        assert_eq!(body.len(), MAX_BODY_CHARS);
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
                bcc: "hidden@z.org".into(),
                subject: "Ünïcode & symbols = 100%?".into(),
                body: "Hello,\n\nline two + three\n".into(),
            },
        ];
        for link in links {
            let url = link.to_string();
            assert!(url.starts_with("rumomail://"), "{url}");
            assert!(url.is_ascii(), "{url}");
            assert_eq!(DeepLink::parse(&url), Some(link.clone()), "{url}");
        }
        assert_eq!(
            DeepLink::thread("ada@example.com", "18c2").to_string(),
            "rumomail://thread/ada%40example.com/18c2"
        );
        assert_eq!(DeepLink::compose().to_string(), "rumomail://compose");
    }
}
