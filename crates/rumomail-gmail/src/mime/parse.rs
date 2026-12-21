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
use rumomail_core::backend::{MessageFormat, RemoteMessage};
use rumomail_core::unsubscribe::UnsubscribeInfo;
use rumomail_core::{
    AccountId, Address, Attachment, AttachmentId, Error, HistoryId, LabelId, Message, MessageBody,
    MessageId, Result, ThreadId, Timestamp,
};
use serde_json::Value;

/// Headers RumoMail needs from a message; requested with `metadataHeaders`.
pub const METADATA_HEADERS: [&str; 15] = [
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
    "Delivered-To",
    "X-Original-To",
    "Envelope-To",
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
    /// `Delivered-To` / `X-Original-To` / `Envelope-To` addresses.
    pub delivered_to: Vec<String>,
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
        delivered_to: envelope_recipients(parsed),
    }
}

/// A header's value as written (unfolded, not decoded): the unsubscribe
/// headers are URI lists, which the structured parsers would mangle.
/// Every envelope-recipient header (they repeat: one per hop).
fn envelope_recipients(parsed: &mail_parser::Message<'_>) -> Vec<String> {
    let mut out = Vec::new();
    for header in parsed.headers() {
        let name = header.name();
        if rumomail_core::identity::ENVELOPE_HEADERS
            .iter()
            .any(|h| h.eq_ignore_ascii_case(name.as_str()))
        {
            let text = String::from_utf8_lossy(header.raw_value());
            rumomail_core::identity::push_envelope_addresses(&text, &mut out);
        }
    }
    out
}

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
/// directly; anything else goes through `mail-parser`'s charset tables
/// (built with `full_encoding`) by wrapping the bytes in a one-part message.
///
/// **(R9)** Valid UTF-8 is not proof of UTF-8: 7-bit ISO-2022-JP always is.
/// The label wins, except that a Latin-1/Windows-1252 label on bytes with
/// UTF-8 multi-byte sequences is a mislabel (real Latin-1 text almost never
/// forms valid UTF-8 sequences) and is read as UTF-8.
fn decode_text(bytes: &[u8], charset: Option<&str>) -> String {
    let utf8 = matches!(
        charset,
        None | Some("utf-8" | "utf8" | "us-ascii" | "ascii")
    );
    let latin = matches!(
        charset,
        Some("iso-8859-1" | "latin1" | "latin-1" | "windows-1252" | "cp1252")
    );
    let valid = std::str::from_utf8(bytes).is_ok();
    if utf8
        || (latin && valid && !bytes.is_ascii())
        || (valid && bytes.is_ascii() && !is_escape_charset(charset))
    {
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

/// Charsets whose 7-bit form is not ASCII text (escape sequences or
/// shifted encodings).
fn is_escape_charset(charset: Option<&str>) -> bool {
    charset.is_some_and(|c| {
        c.starts_with("iso-2022")
            || c.starts_with("utf-7")
            || c == "hz-gb-2312"
            || c.starts_with("csiso2022")
    })
}

/// **(R10)** `format=flowed` (RFC 3676) parameters of a Content-Type:
/// `Some(delsp)` when the text is flowed.
fn flowed_of(content_type: Option<&str>) -> Option<bool> {
    let ct = content_type?.to_ascii_lowercase();
    let param = |name: &str| {
        ct.split(';').skip(1).find_map(|p| {
            let (key, value) = p.split_once('=')?;
            (key.trim() == name).then(|| value.trim().trim_matches(['"', '\'']).to_owned())
        })
    };
    (param("format").as_deref() == Some("flowed")).then(|| param("delsp").as_deref() == Some("yes"))
}

/// The plain text of a part, flowed text joined.
fn plain_text(text: String, flowed: Option<bool>) -> String {
    let text = normalize_newlines(text);
    match flowed {
        Some(delsp) => rumomail_core::decode_format_flowed(&text, delsp),
        None => text,
    }
}

/// The file name of an attached message: its subject (R11), never
/// "noname".
fn attached_message_name(subject: Option<&str>) -> String {
    let subject = subject.map(clean_header_text).unwrap_or_default();
    let subject: String = subject
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '\0') {
                '-'
            } else {
                c
            }
        })
        .take(120)
        .collect();
    let subject = subject.trim();
    if subject.is_empty() {
        "Attached message.eml".to_owned()
    } else {
        format!("{subject}.eml")
    }
}

/// A name for a part that has none: an invitation is "invite.ics" (R20),
/// anything else "noname".
fn unnamed_part_name(mime: &str) -> String {
    match mime {
        "text/calendar" | "application/ics" => "invite.ics".to_owned(),
        _ => "noname".to_owned(),
    }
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
    /// Indices of unnamed calendar parts (named "invite.ics" here).
    unnamed_invites: Vec<usize>,
}

impl Collected {
    /// Note that the attachment just pushed was an unnamed invitation.
    fn note_unnamed_invite(&mut self, named: bool) {
        let mime = self.attachments.last().map(|a| a.mime_type.as_str());
        if !named && matches!(mime, Some("text/calendar" | "application/ics")) {
            self.unnamed_invites.push(self.attachments.len() - 1);
        }
    }

    /// Unnamed calendar parts that only repeat a named `.ics` attachment
    /// (Google Calendar sends both) are dropped, so the invitation is one
    /// chip, on every path. Returns the kept indices.
    fn drop_repeated_invites(&mut self) -> Vec<usize> {
        let named_invite = self.attachments.iter().enumerate().any(|(ix, a)| {
            !self.unnamed_invites.contains(&ix)
                && (a.mime_type == "text/calendar"
                    || a.mime_type == "application/ics"
                    || a.filename.to_ascii_lowercase().ends_with(".ics"))
        });
        let keep: Vec<usize> = (0..self.attachments.len())
            .filter(|ix| !(named_invite && self.unnamed_invites.contains(ix)))
            .collect();
        if keep.len() != self.attachments.len() {
            let all = std::mem::take(&mut self.attachments);
            self.attachments = all
                .into_iter()
                .enumerate()
                .filter(|(ix, _)| keep.contains(ix))
                .map(|(_, a)| a)
                .collect();
        }
        self.unnamed_invites.clear();
        keep
    }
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
    if let Some(children) = part["parts"].as_array().filter(|c| !c.is_empty())
        && mime != "message/rfc822"
        && (mime.starts_with("multipart/") || part["filename"].as_str().unwrap_or("").is_empty())
    {
        for child in children {
            walk_payload(child, depth + 1, out);
        }
        return;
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
        let content_type = header_value(part, "Content-Type");
        let charset = charset_of(content_type);
        let text = decode_text(&bytes, charset.as_deref());
        if mime == "text/html" {
            out.add_html(text);
        } else {
            out.add_plain(plain_text(text, flowed_of(content_type)));
        }
        return;
    }
    if mime.starts_with("multipart/") {
        return; // empty container
    }
    if filename.is_empty()
        && attachment_id.is_empty()
        && body["size"].as_u64().unwrap_or(0) == 0
        && mime != "message/rfc822"
    {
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
        filename: if !filename.is_empty() {
            clean_header_text(filename)
        } else if mime == "message/rfc822" {
            // **(R11)** Gmail lists the attached message's headers on its
            // first child part.
            let subject = header_value(part, "Subject").or_else(|| {
                part["parts"]
                    .as_array()
                    .and_then(|c| c.first())
                    .and_then(|child| header_value(child, "Subject"))
            });
            attached_message_name(subject.map(decode_entities).as_deref())
        } else {
            unnamed_part_name(&mime)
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
    out.note_unnamed_invite(!filename.is_empty());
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
                collected.drop_repeated_invites();
                let (body, attachments) = collected.body();
                (fields, Some(body), attachments, true)
            } else {
                (fields, None, Vec::new(), false)
            }
        };

    let message = Message {
        unsubscribe: fields.unsubscribe,
        delivered_to: fields.delivered_to,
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
        // **(R20)** Only text/plain is body text (as on the Gmail-API and
        // IMAP paths); text/calendar and other text/* are attachments.
        PartKind::Text
            if !disposition_attachment
                && !named
                && part.content_type().is_none_or(|ct| {
                    ct.ctype().eq_ignore_ascii_case("text")
                        && ct
                            .subtype()
                            .is_none_or(|sub| sub.eq_ignore_ascii_case("plain"))
                }) =>
        {
            if let Some(text) = part.text() {
                let flowed = part.content_type().and_then(|ct| {
                    ct.attribute("format")
                        .filter(|f| f.eq_ignore_ascii_case("flowed"))
                        .map(|_| {
                            ct.attribute("delsp")
                                .is_some_and(|d| d.eq_ignore_ascii_case("yes"))
                        })
                });
                out.add_plain(plain_text(text.into_owned(), flowed));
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
            .unwrap_or_else(|| match part.kind() {
                // **(R11)** An attached message is named after its subject.
                PartKind::Message(inner) => attached_message_name(inner.subject()),
                _ if mime_type.starts_with("message/") => attached_message_name(None),
                _ => unnamed_part_name(&mime_type),
            }),
        mime_type,
        size: bytes.len() as u64,
        content_id,
        inline: !disposition_attachment && part.is_inline(),
    });
    out.note_unnamed_invite(named);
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
    let keep = collected.drop_repeated_invites();
    let data: Vec<Vec<u8>> = data
        .into_iter()
        .enumerate()
        .filter(|(ix, _)| keep.contains(ix))
        .map(|(_, d)| d)
        .collect();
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

    /// One `format=full` message whose single body part carries `bytes`.
    fn single_part(mime: &str, content_type: &str, bytes: &[u8]) -> Value {
        json!({
            "id": "m", "threadId": "t",
            "payload": {
                "mimeType": mime,
                "headers": [{"name": "Content-Type", "value": content_type}],
                "body": {"size": bytes.len(), "data": b64url_encode(bytes)}
            }
        })
    }

    /// A raw message with one text part in `charset`, transfer-encoded as
    /// 8bit (bytes as they are).
    fn raw_single(content_type: &str, subject: &str, bytes: &[u8]) -> Vec<u8> {
        let mut raw = format!(
            "From: a@example.com\r\nSubject: {subject}\r\nContent-Type: {content_type}\r\nContent-Transfer-Encoding: 8bit\r\n\r\n"
        )
        .into_bytes();
        raw.extend_from_slice(bytes);
        raw
    }

    /// **(R9)** Legacy CJK charsets decode on the Gmail-API path and the
    /// raw path; ISO-2022-JP is valid UTF-8 and must still be decoded.
    #[test]
    fn legacy_cjk_charsets_decode_on_both_paths() {
        let cases: [(&str, &[u8], &str); 5] = [
            (
                "iso-2022-jp",
                &[
                    27, 36, 66, 36, 51, 36, 115, 36, 75, 36, 65, 36, 79, 64, 36, 51, 38, 27, 40, 66,
                ],
                "こんにちは世界",
            ),
            (
                "shift_jis",
                &[
                    147, 250, 150, 123, 140, 234, 130, 204, 131, 129, 129, 91, 131, 139,
                ],
                "日本語のメール",
            ),
            (
                "euc-kr",
                &[199, 209, 177, 185, 190, 238, 32, 184, 222, 192, 207],
                "한국어 메일",
            ),
            (
                "big5",
                &[164, 164, 164, 229, 182, 108, 165, 243],
                "中文郵件",
            ),
            ("gbk", &[214, 208, 206, 196, 211, 202, 188, 254], "中文邮件"),
        ];
        for (charset, bytes, expected) in cases {
            let ct = format!("text/plain; charset=\"{charset}\"");
            let api = parse_gmail_message(
                AccountId(1),
                &single_part("text/plain", &ct, bytes),
                MessageFormat::Full,
            )
            .unwrap();
            assert_eq!(
                api.body.unwrap().plain.as_deref(),
                Some(expected),
                "{charset} (API)"
            );
            let raw = parse_rfc822(&raw_single(&ct, "x", bytes)).unwrap();
            assert_eq!(raw.body.plain.as_deref(), Some(expected), "{charset} (raw)");
        }
        // Headers: an RFC 2047 ISO-2022-JP subject.
        let raw = parse_rfc822(&raw_single(
            "text/plain; charset=utf-8",
            "=?ISO-2022-JP?B?GyRCN29MPiVGJTklSBsoQg==?=",
            b"x",
        ))
        .unwrap();
        assert_eq!(raw.fields.subject, "件名テスト");
        let api = parse_header_list(
            &json!([{"name": "Subject", "value": "=?ISO-2022-JP?B?GyRCN29MPiVGJTklSBsoQg==?="}]),
        );
        assert_eq!(api.subject, "件名テスト");
        // A Latin-1 label on UTF-8 bytes is a mislabel; on Latin-1 bytes it
        // is honoured.
        assert_eq!(decode_text("café".as_bytes(), Some("iso-8859-1")), "café");
        assert_eq!(
            decode_text(&[0x63, 0x61, 0x66, 0xE9], Some("iso-8859-1")),
            "café"
        );
        assert_eq!(
            decode_text(b"plain ascii", Some("windows-1252")),
            "plain ascii"
        );
    }

    /// **(R10)** format=flowed is joined on both paths; fixed text is not.
    #[test]
    fn format_flowed_is_decoded_on_both_paths() {
        let flowed = b"Hello Jonas, here are a few \r\nthoughts that I \r\nwant to share.\r\n\r\n> quoted soft \r\n> break\r\n-- \r\nAda\r\n";
        let ct = "text/plain; charset=utf-8; format=flowed";
        let api = parse_gmail_message(
            AccountId(1),
            &single_part("text/plain", ct, flowed),
            MessageFormat::Full,
        )
        .unwrap();
        let expected = "Hello Jonas, here are a few thoughts that I want to share.\n\n> quoted soft break\n-- \nAda\n";
        assert_eq!(api.body.unwrap().plain.as_deref(), Some(expected));
        let raw = parse_rfc822(&raw_single(ct, "x", flowed)).unwrap();
        assert_eq!(raw.body.plain.as_deref(), Some(expected));
        // delsp=yes removes the space before the break.
        let ct = "text/plain; format=\"flowed\"; delsp=yes";
        let api = parse_gmail_message(
            AccountId(1),
            &single_part("text/plain", ct, "日本語 \r\nのメール".as_bytes()),
            MessageFormat::Full,
        )
        .unwrap();
        assert_eq!(api.body.unwrap().plain.as_deref(), Some("日本語のメール"));
        // Without format=flowed, trailing spaces keep their line breaks.
        let raw = parse_rfc822(&raw_single(
            "text/plain; charset=utf-8",
            "x",
            b"one \r\ntwo",
        ))
        .unwrap();
        assert_eq!(raw.body.plain.as_deref(), Some("one \ntwo"));
    }

    /// **(R11)** An attached message is a chip named after its subject on
    /// both paths, and its text is not merged into the body.
    #[test]
    fn attached_messages_are_named_after_their_subject() {
        let inner = "From: b@example.com\r\nSubject: Q4 numbers / draft\r\nContent-Type: text/plain\r\n\r\ninner text\r\n";
        let raw = format!(
            "From: a@example.com\r\nSubject: Fwd\r\nContent-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nouter text\r\n--B\r\nContent-Type: message/rfc822\r\n\r\n{inner}\r\n--B--\r\n"
        );
        let parsed = parse_rfc822(raw.as_bytes()).unwrap();
        assert_eq!(parsed.body.plain.as_deref(), Some("outer text"));
        assert_eq!(parsed.attachments.len(), 1);
        assert_eq!(
            parsed.attachments[0].meta.filename,
            "Q4 numbers - draft.eml"
        );
        assert_eq!(parsed.attachments[0].meta.mime_type, "message/rfc822");
        assert!(String::from_utf8_lossy(&parsed.attachments[0].data).contains("inner text"));

        let api = json!({
            "id": "m", "threadId": "t",
            "payload": {
                "mimeType": "multipart/mixed",
                "parts": [
                    {"partId": "0", "mimeType": "text/plain", "body": {"size": 10, "data": b64url_encode(b"outer text")}},
                    {"partId": "1", "mimeType": "message/rfc822", "filename": "",
                     "body": {"size": 120},
                     "parts": [{"partId": "1.0", "mimeType": "text/plain",
                                "headers": [{"name": "Subject", "value": "Q4 numbers / draft"}],
                                "body": {"size": 10, "data": b64url_encode(b"inner text")}}]}
                ]
            }
        });
        let api = parse_gmail_message(AccountId(1), &api, MessageFormat::Full).unwrap();
        let body = api.body.unwrap();
        assert_eq!(body.plain.as_deref(), Some("outer text"));
        assert_eq!(api.message.attachments.len(), 1);
        assert_eq!(
            api.message.attachments[0].filename,
            "Q4 numbers - draft.eml"
        );
        // Without a subject the chip still has a name.
        assert_eq!(attached_message_name(None), "Attached message.eml");
    }

    /// **(R20)** text/calendar inside multipart/alternative is not body
    /// text on the raw path, as on the Gmail-API path.
    #[test]
    fn only_text_plain_is_body_text_on_the_raw_path() {
        let raw = "From: a@example.com\r\nSubject: Invite\r\nContent-Type: multipart/alternative; boundary=B\r\n\r\n--B\r\nContent-Type: text/plain\r\n\r\nYou are invited\r\n--B\r\nContent-Type: text/calendar; method=REQUEST\r\n\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n--B--\r\n";
        let parsed = parse_rfc822(raw.as_bytes()).unwrap();
        assert_eq!(parsed.body.plain.as_deref(), Some("You are invited"));
        assert!(
            parsed
                .attachments
                .iter()
                .any(|a| a.meta.mime_type == "text/calendar")
        );
        assert_eq!(parsed.attachments[0].meta.filename, "invite.ics");
        // With a named invite.ics attached as well, the invitation is one
        // chip, not two.
        let mixed = format!(
            "From: a@example.com\r\nSubject: Invite\r\nContent-Type: multipart/mixed; boundary=M\r\n\r\n--M\r\n{}\r\n--M\r\nContent-Type: application/ics; name=\"invite.ics\"\r\nContent-Disposition: attachment; filename=\"invite.ics\"\r\n\r\nBEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n--M--\r\n",
            raw.split_once("\r\n\r\n")
                .map(|(head, rest)| {
                    let ct = head
                        .lines()
                        .find(|l| l.starts_with("Content-Type"))
                        .unwrap_or_default();
                    format!("{ct}\r\n\r\n{rest}")
                })
                .unwrap()
        );
        let parsed = parse_rfc822(mixed.as_bytes()).unwrap();
        let names: Vec<&str> = parsed
            .attachments
            .iter()
            .map(|a| a.meta.filename.as_str())
            .collect();
        assert_eq!(names, ["invite.ics"]);
        assert_eq!(parsed.attachments[0].meta.mime_type, "application/ics");
        assert_eq!(parsed.body.plain.as_deref(), Some("You are invited"));
        let api = json!({
            "id": "m", "threadId": "t",
            "payload": {"mimeType": "multipart/alternative", "parts": [
                {"partId": "0", "mimeType": "text/plain", "body": {"size": 15, "data": b64url_encode(b"You are invited")}},
                {"partId": "1", "mimeType": "text/calendar", "body": {"size": 30, "data": b64url_encode(b"BEGIN:VCALENDAR\r\nEND:VCALENDAR")}}
            ]}
        });
        let api = parse_gmail_message(AccountId(1), &api, MessageFormat::Full).unwrap();
        assert_eq!(api.body.unwrap().plain.as_deref(), Some("You are invited"));
    }
}
