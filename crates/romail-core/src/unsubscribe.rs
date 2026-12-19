//! Unsubscribing from mailing lists: the `List-Unsubscribe` (RFC 2369) and
//! `List-Unsubscribe-Post` (RFC 8058) headers.
//!
//! The headers come from untrusted mail. Rules, enforced here and by the
//! service:
//!
//! * **Always user-initiated.** Nothing is requested when a message is
//!   synced, opened or previewed; only `MailService::unsubscribe`, called
//!   from the reader's Unsubscribe button after the user confirmed, acts.
//! * Only `https:` (one-click and "open page"), `http:` ("open page" only)
//!   and `mailto:` targets survive [`UnsubscribeInfo::parse`]; everything is
//!   length-capped and free of control characters.
//! * **One-click** (RFC 8058) is used only when the message carries
//!   `List-Unsubscribe-Post: List-Unsubscribe=One-Click` *and* an `https`
//!   URI. The service sends `POST <uri>` with body [`ONE_CLICK_BODY`] and
//!   content type [`ONE_CLICK_CONTENT_TYPE`], **without cookies, credentials
//!   or any Romail/Gmail header, and without following redirects**. RFC 8058
//!   also asks for a valid DKIM signature covering both headers; Gmail's API
//!   does not expose the verification result, so the confirmation dialog
//!   shows the target host instead.
//! * **mailto** fallback: an ordinary message to the list's address goes
//!   through the outbox (visible in Sent, undoable in the send window).
//! * Otherwise the link is handed back for the app to open in the browser.

use crate::model::Address;
use serde::{Deserialize, Serialize};

/// Body of an RFC 8058 one-click request.
pub const ONE_CLICK_BODY: &str = "List-Unsubscribe=One-Click";
/// Content type of an RFC 8058 one-click request.
pub const ONE_CLICK_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";

/// Longest header value / URI considered.
const MAX_HEADER_BYTES: usize = 8 * 1024;
const MAX_URI_BYTES: usize = 2048;

/// A `mailto:` unsubscribe target.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MailtoTarget {
    /// The list's unsubscribe address (validated).
    pub to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// What a message offers for unsubscribing. Stored with the message
/// (`Message::unsubscribe`), parsed once at sync time.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct UnsubscribeInfo {
    /// The first usable `http(s)` URI of `List-Unsubscribe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// The first usable `mailto:` URI of `List-Unsubscribe`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mailto: Option<MailtoTarget>,
    /// `List-Unsubscribe-Post: List-Unsubscribe=One-Click` was present and
    /// `url` is `https`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub one_click: bool,
}

/// How an unsubscribe will be carried out, best first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case")]
pub enum UnsubscribeMethod {
    /// RFC 8058 `POST`; no browser, no further interaction.
    OneClick { url: String },
    /// Send a message to the list.
    Mail { target: MailtoTarget },
    /// Open the sender's unsubscribe page in the browser.
    OpenPage { url: String },
}

impl UnsubscribeMethod {
    /// Who the request goes to, for the confirmation dialog ("This will
    /// contact lists.example.com").
    pub fn destination(&self) -> &str {
        match self {
            UnsubscribeMethod::OneClick { url } | UnsubscribeMethod::OpenPage { url } => {
                url_host(url).unwrap_or(url)
            }
            UnsubscribeMethod::Mail { target } => &target.to,
        }
    }
}

/// What `MailService::unsubscribe` did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum UnsubscribeOutcome {
    /// The one-click request was accepted (2xx).
    Requested,
    /// An unsubscribe message was queued (it leaves after the undo window).
    MailQueued,
    /// Nothing was sent: the app should open this page for the user.
    OpenPage { url: String },
}

impl UnsubscribeInfo {
    /// Parse the two header values. `None` when there is no usable target.
    pub fn parse(list_unsubscribe: &str, list_unsubscribe_post: Option<&str>) -> Option<Self> {
        if list_unsubscribe.len() > MAX_HEADER_BYTES {
            return None;
        }
        let mut info = UnsubscribeInfo::default();
        // The header is a comma-separated list of <uri>; commas may occur
        // inside a URI, so split on the angle brackets.
        let mut rest = list_unsubscribe;
        while let Some(open) = rest.find('<') {
            let Some(len) = rest[open + 1..].find('>') else {
                break;
            };
            let uri: String = rest[open + 1..open + 1 + len]
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            rest = &rest[open + 1 + len + 1..];
            if uri.is_empty() || uri.len() > MAX_URI_BYTES || uri.chars().any(char::is_control) {
                continue;
            }
            let lower = uri.to_ascii_lowercase();
            if lower.starts_with("mailto:") {
                if info.mailto.is_none() {
                    info.mailto = parse_mailto(&uri);
                }
            } else if (lower.starts_with("https://") || lower.starts_with("http://"))
                && url_host(&uri).is_some()
                && info.url.is_none()
            {
                info.url = Some(uri);
            }
        }
        let post_is_one_click = list_unsubscribe_post.is_some_and(|v| {
            v.len() <= 256
                && v.split(',')
                    .any(|p| p.trim().eq_ignore_ascii_case(ONE_CLICK_BODY))
        });
        info.one_click = post_is_one_click
            && info
                .url
                .as_deref()
                .is_some_and(|u| u.to_ascii_lowercase().starts_with("https://"));
        (info.url.is_some() || info.mailto.is_some()).then_some(info)
    }

    /// The best available method: one-click, then mail, then the page.
    pub fn method(&self) -> Option<UnsubscribeMethod> {
        match (&self.url, &self.mailto) {
            (Some(url), _) if self.one_click => {
                Some(UnsubscribeMethod::OneClick { url: url.clone() })
            }
            (_, Some(target)) => Some(UnsubscribeMethod::Mail {
                target: target.clone(),
            }),
            (Some(url), None) => Some(UnsubscribeMethod::OpenPage { url: url.clone() }),
            (None, None) => None,
        }
    }
}

/// The host of an `http(s)` URL (without userinfo and port); `None` if there
/// is none.
pub fn url_host(url: &str) -> Option<&str> {
    let after = url.split_once("://")?.1;
    let authority = after.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = if let Some(v6) = host.strip_prefix('[') {
        v6.split(']').next()?
    } else {
        host.split(':').next()?
    };
    (!host.is_empty()).then_some(host)
}

fn parse_mailto(uri: &str) -> Option<MailtoTarget> {
    let rest = &uri["mailto:".len()..];
    let (to, query) = rest.split_once('?').unwrap_or((rest, ""));
    // Only the first address; unsubscribe addresses are single mailboxes.
    let to = percent_decode(to.split(',').next()?)?;
    let to = Address::parse(&to)?.email;
    let mut target = MailtoTarget {
        to,
        subject: None,
        body: None,
    };
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        let Some(value) = percent_decode(value) else {
            continue;
        };
        // Header injection guard: one line for the subject.
        match key.to_ascii_lowercase().as_str() {
            "subject" if target.subject.is_none() => {
                target.subject = Some(value.replace(['\r', '\n'], " "));
            }
            "body" if target.body.is_none() => target.body = Some(value.replace('\r', "")),
            _ => {} // cc, bcc, to and other headers are ignored on purpose
        }
    }
    Some(target)
}

/// Percent-decode to UTF-8; `None` for malformed escapes, invalid UTF-8 or
/// control characters other than line breaks.
fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = input.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    let text = String::from_utf8(out).ok()?;
    (!text
        .chars()
        .any(|c| c.is_control() && c != '\n' && c != '\r'))
    .then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_click_needs_the_post_header_and_https() {
        let header = "<mailto:leave@lists.example.com?subject=unsubscribe%20me>, \
                      <https://lists.example.com/u?id=42,43&t=abc>";
        let info = UnsubscribeInfo::parse(header, Some("List-Unsubscribe=One-Click")).unwrap();
        assert!(info.one_click);
        assert_eq!(
            info.url.as_deref(),
            Some("https://lists.example.com/u?id=42,43&t=abc")
        );
        let mailto = info.mailto.clone().unwrap();
        assert_eq!(mailto.to, "leave@lists.example.com");
        assert_eq!(mailto.subject.as_deref(), Some("unsubscribe me"));
        let method = info.method().unwrap();
        assert!(matches!(method, UnsubscribeMethod::OneClick { .. }));
        assert_eq!(method.destination(), "lists.example.com");

        // Same header without the Post header: mail wins over the page.
        let info = UnsubscribeInfo::parse(header, None).unwrap();
        assert!(!info.one_click);
        assert!(matches!(
            info.method(),
            Some(UnsubscribeMethod::Mail { .. })
        ));
        // Plain http can never be one-click.
        let info = UnsubscribeInfo::parse(
            "<http://lists.example.com/u>",
            Some("List-Unsubscribe=One-Click"),
        )
        .unwrap();
        assert!(!info.one_click);
        assert_eq!(
            info.method(),
            Some(UnsubscribeMethod::OpenPage {
                url: "http://lists.example.com/u".into()
            })
        );
        // A different Post value is not one-click.
        let info = UnsubscribeInfo::parse("<https://x.example/u>", Some("Something=Else")).unwrap();
        assert!(!info.one_click);
    }

    #[test]
    fn hostile_and_malformed_headers() {
        for header in [
            "",
            "no angle brackets https://x.example/u",
            "<javascript:alert(1)>",
            "<file:///etc/passwd>",
            "<data:text/html,hi>",
            "<https://>",
            "<mailto:not-an-address>",
            "<mailto:%zz@example.com>",
            "<https://unterminated.example/u",
        ] {
            assert_eq!(UnsubscribeInfo::parse(header, None), None, "{header}");
        }
        // Folded header whitespace inside a URI is removed.
        let info = UnsubscribeInfo::parse("<https://x.example/\r\n u?a=1>", None).unwrap();
        assert_eq!(info.url.as_deref(), Some("https://x.example/u?a=1"));
        // Oversized values are ignored, not truncated.
        let long = format!("<https://x.example/{}>", "a".repeat(3000));
        assert_eq!(UnsubscribeInfo::parse(&long, None), None);
        // A usable target after an unusable one is still found.
        let info = UnsubscribeInfo::parse("<ftp://x/>, <https://ok.example/u>", None).unwrap();
        assert_eq!(info.url.as_deref(), Some("https://ok.example/u"));
    }

    #[test]
    fn mailto_cannot_inject_headers_or_recipients() {
        let info = UnsubscribeInfo::parse(
            "<mailto:a@list.example,victim@example.com?subject=x%0D%0ABcc:%20v@example.com\
             &cc=victim@example.com&bcc=v2@example.com&body=line1%0Aline2>",
            None,
        )
        .unwrap();
        let mailto = info.mailto.unwrap();
        assert_eq!(mailto.to, "a@list.example");
        assert_eq!(mailto.subject.as_deref(), Some("x  Bcc: v@example.com"));
        assert_eq!(mailto.body.as_deref(), Some("line1\nline2"));
    }

    #[test]
    fn hosts() {
        assert_eq!(url_host("https://a.example/x"), Some("a.example"));
        assert_eq!(
            url_host("https://user:pw@a.example:8443/x"),
            Some("a.example")
        );
        assert_eq!(url_host("https://[::1]:8080/"), Some("::1"));
        assert_eq!(url_host("https:///x"), None);
        assert_eq!(url_host("mailto:a@b.c"), None);
    }

    #[test]
    fn json_is_compact_and_round_trips() {
        let info = UnsubscribeInfo::parse("<https://x.example/u>", None).unwrap();
        let json = serde_json::to_string(&info).unwrap();
        assert_eq!(json, r#"{"url":"https://x.example/u"}"#);
        assert_eq!(
            serde_json::from_str::<UnsubscribeInfo>(&json).unwrap(),
            info
        );
        assert_eq!(
            serde_json::to_string(&UnsubscribeOutcome::MailQueued).unwrap(),
            r#"{"outcome":"mail_queued"}"#
        );
    }
}
