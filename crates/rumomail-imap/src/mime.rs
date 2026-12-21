//! From what IMAP returns to the contract's message model: header fields
//! (parsed by `mail-parser`, so RFC 2047 words, groups and folding are
//! handled by a real parser), body parts decoded from their transfer
//! encoding and charset, attachments from `BODYSTRUCTURE`, snippets, and
//! the envelope of an outgoing message.
//!
//! Everything here is untrusted input and is only ever decoded to text or
//! bytes; nothing is rendered or executed.

use crate::proto::BodyPart;
use base64::Engine;
use mail_parser::MessageParser;
use rumomail_core::ids::AttachmentId;
use rumomail_core::model::{Address, Attachment};
use rumomail_core::time::Timestamp;
use rumomail_core::unsubscribe::UnsubscribeInfo;

/// The header fields the backend fetches for every message.
pub const HEADER_FIELDS: &str = "FROM SENDER TO CC BCC REPLY-TO SUBJECT DATE MESSAGE-ID \
                                 IN-REPLY-TO REFERENCES LIST-UNSUBSCRIBE LIST-UNSUBSCRIBE-POST \
                                 DELIVERED-TO X-ORIGINAL-TO ENVELOPE-TO";

/// The fields that decide threading on servers without thread ids.
pub const THREAD_FIELDS: &str = "MESSAGE-ID IN-REPLY-TO REFERENCES";

/// Longest snippet, in characters (Gmail's are about 200).
pub const SNIPPET_CHARS: usize = 200;

/// How much of a text part is fetched to make a snippet.
pub const SNIPPET_BYTES: usize = 2048;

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
    pub date: Option<Timestamp>,
    pub unsubscribe: Option<UnsubscribeInfo>,
    /// `Delivered-To` / `X-Original-To` / `Envelope-To` addresses.
    pub delivered_to: Vec<String>,
}

impl HeaderFields {
    /// The `Message-ID` that identifies this message's thread: the first of
    /// `References`, else `In-Reply-To`, else its own.
    pub fn thread_root(&self) -> Option<&str> {
        self.references
            .first()
            .or(self.in_reply_to.as_ref())
            .or(self.message_id.as_ref())
            .map(String::as_str)
    }
}

/// Header text for display: control characters become spaces, runs of
/// white space collapse, bidirectional overrides are removed.
pub fn clean_header_text(text: &str) -> String {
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

/// Parse a header block (as returned by `BODY[HEADER.FIELDS (…)]`, or a
/// whole message).
pub fn parse_headers(raw: &[u8]) -> HeaderFields {
    let Some(parsed) = MessageParser::new().parse_headers(raw) else {
        return HeaderFields::default();
    };
    let raw_header = |name: &'static str| {
        parsed.headers().get(name).map(|h| {
            String::from_utf8_lossy(h.raw_value())
                .replace(['\r', '\n'], " ")
                .trim()
                .to_owned()
        })
    };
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
        unsubscribe: raw_header("List-Unsubscribe").and_then(|list| {
            UnsubscribeInfo::parse(&list, raw_header("List-Unsubscribe-Post").as_deref())
        }),
        delivered_to: {
            let mut out = Vec::new();
            for header in parsed.headers() {
                if rumomail_core::identity::ENVELOPE_HEADERS
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(header.name().as_str()))
                {
                    let text = String::from_utf8_lossy(header.raw_value());
                    rumomail_core::identity::push_envelope_addresses(&text, &mut out);
                }
            }
            out
        },
    }
}

// ---------------------------------------------------------------------------
// Decoding fetched parts
// ---------------------------------------------------------------------------

/// Undo a Content-Transfer-Encoding. `partial` marks data cut off by a
/// partial fetch, whose incomplete tail is dropped instead of failing.
pub fn decode_transfer(data: &[u8], encoding: &str, partial: bool) -> Vec<u8> {
    match encoding {
        "base64" => {
            let mut compact: Vec<u8> = data
                .iter()
                .copied()
                .filter(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
                .collect();
            if partial {
                compact.truncate(compact.len() - compact.len() % 4);
            }
            let engine = base64::engine::GeneralPurpose::new(
                &base64::alphabet::STANDARD,
                base64::engine::GeneralPurposeConfig::new()
                    .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent)
                    .with_decode_allow_trailing_bits(true),
            );
            engine.decode(&compact).unwrap_or_default()
        }
        "quoted-printable" => {
            let mut out = Vec::with_capacity(data.len());
            let mut i = 0;
            while i < data.len() {
                let b = data[i];
                if b != b'=' {
                    out.push(b);
                    i += 1;
                    continue;
                }
                let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
                match (data.get(i + 1).copied(), data.get(i + 2).copied()) {
                    // Soft line breaks.
                    (Some(b'\r'), Some(b'\n')) => i += 3,
                    (Some(b'\n'), _) => i += 2,
                    (Some(a), Some(c)) if hex(a).is_some() && hex(c).is_some() => {
                        out.push(hex(a).unwrap_or(0) * 16 + hex(c).unwrap_or(0));
                        i += 3;
                    }
                    // Cut off by a partial fetch.
                    (None, _) | (Some(_), None) if partial => break,
                    _ => {
                        out.push(b);
                        i += 1;
                    }
                }
            }
            out
        }
        _ => data.to_vec(),
    }
}

/// Decode a text part to UTF-8 with `\n` line endings.
pub fn decode_text(data: &[u8], encoding: &str, charset: Option<&str>, partial: bool) -> String {
    let bytes = decode_transfer(data, encoding, partial);
    let mut text = String::with_capacity(bytes.len());
    mail_parser::decoders::charsets::decode_append(
        charset.unwrap_or("utf-8").as_bytes(),
        &bytes,
        &mut text,
    );
    if partial && text.ends_with('\u{FFFD}') {
        // A multi-byte character cut in half by the partial fetch.
        text.pop();
    }
    if text.contains('\r') {
        text = text.replace("\r\n", "\n").replace('\r', "\n");
    }
    text
}

/// **(R10)** [`decode_text`] for a body part: its transfer encoding and
/// charset, and RFC 3676 `format=flowed` soft breaks joined for
/// `text/plain`. The backend's body fetch should call this instead of
/// [`decode_text`] (owner: engine).
pub fn decode_part_text(data: &[u8], part: &BodyPart, partial: bool) -> String {
    let text = decode_text(data, &part.encoding, part.param("charset"), partial);
    let flowed = part.mime == "text/plain"
        && part
            .param("format")
            .is_some_and(|f| f.eq_ignore_ascii_case("flowed"));
    if flowed {
        let delsp = part
            .param("delsp")
            .is_some_and(|d| d.eq_ignore_ascii_case("yes"));
        rumomail_core::decode_format_flowed(&text, delsp)
    } else {
        text
    }
}

/// A list snippet from plain text: white space collapsed, quoted lines and
/// the rest cut off.
pub fn snippet_from_plain(text: &str) -> String {
    let mut out = String::new();
    let mut count = 0;
    let mut last_space = true;
    for line in text.lines() {
        if line.trim_start().starts_with('>') {
            continue;
        }
        for c in line.chars().chain(std::iter::once(' ')) {
            let c = if c.is_whitespace() || c.is_control() {
                ' '
            } else {
                c
            };
            if c == ' ' {
                if last_space {
                    continue;
                }
                last_space = true;
            } else {
                last_space = false;
            }
            out.push(c);
            count += 1;
            if count >= SNIPPET_CHARS {
                return out.trim_end().to_owned();
            }
        }
    }
    out.trim_end().to_owned()
}

pub fn snippet_from_html(html: &str) -> String {
    snippet_from_plain(&mail_parser::decoders::html::html_to_text(html))
}

// ---------------------------------------------------------------------------
// BODYSTRUCTURE -> what to fetch
// ---------------------------------------------------------------------------

fn is_attachment(part: &BodyPart) -> bool {
    part.disposition.as_deref() == Some("attachment") || part.filename().is_some()
}

/// The parts that make up the readable body and the attachments.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Layout<'a> {
    pub plain: Vec<&'a BodyPart>,
    pub html: Vec<&'a BodyPart>,
    pub attachments: Vec<&'a BodyPart>,
}

/// Classify the leaves of a message. Within a `multipart/alternative` the
/// plain and the HTML alternative are both kept (the reader prefers plain);
/// named or `attachment` parts and everything that is not text are
/// attachments.
pub fn layout(root: &BodyPart) -> Layout<'_> {
    let mut out = Layout::default();
    for leaf in root.leaves() {
        if !is_attachment(leaf) && leaf.mime == "text/plain" {
            out.plain.push(leaf);
        } else if !is_attachment(leaf) && leaf.mime == "text/html" {
            out.html.push(leaf);
        } else {
            out.attachments.push(leaf);
        }
    }
    out
}

/// Decoded size of a part from its encoded size.
fn decoded_size(part: &BodyPart) -> u64 {
    if part.encoding == "base64" {
        // 76-character lines plus CRLF: 57 bytes per 78 encoded.
        part.size * 57 / 78
    } else {
        part.size
    }
}

/// The contract's attachment list. The attachment id is the IMAP section,
/// which `get_attachment` fetches.
pub fn attachments(root: &BodyPart) -> Vec<Attachment> {
    layout(root)
        .attachments
        .into_iter()
        .map(|part| Attachment {
            id: AttachmentId::new(part.section.clone()),
            part_id: part.section.clone(),
            filename: part
                .filename()
                .map(decode_rfc2047)
                .map(|n| clean_header_text(&n))
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| {
                    // **(R11)** An attached message is never "noname".
                    // BODYSTRUCTURE carries its envelope, but the parsed
                    // part does not keep the subject yet.
                    if part.mime.starts_with("message/") {
                        "Attached message.eml".to_owned()
                    } else if part.mime == "text/calendar" || part.mime == "application/ics" {
                        // (R20) The same name the Gmail paths give it.
                        "invite.ics".to_owned()
                    } else {
                        "noname".to_owned()
                    }
                }),
            mime_type: part.mime.clone(),
            size: decoded_size(part),
            content_id: part.content_id.clone().filter(|c| !c.is_empty()),
            inline: part.disposition.as_deref() != Some("attachment")
                && (part.disposition.as_deref() == Some("inline")
                    || part.content_id.as_deref().is_some_and(|c| !c.is_empty())),
        })
        .collect()
}

/// Decode RFC 2047 encoded words in a parameter value (servers pass file
/// names through as written).
pub fn decode_rfc2047(value: &str) -> String {
    if !value.contains("=?") {
        return value.to_owned();
    }
    let block = format!("Subject: {value}\r\n\r\n");
    MessageParser::new()
        .parse_headers(block.as_bytes())
        .and_then(|m| m.subject().map(str::to_owned))
        .unwrap_or_else(|| value.to_owned())
}

// ---------------------------------------------------------------------------
// Outgoing mail
// ---------------------------------------------------------------------------

/// What SMTP needs from a message to be sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outgoing {
    /// Every To, Cc and Bcc address, without duplicates.
    pub recipients: Vec<String>,
    /// The message as transmitted: the `Bcc` header removed.
    pub data: Vec<u8>,
    pub fields: HeaderFields,
}

/// Split a message into its header block and the rest.
fn header_end(raw: &[u8]) -> usize {
    let mut i = 0;
    while i < raw.len() {
        let line_end = raw[i..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(raw.len(), |p| i + p + 1);
        let line = &raw[i..line_end];
        if line == b"\r\n" || line == b"\n" {
            return line_end;
        }
        i = line_end;
    }
    raw.len()
}

/// Remove every `name` header (with its folded continuation lines).
pub fn strip_header(raw: &[u8], name: &str) -> Vec<u8> {
    let end = header_end(raw);
    let mut out = Vec::with_capacity(raw.len());
    let mut skipping = false;
    for line in raw[..end].split_inclusive(|b| *b == b'\n') {
        let continuation = matches!(line.first(), Some(b' ') | Some(b'\t'));
        if !continuation {
            let colon = line.iter().position(|b| *b == b':');
            skipping = colon.is_some_and(|c| {
                std::str::from_utf8(&line[..c])
                    .is_ok_and(|field| field.trim().eq_ignore_ascii_case(name))
            });
        }
        if !skipping {
            out.extend_from_slice(line);
        }
    }
    out.extend_from_slice(&raw[end..]);
    out
}

pub fn outgoing(raw: &[u8]) -> Outgoing {
    let fields = parse_headers(&raw[..header_end(raw)]);
    let mut recipients: Vec<String> = Vec::new();
    for address in fields.to.iter().chain(&fields.cc).chain(&fields.bcc) {
        let email = address.email.trim().to_owned();
        if !email.is_empty() && !recipients.iter().any(|r| r.eq_ignore_ascii_case(&email)) {
            recipients.push(email);
        }
    }
    Outgoing {
        recipients,
        data: strip_header(raw, "Bcc"),
        fields,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Parser, parse_body_structure};

    #[test]
    fn header_fields_are_decoded_by_a_real_parser() {
        let raw = b"From: =?UTF-8?B?QWRhIEzDtnZlbGFjZQ==?= <ada@example.com>\r\n\
To: \"Babbage, Charles\" <cb@example.com>, me@example.com\r\n\
Cc: Team: a@example.com, b@example.com;\r\n\
Subject: =?utf-8?q?Caf=C3=A9_plans?=\r\n for Q3\r\n\
Date: Thu, 17 Dec 2026 10:00:00 +0100\r\n\
Message-ID: <abc@mail.example.com>\r\n\
In-Reply-To: <prev@mail.example.com>\r\n\
References: <first@mail.example.com>\r\n <prev@mail.example.com>\r\n\
List-Unsubscribe: <https://example.com/u?x=1>,\r\n <mailto:u@example.com>\r\n\
List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n\r\n";
        let h = parse_headers(raw);
        assert_eq!(h.from, Address::new("Ada Lövelace", "ada@example.com"));
        assert_eq!(h.to.len(), 2);
        assert_eq!(h.to[0], Address::new("Babbage, Charles", "cb@example.com"));
        assert_eq!(h.cc.len(), 2);
        assert_eq!(h.subject, "Café plans for Q3");
        assert_eq!(h.message_id.as_deref(), Some("<abc@mail.example.com>"));
        assert_eq!(h.in_reply_to.as_deref(), Some("<prev@mail.example.com>"));
        assert_eq!(h.references.len(), 2);
        assert_eq!(h.thread_root(), Some("<first@mail.example.com>"));
        assert_eq!(h.date, Some(Timestamp::from_secs(1_797_498_000)));
        let unsubscribe = h.unsubscribe.unwrap();
        assert!(unsubscribe.one_click);
        assert_eq!(
            unsubscribe.url.as_deref(),
            Some("https://example.com/u?x=1")
        );
        // Garbage does not panic.
        assert_eq!(parse_headers(b"\xff\xfe"), HeaderFields::default());
    }

    #[test]
    fn transfer_encodings_and_charsets() {
        assert_eq!(
            decode_text(b"SGVsbG8gd8O2cmxk\r\n", "base64", Some("utf-8"), false),
            "Hello wörld"
        );
        assert_eq!(
            decode_text(
                b"caf=E9 =\r\ncr=E8me\r\nx",
                "quoted-printable",
                Some("iso-8859-1"),
                false
            ),
            "café crème\nx"
        );
        // Partial data: incomplete base64 quantum / escape / character.
        assert_eq!(
            decode_text(b"SGVsbG8gd8O2c", "base64", None, true),
            "Hello wö"
        );
        assert_eq!(decode_text(b"abc=E", "quoted-printable", None, true), "abc");
        assert_eq!(
            decode_text(
                "caf\u{e9}".as_bytes().split_last().unwrap().1,
                "7bit",
                None,
                true
            ),
            "caf"
        );
        assert_eq!(decode_transfer(b"\x00\x01", "binary", false), b"\x00\x01");
    }

    /// **(R9, R10)** Legacy CJK charsets decode (mail-parser is built with
    /// `full_encoding`), and flowed text parts are joined.
    #[test]
    fn legacy_charsets_and_flowed_parts_decode() {
        let jis = [
            27, 36, 66, 36, 51, 36, 115, 36, 75, 36, 65, 36, 79, 64, 36, 51, 38, 27, 40, 66,
        ];
        assert_eq!(
            decode_text(&jis, "7bit", Some("iso-2022-jp"), false),
            "こんにちは世界"
        );
        let sjis = [
            147, 250, 150, 123, 140, 234, 130, 204, 131, 129, 129, 91, 131, 139,
        ];
        assert_eq!(
            decode_text(&sjis, "8bit", Some("shift_jis"), false),
            "日本語のメール"
        );
        let euc_kr = [199, 209, 177, 185, 190, 238, 32, 184, 222, 192, 207];
        assert_eq!(
            decode_text(&euc_kr, "8bit", Some("euc-kr"), false),
            "한국어 메일"
        );
        assert_eq!(
            parse_headers(b"Subject: =?ISO-2022-JP?B?GyRCN29MPiVGJTklSBsoQg==?=\r\n\r\n").subject,
            "件名テスト"
        );
        let part = |params: Vec<(&str, &str)>| BodyPart {
            section: "1".into(),
            mime: "text/plain".into(),
            params: params
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
            encoding: "7bit".into(),
            ..Default::default()
        };
        let flowed = b"a few \r\nthoughts.\r\n-- \r\nAda";
        assert_eq!(
            decode_part_text(
                flowed,
                &part(vec![("charset", "utf-8"), ("format", "flowed")]),
                false
            ),
            "a few thoughts.\n-- \nAda"
        );
        assert_eq!(
            decode_part_text(flowed, &part(vec![("charset", "utf-8")]), false),
            "a few \nthoughts.\n-- \nAda"
        );
    }

    #[test]
    fn attached_messages_are_not_noname() {
        let root = BodyPart {
            mime: "multipart/mixed".into(),
            children: vec![
                BodyPart {
                    section: "1".into(),
                    mime: "text/plain".into(),
                    ..Default::default()
                },
                BodyPart {
                    section: "2".into(),
                    mime: "message/rfc822".into(),
                    size: 300,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        let atts = attachments(&root);
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].filename, "Attached message.eml");
        assert_eq!(atts[0].mime_type, "message/rfc822");
    }

    #[test]
    fn snippets_skip_quotes_and_collapse_space() {
        assert_eq!(
            snippet_from_plain("Hi  there,\n\n> quoted\nsee\tyou   soon\n"),
            "Hi there, see you soon"
        );
        assert_eq!(snippet_from_plain(&"x".repeat(900)).chars().count(), 200);
        assert_eq!(
            snippet_from_html(
                "<html><head><style>p{}</style></head><body><p>Tom &amp; Jerry</p><script>x()</script></body></html>"
            ),
            "Tom & Jerry"
        );
    }

    #[test]
    fn layout_and_attachments_from_body_structure() {
        let text = b"(((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"utf-8\") NIL NIL \"7BIT\" 12 1 NIL NIL NIL)(\"TEXT\" \"HTML\" NIL NIL NIL \"7BIT\" 30 1 NIL NIL NIL) \"ALTERNATIVE\")(\"IMAGE\" \"PNG\" (\"NAME\" \"=?utf-8?q?caf=C3=A9.png?=\") \"<logo1>\" NIL \"BASE64\" 780 NIL (\"INLINE\" NIL) NIL)(\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 5 1 NIL (\"ATTACHMENT\" (\"FILENAME\" \"notes.txt\")) NIL) \"MIXED\")";
        let value = Parser::new(text).next().unwrap().unwrap();
        let root = parse_body_structure(value.list().unwrap(), "", 0).unwrap();
        let l = layout(&root);
        assert_eq!(l.plain.len(), 1);
        assert_eq!(l.plain[0].section, "1.1");
        assert_eq!(l.html[0].section, "1.2");
        let atts = attachments(&root);
        assert_eq!(atts.len(), 2);
        assert_eq!(atts[0].filename, "café.png");
        assert_eq!(atts[0].part_id, "2");
        assert_eq!(atts[0].id.as_str(), "2");
        assert!(atts[0].inline);
        assert_eq!(atts[0].size, 570);
        assert_eq!(atts[0].content_id.as_deref(), Some("logo1"));
        assert_eq!(atts[1].filename, "notes.txt");
        assert!(!atts[1].inline);
    }

    #[test]
    fn outgoing_mail_loses_bcc_but_keeps_its_recipients() {
        let raw = b"From: me@example.com\r\nTo: a@example.com\r\nBcc: secret@example.com,\r\n\tother@example.com\r\nCc: A@example.com, c@example.com\r\nSubject: hi\r\n\r\nBcc: this is body text\r\n";
        let out = outgoing(raw);
        assert_eq!(
            out.recipients,
            vec![
                "a@example.com",
                "c@example.com",
                "secret@example.com",
                "other@example.com"
            ]
        );
        let text = String::from_utf8(out.data).unwrap();
        assert!(!text.contains("secret@example.com"));
        assert!(!text.contains("other@example.com"));
        assert!(text.contains("Bcc: this is body text"));
        assert!(text.contains("Subject: hi\r\n\r\n"));
        assert_eq!(out.fields.subject, "hi");
    }
}
