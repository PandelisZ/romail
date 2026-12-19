//! Parsing messages as Gmail's REST API returns them.
//!
//! Three shapes arrive, depending on the `format` query parameter:
//! `metadata` (headers only), `full` (a JSON part tree with decoded bodies in
//! base64url) and `raw` (the whole RFC 5322 message in base64url). All of
//! them end up as a [`RemoteMessage`].
//!
//! Everything here is untrusted input: nothing is executed or fetched, sizes
//! are bounded by what the HTTP layer accepts, and malformed pieces degrade
//! to empty values instead of failing the whole message.

use crate::util::b64url_decode;
use mail_parser::{MessageParser, PartKind};
use romail_core::backend::{MessageFormat, RemoteMessage};
use romail_core::unsubscribe::UnsubscribeInfo;
use romail_core::{
    AccountId, Address, Attachment, AttachmentId, Error, HistoryId, LabelId, Message, MessageBody,
    MessageId, Result, ThreadId, Timestamp,
};
use serde_json::Value;

/// Headers Romail needs from a message; requested with `metadataHeaders`.
pub const METADATA_HEADERS: [&str; 12] = [
    "From",
    "To",
    "Cc",
    "Bcc",
    "Reply-To",
    "Subject",
    "Date",
    "Message-ID",
    "In-Reply-To",
    "References",
    "List-Unsubscribe",
    "List-Unsubscribe-Post",
];

/// The header-derived fields of a message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeaderFields {
    pub from: Address,
    pub to: Vec<Address>,
    pub cc: Vec<Address>,
    pub bcc: Vec<Address>,
    pub reply_to: Vec<Address>,
    pub subject: String,
    pub message_id: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// From the `Date` header, if it parses.
    pub date: Option<Timestamp>,
    /// `List-Unsubscribe` / `List-Unsubscribe-Post`, validated
    /// (`UnsubscribeInfo::parse`); `None` for ordinary mail. Parsing only:
    /// nothing is ever requested from these targets at sync time.
    pub unsubscribe: Option<UnsubscribeInfo>,
}

fn bracket(id: &str) -> String {
    let trimmed = id.trim().trim_start_matches('<').trim_end_matches('>');
    format!("<{trimmed}>")
}

fn addresses(list: Option<mail_parser::AddressList<'_>>) -> Vec<Address> {
    let Some(list) = list else {
        return Vec::new();
    };
    list.mailboxes()
        .filter_map(|mailbox| {
            let email = mailbox.address()?.trim();
            if email.is_empty() {
                return None;
            }
            Some(Address::new(
                clean_header_text(mailbox.name().unwrap_or("")),
                email,
            ))
        })
        .collect()
}

/// Header text for display: control characters (including stray line breaks
/// from folding) become spaces, runs of whitespace collapse, and
/// bidirectional embedding/override/isolate characters are removed (they
/// let a subject or sender name display reordered, e.g. to disguise text).
fn clean_header_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = true;
    for c in text.chars() {
        if matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}') {
            continue;
        }
        let c = if c.is_control() { ' ' } else { c };
        if c == ' ' {
            if !last_space {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(c);
            last_space = false;
        }
    }
    out.trim_end().to_owned()
}

fn fields_from_parsed(parsed: &mail_parser::Message<'_>) -> HeaderFields {
    let from = addresses(parsed.from())
        .into_iter()
        .next()
        .or_else(|| addresses(parsed.sender()).into_iter().next())
        .unwrap_or_default();
    HeaderFields {
        from,
        to: addresses(parsed.to()),
        cc: addresses(parsed.cc()),
        bcc: addresses(parsed.bcc()),
        reply_to: addresses(parsed.reply_to()),
        subject: clean_header_text(parsed.subject().unwrap_or("")),
        message_id: parsed
            .message_id()
            .filter(|s| !s.trim().is_empty())
            .map(bracket),
        in_reply_to: parsed
            .in_reply_to()
            .and_then(|list| list.iter().next().map(bracket)),
        references: parsed
            .references()
            .map(|list| list.iter().map(bracket).collect())
            .unwrap_or_default(),
        date: parsed
            .date()
            .filter(|d| d.is_valid())
            .map(|d| Timestamp::from_secs(d.to_timestamp())),
        unsubscribe: raw_header(parsed, "List-Unsubscribe").and_then(|list| {
            UnsubscribeInfo::parse(
                &list,
                raw_header(parsed, "List-Unsubscribe-Post").as_deref(),
            )
        }),
    }
}

/// A header's value as written (unfolded, not decoded): the unsubscribe
/// headers are URI lists, which the structured parsers would mangle.
fn raw_header(parsed: &mail_parser::Message<'_>, name: &str) -> Option<String> {
    let header = parsed.headers().get(name)?;
    let text = String::from_utf8_lossy(header.raw_value()).replace(['\r', '\n'], " ");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Parse Gmail's `headers: [{name, value}]` list. The values are raw header
/// text (possibly RFC 2047 encoded), so they are re-assembled into a header
/// block and run through the real RFC 5322 parser.
pub fn parse_header_list(headers: &Value) -> HeaderFields {
    let mut block = String::new();
    if let Some(list) = headers.as_array() {
        for header in list {
            let (Some(name), Some(value)) = (header["name"].as_str(), header["value"].as_str())
            else {
                continue;
            };
            if !METADATA_HEADERS
                .iter()
                .any(|h| h.eq_ignore_ascii_case(name))
            {
                continue;
            }
            // One logical line per header: no header injection through
            // embedded line breaks.
            let value: String = value
                .chars()
                .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
                .collect();
            block.push_str(name);
            block.push_str(": ");
            block.push_str(&value);
            block.push_str("\r\n");
        }
    }
    block.push_str("\r\n");
    match MessageParser::new().parse(block.as_bytes()) {
        Some(parsed) => fields_from_parsed(&parsed),
        None => HeaderFields::default(),
    }
}

fn header_value<'a>(part: &'a Value, name: &str) -> Option<&'a str> {
    part["headers"].as_array()?.iter().find_map(|h| {
        h["name"]
            .as_str()
            .filter(|n| n.eq_ignore_ascii_case(name))
            .and_then(|_| h["value"].as_str())
    })
}

fn charset_of(content_type: Option<&str>) -> Option<String> {
    let ct = content_type?.to_ascii_lowercase();
    let idx = ct.find("charset=")?;
    let rest = &ct[idx + "charset=".len()..];
    let value: String = rest
        .trim_start_matches(['"', '\''])
        .chars()
        .take_while(|c| !matches!(c, '"' | '\'' | ';' | ' ' | '\t'))
        .collect();
    (!value.is_empty()).then_some(value)
}

/// Decode body bytes in `charset` to UTF-8. UTF-8 and ASCII are handled
/// directly; anything else goes through `mail-parser`'s charset tables by
/// wrapping the bytes in a one-part message.
fn decode_text(bytes: &[u8], charset: Option<&str>) -> String {
    let utf8 = matches!(
        charset,
        None | Some("utf-8" | "utf8" | "us-ascii" | "ascii")
    );
    if utf8 || std::str::from_utf8(bytes).is_ok() {
        return String::from_utf8_lossy(bytes).into_owned();
    }
    let charset = charset.unwrap_or("utf-8");
    let safe_charset: String = charset
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
        .collect();
    let mut mini = format!(
        "Content-Type: text/plain; charset=\"{safe_charset}\"\r\nContent-Transfer-Encoding: base64\r\n\r\n"
    )
    .into_bytes();
    mini.extend_from_slice(crate::util::b64_encode(bytes).as_bytes());
    MessageParser::new()
        .parse(&mini)
        .and_then(|m| m.root_part().text().map(|t| t.into_owned()))
        .unwrap_or_else(|| String::from_utf8_lossy(bytes).into_owned())
}

fn normalize_newlines(text: String) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text
    }
}

#[derive(Default)]
struct Collected {
    plain: Option<String>,
    html: Option<String>,
    attachments: Vec<Attachment>,
}

impl Collected {
    fn add_plain(&mut self, text: String) {
        let text = normalize_newlines(text);
        match &mut self.plain {
            Some(existing) => {
                if !existing.ends_with('\n') {
                    existing.push('\n');
                }
                existing.push_str(&text);
            }
            None => self.plain = Some(text),
        }
    }

    fn add_html(&mut self, html: String) {
        match &mut self.html {
            Some(existing) => {
                existing.push_str("\n<hr>\n");
                existing.push_str(&html);
            }
            None => self.html = Some(html),
        }
    }

    fn body(self) -> (MessageBody, Vec<Attachment>) {
        (
            MessageBody {
                plain: self.plain,
                html: self.html,
            },
            self.attachments,
        )
    }
}

const MAX_PART_DEPTH: usize = 64;

fn walk_payload(part: &Value, depth: usize, out: &mut Collected) {
    if depth > MAX_PART_DEPTH {
        return;
    }
    let mime = part["mimeType"].as_str().unwrap_or("").to_ascii_lowercase();
    if let Some(children) = part["parts"].as_array().filter(|c| !c.is_empty()) {
        // multipart/* and message/rfc822 containers.
        if mime.starts_with("multipart/") || part["filename"].as_str().unwrap_or("").is_empty() {
            for child in children {
                walk_payload(child, depth + 1, out);
            }
            return;
        }
    }
    let filename = part["filename"].as_str().unwrap_or("").trim();
    let body = &part["body"];
    let attachment_id = body["attachmentId"].as_str().unwrap_or("");
    let disposition = header_value(part, "Content-Disposition")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let is_text_body = filename.is_empty()
        && attachment_id.is_empty()
        && !disposition.starts_with("attachment")
        && (mime == "text/plain" || mime == "text/html");
    if is_text_body {
        let Some(data) = body["data"].as_str().filter(|d| !d.is_empty()) else {
            return;
        };
        let Ok(bytes) = b64url_decode(data) else {
            return;
        };
        let charset = charset_of(header_value(part, "Content-Type"));
        let text = decode_text(&bytes, charset.as_deref());
        if mime == "text/html" {
            out.add_html(text);
        } else {
            out.add_plain(text);
        }
        return;
    }
    if mime.starts_with("multipart/") {
        return; // empty container
    }
    if filename.is_empty() && attachment_id.is_empty() && body["size"].as_u64().unwrap_or(0) == 0 {
        return; // nothing there
    }
    let content_id = header_value(part, "Content-ID")
        .or_else(|| header_value(part, "X-Attachment-Id"))
        .map(|v| {
            v.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        })
        .filter(|v| !v.is_empty());
    let inline = disposition.starts_with("inline")
        || (!disposition.starts_with("attachment")
            && content_id.is_some()
            && mime.starts_with("image/"));
    out.attachments.push(Attachment {
        id: AttachmentId::new(attachment_id),
        part_id: part["partId"].as_str().unwrap_or("").to_owned(),
        filename: if filename.is_empty() {
            "noname".to_owned()
        } else {
            clean_header_text(filename)
        },
        mime_type: if mime.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            mime
        },
        size: body["size"].as_u64().unwrap_or(0),
        content_id,
        inline,
    });
}

/// Decode the HTML character references Gmail leaves in `snippet`.
pub fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let end = tail[1..].find(';').map(|i| i + 1).filter(|&i| i <= 10);
        let decoded = end.and_then(|end| {
            let name = &tail[1..end];
            let c = match name {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                _ => {
                    let code =
                        if let Some(hex) = name.strip_prefix("#x").or(name.strip_prefix("#X")) {
                            u32::from_str_radix(hex, 16).ok()?
                        } else {
                            name.strip_prefix('#')?.parse::<u32>().ok()?
                        };
                    char::from_u32(code).filter(|c| !c.is_control())?
                }
            };
            Some((c, end))
        });
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &tail[end + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn u64_field(value: &Value) -> Option<u64> {
    match value {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

fn label_ids(json: &Value) -> Vec<LabelId> {
    json["labelIds"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(LabelId::new)
                .collect()
        })
        .unwrap_or_default()
}

/// Convert one Gmail `Message` resource.
///
/// `format` says what was requested: with [`MessageFormat::Full`] the result
/// carries a body and an authoritative attachment list. A resource with a
/// `raw` field is parsed as RFC 5322 regardless of `format`.
pub fn parse_gmail_message(
    account_id: AccountId,
    json: &Value,
    format: MessageFormat,
) -> Result<RemoteMessage> {
    let id = json["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Error::Invalid("message without an id".into()))?;
    let thread_id = json["threadId"].as_str().unwrap_or(id);
    let internal_date = u64_field(&json["internalDate"]).map(|ms| Timestamp(ms as i64));

    let (fields, body, attachments, attachments_known) =
        if let Some(raw) = json["raw"].as_str().filter(|r| !r.is_empty()) {
            let bytes = b64url_decode(raw)?;
            let parsed = parse_rfc822(&bytes)?;
            let attachments = parsed
                .attachments
                .iter()
                .map(|a| a.meta.clone())
                .collect::<Vec<_>>();
            (parsed.fields, Some(parsed.body), attachments, true)
        } else {
            let payload = &json["payload"];
            let fields = parse_header_list(&payload["headers"]);
            if format == MessageFormat::Full {
                let mut collected = Collected::default();
                walk_payload(payload, 0, &mut collected);
                let (body, attachments) = collected.body();
                (fields, Some(body), attachments, true)
            } else {
                (fields, None, Vec::new(), false)
            }
        };

    let message = Message {
        unsubscribe: fields.unsubscribe,
        account_id,
        id: MessageId::new(id),
        thread_id: ThreadId::new(thread_id),
        from: fields.from,
        to: fields.to,
        cc: fields.cc,
        bcc: fields.bcc,
        reply_to: fields.reply_to,
        subject: fields.subject,
        snippet: decode_entities(json["snippet"].as_str().unwrap_or("")),
        date: internal_date.or(fields.date).unwrap_or(Timestamp::ZERO),
        label_ids: label_ids(json),
        size_estimate: json["sizeEstimate"].as_u64().unwrap_or(0),
        rfc822_message_id: fields.message_id,
        in_reply_to: fields.in_reply_to,
        references: fields.references,
        attachments,
        history_id: u64_field(&json["historyId"]).map(HistoryId),
    };
    Ok(RemoteMessage {
        message,
        body,
        attachments_known,
    })
}

/// The bytes of the part `part_id` inside a `format=full` payload, when
/// Gmail inlined them (small attachments have `body.data` and no
/// `attachmentId`).
pub fn part_data(payload: &Value, part_id: &str) -> Option<Vec<u8>> {
    fn find<'a>(part: &'a Value, part_id: &str, depth: usize) -> Option<&'a Value> {
        if depth > MAX_PART_DEPTH {
            return None;
        }
        if part["partId"].as_str() == Some(part_id) {
            return Some(part);
        }
        part["parts"]
            .as_array()?
            .iter()
            .find_map(|child| find(child, part_id, depth + 1))
    }
    let part = find(payload, part_id, 0)?;
    let data = part["body"]["data"].as_str()?;
    b64url_decode(data).ok()
}

// ---------------------------------------------------------------------------
// RFC 5322 (format=raw, and what the mock server receives from send/drafts)
// ---------------------------------------------------------------------------

/// An attachment found in a raw message, with its decoded bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawAttachment {
    pub meta: Attachment,
    pub data: Vec<u8>,
}

/// A fully parsed RFC 5322 message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRaw {
    pub fields: HeaderFields,
    pub body: MessageBody,
    pub attachments: Vec<RawAttachment>,
}

fn walk_raw(
    part: mail_parser::MessagePart<'_>,
    path: &str,
    depth: usize,
    out: &mut Collected,
    data: &mut Vec<Vec<u8>>,
) {
    if depth > MAX_PART_DEPTH {
        return;
    }
    let disposition_attachment = part
        .content_disposition()
        .is_some_and(|d| d.is_attachment());
    let named = part.attachment_name().is_some_and(|n| !n.trim().is_empty());
    match part.kind() {
        PartKind::Multipart => {
            for (index, child) in part.children().enumerate() {
                let child_path = if path.is_empty() {
                    index.to_string()
                } else {
                    format!("{path}.{index}")
                };
                walk_raw(child, &child_path, depth + 1, out, data);
            }
            return;
        }
        PartKind::Text if !disposition_attachment && !named => {
            if let Some(text) = part.text() {
                out.add_plain(text.into_owned());
            }
            return;
        }
        PartKind::Html if !disposition_attachment && !named => {
            if let Some(text) = part.text() {
                out.add_html(text.into_owned());
            }
            return;
        }
        _ => {}
    }
    let bytes = part.decoded().into_owned();
    let mime_type = part
        .content_type()
        .map(|ct| match ct.subtype() {
            Some(sub) => format!("{}/{}", ct.ctype(), sub).to_ascii_lowercase(),
            None => ct.ctype().to_ascii_lowercase(),
        })
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    let content_id = part
        .content_id()
        .map(|c| {
            c.trim()
                .trim_start_matches('<')
                .trim_end_matches('>')
                .to_owned()
        })
        .filter(|c| !c.is_empty());
    out.attachments.push(Attachment {
        id: AttachmentId::new(""),
        part_id: if path.is_empty() {
            "0".to_owned()
        } else {
            path.to_owned()
        },
        filename: part
            .attachment_name()
            .map(clean_header_text)
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| "noname".to_owned()),
        mime_type,
        size: bytes.len() as u64,
        content_id,
        inline: !disposition_attachment && part.is_inline(),
    });
    data.push(bytes);
}

/// Parse a complete RFC 5322 message.
pub fn parse_rfc822(raw: &[u8]) -> Result<ParsedRaw> {
    let parsed = MessageParser::new()
        .parse(raw)
        .ok_or_else(|| Error::Invalid("not a parseable RFC 5322 message".into()))?;
    let fields = fields_from_parsed(&parsed);
    let mut collected = Collected::default();
    let mut data = Vec::new();
    walk_raw(parsed.root_part(), "", 0, &mut collected, &mut data);
    let (body, metas) = collected.body();
    Ok(ParsedRaw {
        fields,
        body,
        attachments: metas
            .into_iter()
            .zip(data)
            .map(|(meta, data)| RawAttachment { meta, data })
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::b64url_encode;
    use serde_json::json;

    fn full_message() -> Value {
        json!({
            "id": "m1", "threadId": "t1",
            "labelIds": ["INBOX", "UNREAD"],
            "snippet": "Tom &amp; Jerry said &quot;hi&quot; &#39;x&#39;",
            "historyId": "4242",
            "internalDate": "1700000000000",
            "sizeEstimate": 5120,
            "payload": {
                "partId": "", "mimeType": "multipart/mixed", "filename": "",
                "headers": [
                    {"name": "From", "value": "=?UTF-8?B?QWRhIEzDtnZlbGFjZQ==?= <ada@example.com>"},
                    {"name": "To", "value": "\"Babbage, Charles\" <cb@example.com>, me@example.com"},
                    {"name": "Cc", "value": "Team: a@example.com, b@example.com;"},
                    {"name": "Reply-To", "value": "replies@example.com"},
                    {"name": "Subject", "value": "=?utf-8?q?Caf=C3=A9_plans?=\r\n for Q3"},
                    {"name": "Message-ID", "value": "<abc@mail.example.com>"},
                    {"name": "In-Reply-To", "value": "<prev@mail.example.com>"},
                    {"name": "References", "value": "<first@mail.example.com> <prev@mail.example.com>"},
                    {"name": "X-Evil", "value": "ignored"}
                ],
                "body": {"size": 0},
                "parts": [
                    {"partId": "0", "mimeType": "multipart/alternative", "filename": "", "headers": [], "body": {"size": 0},
                     "parts": [
                        {"partId": "0.0", "mimeType": "text/plain", "filename": "",
                         "headers": [{"name": "Content-Type", "value": "text/plain; charset=\"UTF-8\""}],
                         "body": {"size": 13, "data": b64url_encode("Hello\r\nwörld".as_bytes())}},
                        {"partId": "0.1", "mimeType": "text/html", "filename": "",
                         "headers": [{"name": "Content-Type", "value": "text/html; charset=ISO-8859-1"}],
                         "body": {"size": 20, "data": b64url_encode(b"<p>caf\xe9</p>")}}
                     ]},
                    {"partId": "1", "mimeType": "image/png", "filename": "logo.png",
                     "headers": [{"name": "Content-ID", "value": "<logo123>"},
                                 {"name": "Content-Disposition", "value": "inline; filename=\"logo.png\""}],
                     "body": {"size": 900, "attachmentId": "ATT-1"}},
                    {"partId": "2", "mimeType": "application/pdf", "filename": "Q3 plan.pdf",
                     "headers": [{"name": "Content-Disposition", "value": "attachment; filename=\"Q3 plan.pdf\""}],
                     "body": {"size": 34000, "attachmentId": "ATT-2"}},
                    {"partId": "3", "mimeType": "text/plain", "filename": "notes.txt",
                     "headers": [{"name": "Content-Disposition", "value": "attachment"}],
                     "body": {"size": 5, "data": b64url_encode(b"notes")}}
                ]
            }
        })
    }

    #[test]
    fn full_payload_gives_headers_bodies_and_attachments() {
        let parsed =
            parse_gmail_message(AccountId(7), &full_message(), MessageFormat::Full).unwrap();
        let m = &parsed.message;
        assert_eq!(m.account_id, AccountId(7));
        assert_eq!(m.id.as_str(), "m1");
        assert_eq!(m.thread_id.as_str(), "t1");
        assert_eq!(m.from, Address::new("Ada Lövelace", "ada@example.com"));
        assert_eq!(
            m.to,
            vec![
                Address::new("Babbage, Charles", "cb@example.com"),
                Address::bare("me@example.com")
            ]
        );
        // Group syntax is flattened into its members.
        assert_eq!(
            m.cc,
            vec![
                Address::bare("a@example.com"),
                Address::bare("b@example.com")
            ]
        );
        assert_eq!(m.reply_to, vec![Address::bare("replies@example.com")]);
        assert_eq!(m.subject, "Café plans for Q3");
        assert_eq!(m.snippet, "Tom & Jerry said \"hi\" 'x'");
        assert_eq!(m.date, Timestamp(1_700_000_000_000));
        assert_eq!(m.history_id, Some(HistoryId(4242)));
        assert_eq!(m.size_estimate, 5120);
        assert_eq!(
            m.rfc822_message_id.as_deref(),
            Some("<abc@mail.example.com>")
        );
        assert_eq!(m.in_reply_to.as_deref(), Some("<prev@mail.example.com>"));
        assert_eq!(
            m.references,
            vec!["<first@mail.example.com>", "<prev@mail.example.com>"]
        );
        assert!(m.is_unread());

        let body = parsed.body.expect("full format has a body");
        assert_eq!(body.plain.as_deref(), Some("Hello\nwörld"));
        // Latin-1 bytes are transcoded, not mangled.
        assert_eq!(body.html.as_deref(), Some("<p>café</p>"));

        assert!(parsed.attachments_known);
        assert_eq!(m.attachments.len(), 3);
        let logo = &m.attachments[0];
        assert_eq!(
            (logo.filename.as_str(), logo.inline, logo.size),
            ("logo.png", true, 900)
        );
        assert_eq!(logo.content_id.as_deref(), Some("logo123"));
        assert_eq!(logo.id.as_str(), "ATT-1");
        let pdf = &m.attachments[1];
        assert_eq!(
            (pdf.part_id.as_str(), pdf.mime_type.as_str(), pdf.inline),
            ("2", "application/pdf", false)
        );
        // A named text part is an attachment, not body text; its data is inlined.
        let notes = &m.attachments[2];
        assert_eq!(
            (notes.filename.as_str(), notes.id.as_str()),
            ("notes.txt", "")
        );
        assert_eq!(
            part_data(&full_message()["payload"], "3").unwrap(),
            b"notes"
        );
        assert_eq!(part_data(&full_message()["payload"], "9"), None);
    }

    #[test]
    fn metadata_format_has_no_body_and_unknown_attachments() {
        let mut json = full_message();
        json["payload"].as_object_mut().unwrap().remove("parts");
        let parsed = parse_gmail_message(AccountId(1), &json, MessageFormat::Metadata).unwrap();
        assert_eq!(parsed.body, None);
        assert!(!parsed.attachments_known);
        assert!(parsed.message.attachments.is_empty());
        assert_eq!(parsed.message.subject, "Café plans for Q3");
    }

    #[test]
    fn hostile_or_sparse_input_degrades_gracefully() {
        assert!(matches!(
            parse_gmail_message(AccountId(1), &json!({"threadId": "t"}), MessageFormat::Full),
            Err(Error::Invalid(_))
        ));
        // No headers, bad base64, absurd nesting: still a message.
        let mut nested = json!({"partId": "x", "mimeType": "text/plain", "filename": "", "body": {"size": 1, "data": "!!!"}});
        for _ in 0..500 {
            nested = json!({"mimeType": "multipart/mixed", "filename": "", "body": {}, "parts": [nested]});
        }
        let json = json!({"id": "m", "payload": nested});
        let parsed = parse_gmail_message(AccountId(1), &json, MessageFormat::Full).unwrap();
        assert_eq!(parsed.message.thread_id.as_str(), "m");
        assert_eq!(parsed.message.from, Address::default());
        assert_eq!(parsed.body, Some(MessageBody::default()));
        assert_eq!(parsed.message.date, Timestamp::ZERO);
    }

    #[test]
    fn bidi_controls_are_removed_from_header_text() {
        let fields = parse_header_list(&json!([
            { "name": "Subject", "value": "Hi \u{202E}evil\u{202C} \u{2066}x\u{2069} \u{202A}y\u{202B}z\u{202D}" },
            { "name": "From", "value": "\"Pay\u{202E}lap\" <a@b.example>" },
        ]));
        assert_eq!(fields.subject, "Hi evil x yz");
        assert_eq!(fields.from.name.as_deref(), Some("Paylap"));
        // Ordinary right-to-left text is untouched.
        let fields = parse_header_list(&json!([{ "name": "Subject", "value": "שלום עולם" }]));
        assert_eq!(fields.subject, "שלום עולם");
    }

    #[test]
    fn header_values_cannot_inject_other_headers() {
        let fields = parse_header_list(&json!([
            {"name": "Subject", "value": "hi\r\nFrom: evil@example.com"},
            {"name": "From", "value": "good@example.com"}
        ]));
        assert_eq!(fields.from, Address::bare("good@example.com"));
        assert_eq!(fields.subject, "hi From: evil@example.com");
    }

    #[test]
    fn entities_decode_without_touching_plain_ampersands() {
        assert_eq!(decode_entities("a &lt;b&gt; &amp;&amp; c"), "a <b> && c");
        assert_eq!(
            decode_entities("R&D &#x263A; &#9731; &bogus; &"),
            "R&D ☺ ☃ &bogus; &"
        );
        assert_eq!(decode_entities("&#0; &#27;"), "&#0; &#27;");
        assert_eq!(decode_entities("no entities"), "no entities");
    }

    #[test]
    fn raw_messages_are_parsed_including_attachment_bytes() {
        let raw = concat!(
            "From: Ada <ada@example.com>\r\n",
            "To: bob@example.com\r\n",
            "Subject: Raw =?utf-8?b?4pi6?=\r\n",
            "Message-ID: <raw-1@example.com>\r\n",
            "Date: Tue, 14 Nov 2023 22:13:20 +0000\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n",
            "--b1\r\nContent-Type: multipart/alternative; boundary=\"b2\"\r\n\r\n",
            "--b2\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nHi =E2=9C=93\r\nline two\r\n",
            "--b2\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<b>Hi</b>\r\n",
            "--b2--\r\n",
            "--b1\r\nContent-Type: text/csv; name=\"data.csv\"\r\nContent-Disposition: attachment; filename=\"data.csv\"\r\nContent-Transfer-Encoding: base64\r\n\r\nYSxiCjEsMgo=\r\n",
            "--b1--\r\n"
        );
        let parsed = parse_rfc822(raw.as_bytes()).unwrap();
        assert_eq!(parsed.fields.from, Address::new("Ada", "ada@example.com"));
        assert_eq!(parsed.fields.subject, "Raw ☺");
        assert_eq!(
            parsed.fields.message_id.as_deref(),
            Some("<raw-1@example.com>")
        );
        assert_eq!(
            parsed.fields.date,
            Some(Timestamp::from_secs(1_700_000_000))
        );
        assert_eq!(parsed.body.plain.as_deref(), Some("Hi ✓\nline two"));
        assert_eq!(parsed.body.html.as_deref(), Some("<b>Hi</b>"));
        assert_eq!(parsed.attachments.len(), 1);
        let att = &parsed.attachments[0];
        assert_eq!(att.meta.filename, "data.csv");
        assert_eq!(att.meta.mime_type, "text/csv");
        assert_eq!(att.data, b"a,b\n1,2\n");
        assert_eq!(att.meta.size, 8);
        assert_eq!(att.meta.part_id, "1");
        assert!(!att.meta.inline);

        // The same message through the Gmail `raw` envelope.
        let json = json!({"id": "m9", "threadId": "t9", "labelIds": ["SENT"], "raw": b64url_encode(raw.as_bytes())});
        let remote = parse_gmail_message(AccountId(2), &json, MessageFormat::Full).unwrap();
        assert_eq!(remote.message.subject, "Raw ☺");
        assert_eq!(remote.message.date, Timestamp::from_secs(1_700_000_000));
        assert_eq!(remote.message.attachments.len(), 1);
        assert!(remote.attachments_known);
        assert_eq!(
            remote.body.unwrap().plain.as_deref(),
            Some("Hi ✓\nline two")
        );
    }
}
