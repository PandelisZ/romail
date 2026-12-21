//! Messages of the mock servers: a small builder for test mail and the
//! server-side views of a stored message (`BODYSTRUCTURE`, `BODY[…]`
//! sections), computed from the raw bytes with `mail-parser`.

use crate::proto::quote;
use base64::Engine;
use mail_parser::{MessageParser, MessagePart, PartKind};

/// A message to put into a mock mailbox.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MockMail {
    /// (display name, address)
    pub from: (String, String),
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub html: Option<String>,
    /// (file name, MIME type, content)
    pub attachments: Vec<(String, String, Vec<u8>)>,
    pub message_id: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// Seconds since the epoch (the `Date` header and `INTERNALDATE`).
    pub date: i64,
    pub list_unsubscribe: Option<String>,
}

fn encode_word(text: &str) -> String {
    if text.is_ascii() && !text.contains(['"', '\r', '\n']) {
        text.to_owned()
    } else {
        format!(
            "=?UTF-8?B?{}?=",
            base64::engine::general_purpose::STANDARD.encode(text)
        )
    }
}

fn quoted_printable(text: &str) -> String {
    let mut out = String::new();
    let mut column = 0;
    for &b in text.replace('\n', "\r\n").as_bytes() {
        let piece = match b {
            b'\r' | b'\n' => {
                column = 0;
                (b as char).to_string()
            }
            b'=' => "=3D".to_owned(),
            b' '..=b'~' => (b as char).to_string(),
            _ => format!("={b:02X}"),
        };
        if column + piece.len() > 73 && b != b'\r' && b != b'\n' {
            out.push_str("=\r\n");
            column = 0;
        }
        if b != b'\r' && b != b'\n' {
            column += piece.len();
        }
        out.push_str(&piece);
    }
    out
}

fn base64_lines(data: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    let mut out = String::new();
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(&String::from_utf8_lossy(chunk));
        out.push_str("\r\n");
    }
    out
}

impl MockMail {
    pub fn new(from: (&str, &str), to: &str, subject: &str, body: &str) -> Self {
        let digest = crate::folders::hash64(&format!("{}{}{}{}", from.1, to, subject, body));
        MockMail {
            from: (from.0.to_owned(), from.1.to_owned()),
            to: vec![to.to_owned()],
            cc: Vec::new(),
            subject: subject.to_owned(),
            body: body.to_owned(),
            html: None,
            attachments: Vec::new(),
            message_id: format!("<{digest:016x}@mock.example>"),
            in_reply_to: None,
            references: Vec::new(),
            date: 1_797_000_000,
            list_unsubscribe: None,
        }
    }

    pub fn with_id(mut self, message_id: &str) -> Self {
        self.message_id = message_id.to_owned();
        self
    }

    pub fn at(mut self, date: i64) -> Self {
        self.date = date;
        self
    }

    /// Make this a reply to `parent`.
    pub fn reply_to(mut self, parent: &MockMail) -> Self {
        self.in_reply_to = Some(parent.message_id.clone());
        self.references = parent.references.clone();
        self.references.push(parent.message_id.clone());
        self
    }

    pub fn with_html(mut self, html: &str) -> Self {
        self.html = Some(html.to_owned());
        self
    }

    pub fn with_attachment(mut self, name: &str, mime: &str, data: &[u8]) -> Self {
        self.attachments
            .push((name.to_owned(), mime.to_owned(), data.to_vec()));
        self
    }

    pub fn to_rfc822(&self) -> Vec<u8> {
        let mut out = String::new();
        let from_name = encode_word(&self.from.0);
        if from_name.is_empty() {
            out.push_str(&format!("From: {}\r\n", self.from.1));
        } else if from_name.starts_with("=?") {
            out.push_str(&format!("From: {from_name} <{}>\r\n", self.from.1));
        } else {
            out.push_str(&format!("From: \"{from_name}\" <{}>\r\n", self.from.1));
        }
        out.push_str(&format!("To: {}\r\n", self.to.join(", ")));
        if !self.cc.is_empty() {
            out.push_str(&format!("Cc: {}\r\n", self.cc.join(", ")));
        }
        out.push_str(&format!("Subject: {}\r\n", encode_word(&self.subject)));
        out.push_str(&format!(
            "Date: {}\r\n",
            mail_parser::DateTime::from_timestamp(self.date).to_rfc822()
        ));
        out.push_str(&format!("Message-ID: {}\r\n", self.message_id));
        if let Some(parent) = &self.in_reply_to {
            out.push_str(&format!("In-Reply-To: {parent}\r\n"));
        }
        if !self.references.is_empty() {
            out.push_str(&format!(
                "References: {}\r\n",
                self.references.join("\r\n ")
            ));
        }
        if let Some(target) = &self.list_unsubscribe {
            out.push_str(&format!("List-Unsubscribe: {target}\r\n"));
            out.push_str("List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n");
        }
        out.push_str("MIME-Version: 1.0\r\n");

        let plain = format!(
            "Content-Type: text/plain; charset=\"utf-8\"\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n{}\r\n",
            quoted_printable(&self.body)
        );
        let text = match &self.html {
            None => plain,
            Some(html) => format!(
                "Content-Type: multipart/alternative; boundary=\"alt-{0}\"\r\n\r\n--alt-{0}\r\n{1}--alt-{0}\r\nContent-Type: text/html; charset=\"utf-8\"\r\nContent-Transfer-Encoding: base64\r\n\r\n{2}--alt-{0}--\r\n",
                "b7f2",
                plain,
                base64_lines(html.as_bytes())
            ),
        };
        if self.attachments.is_empty() {
            out.push_str(&text);
        } else {
            out.push_str("Content-Type: multipart/mixed; boundary=\"mix-91c4\"\r\n\r\n");
            out.push_str(&format!("--mix-91c4\r\n{text}"));
            for (name, mime, data) in &self.attachments {
                out.push_str(&format!(
                    "--mix-91c4\r\nContent-Type: {mime}; name={0}\r\nContent-Disposition: attachment; filename={0}\r\nContent-Transfer-Encoding: base64\r\n\r\n{1}",
                    quote(&encode_word(name)),
                    base64_lines(data)
                ));
            }
            out.push_str("--mix-91c4--\r\n");
        }
        out.into_bytes()
    }
}

// ---------------------------------------------------------------------------
// Server-side views of a stored message
// ---------------------------------------------------------------------------

/// A string as IMAP data: quoted when possible, else a literal.
pub(crate) fn imap_string(text: &str) -> Vec<u8> {
    if text.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        quote(text).into_bytes()
    } else {
        let mut out = format!("{{{}}}\r\n", text.len()).into_bytes();
        out.extend_from_slice(text.as_bytes());
        out
    }
}

fn nstring(text: Option<&str>) -> Vec<u8> {
    match text {
        Some(text) => imap_string(text),
        None => b"NIL".to_vec(),
    }
}

fn params(pairs: Vec<(&str, &str)>) -> Vec<u8> {
    if pairs.is_empty() {
        return b"NIL".to_vec();
    }
    let mut out = b"(".to_vec();
    for (i, (name, value)) in pairs.into_iter().enumerate() {
        if i > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(&imap_string(&name.to_ascii_uppercase()));
        out.push(b' ');
        out.extend_from_slice(&imap_string(value));
    }
    out.push(b')');
    out
}

fn structure_of(part: MessagePart<'_>, depth: usize, out: &mut Vec<u8>) {
    out.push(b'(');
    let content_type = part.content_type();
    if matches!(part.kind(), PartKind::Multipart) && depth < 16 {
        for child in part.children() {
            structure_of(child, depth + 1, out);
        }
        let subtype = content_type
            .and_then(|c| c.subtype())
            .unwrap_or("mixed")
            .to_ascii_uppercase();
        out.push(b' ');
        out.extend_from_slice(&imap_string(&subtype));
        out.push(b' ');
        out.extend_from_slice(&params(
            content_type
                .map(|c| c.attributes().collect())
                .unwrap_or_default(),
        ));
        out.extend_from_slice(b" NIL NIL)");
        return;
    }
    let kind = content_type
        .map_or("text", |c| c.ctype())
        .to_ascii_uppercase();
    let subtype = content_type
        .and_then(|c| c.subtype())
        .unwrap_or("plain")
        .to_ascii_uppercase();
    let body = part.raw_body();
    out.extend_from_slice(&imap_string(&kind));
    out.push(b' ');
    out.extend_from_slice(&imap_string(&subtype));
    out.push(b' ');
    out.extend_from_slice(&params(
        content_type
            .map(|c| c.attributes().collect())
            .unwrap_or_default(),
    ));
    out.push(b' ');
    out.extend_from_slice(&nstring(
        part.content_id()
            .map(|id| format!("<{}>", id.trim_matches(['<', '>'])))
            .as_deref(),
    ));
    out.extend_from_slice(b" NIL ");
    out.extend_from_slice(&imap_string(
        &part
            .content_transfer_encoding()
            .unwrap_or("7BIT")
            .to_ascii_uppercase(),
    ));
    out.extend_from_slice(format!(" {}", body.len()).as_bytes());
    if kind == "TEXT" {
        let lines = body.iter().filter(|b| **b == b'\n').count();
        out.extend_from_slice(format!(" {lines}").as_bytes());
    }
    // Extension data: MD5, disposition, language, location.
    out.extend_from_slice(b" NIL ");
    match part.content_disposition() {
        Some(disposition) => {
            out.push(b'(');
            out.extend_from_slice(&imap_string(&disposition.ctype().to_ascii_uppercase()));
            out.push(b' ');
            out.extend_from_slice(&params(disposition.attributes().collect()));
            out.push(b')');
        }
        None => out.extend_from_slice(b"NIL"),
    }
    out.extend_from_slice(b" NIL NIL)");
}

/// The `BODYSTRUCTURE` of a raw message.
pub(crate) fn body_structure(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    match MessageParser::new().parse(raw) {
        Some(message) => structure_of(message.root_part(), 0, &mut out),
        None => out.extend_from_slice(
            format!(
                "(\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" {} 0 NIL NIL NIL NIL)",
                raw.len()
            )
            .as_bytes(),
        ),
    }
    out
}

fn header_block_end(raw: &[u8]) -> usize {
    let mut i = 0;
    while i < raw.len() {
        let end = raw[i..]
            .iter()
            .position(|b| *b == b'\n')
            .map_or(raw.len(), |p| i + p + 1);
        let line = &raw[i..end];
        if line == b"\r\n" || line == b"\n" {
            return end;
        }
        i = end;
    }
    raw.len()
}

/// The header fields named in `names` (or all others when `not`), followed
/// by the blank line, as `BODY[HEADER.FIELDS (…)]` returns them.
fn header_fields(raw: &[u8], names: &[String], not: bool) -> Vec<u8> {
    let end = header_block_end(raw);
    let mut out = Vec::new();
    let mut keep = false;
    for line in raw[..end].split_inclusive(|b| *b == b'\n') {
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        if !matches!(line.first(), Some(b' ') | Some(b'\t')) {
            let name = line
                .iter()
                .position(|b| *b == b':')
                .map(|c| {
                    String::from_utf8_lossy(&line[..c])
                        .trim()
                        .to_ascii_uppercase()
                })
                .unwrap_or_default();
            keep = names.contains(&name) != not;
        }
        if keep {
            out.extend_from_slice(line);
        }
    }
    out.extend_from_slice(b"\r\n");
    out
}

/// The content of `BODY[section]`; `None` when the section does not exist.
pub(crate) fn section(raw: &[u8], spec: &str) -> Option<Vec<u8>> {
    let upper = spec.trim().to_ascii_uppercase();
    if upper.is_empty() {
        return Some(raw.to_vec());
    }
    if upper == "HEADER" {
        return Some(raw[..header_block_end(raw)].to_vec());
    }
    if upper == "TEXT" {
        return Some(raw[header_block_end(raw)..].to_vec());
    }
    for (prefix, not) in [("HEADER.FIELDS.NOT", true), ("HEADER.FIELDS", false)] {
        if let Some(rest) = upper.strip_prefix(prefix) {
            let names: Vec<String> = rest
                .trim()
                .trim_start_matches('(')
                .trim_end_matches(')')
                .split_whitespace()
                .map(str::to_owned)
                .collect();
            return Some(header_fields(raw, &names, not));
        }
    }
    // A part number: 1, 2.1, …
    let message = MessageParser::new().parse(raw)?;
    let mut part = message.root_part();
    let mut first = true;
    for step in upper.split('.') {
        let n: usize = step.parse().ok()?;
        if matches!(part.kind(), PartKind::Multipart) {
            part = part.children().nth(n.checked_sub(1)?)?;
        } else if !(first && n == 1) {
            return None;
        }
        first = false;
    }
    if matches!(part.kind(), PartKind::Multipart) {
        return None;
    }
    Some(part.raw_body().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{Parser, parse_body_structure};

    #[test]
    fn built_mail_has_the_structure_the_client_expects() {
        let mail = MockMail::new(
            ("Élodie Marchand", "elodie@example.net"),
            "ada@example.com",
            "Café menu — spring",
            "Bonjour,\n\nvoilà the menu = attached.\n",
        )
        .with_html("<p>Bonjour, <b>voilà</b></p>")
        .with_attachment("menu é.pdf", "application/pdf", &[7u8; 300]);
        let raw = mail.to_rfc822();
        let structure = body_structure(&raw);
        let value = Parser::new(&structure).next().unwrap().unwrap();
        let root = parse_body_structure(value.list().unwrap(), "", 0).unwrap();
        let leaves = root.leaves();
        assert_eq!(
            leaves
                .iter()
                .map(|l| (l.section.as_str(), l.mime.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("1.1", "text/plain"),
                ("1.2", "text/html"),
                ("2", "application/pdf")
            ]
        );
        assert_eq!(leaves[2].filename(), Some("menu é.pdf"));
        assert_eq!(leaves[2].disposition.as_deref(), Some("attachment"));

        let plain = section(&raw, "1.1").unwrap();
        assert_eq!(
            crate::mime::decode_text(
                &plain,
                &leaves[0].encoding,
                leaves[0].param("charset"),
                false
            ),
            "Bonjour,\n\nvoilà the menu = attached.\n"
        );
        let html = section(&raw, "1.2").unwrap();
        assert_eq!(
            crate::mime::decode_text(&html, &leaves[1].encoding, None, false),
            "<p>Bonjour, <b>voilà</b></p>"
        );
        let pdf = section(&raw, "2").unwrap();
        assert_eq!(
            crate::mime::decode_transfer(&pdf, &leaves[2].encoding, false),
            vec![7u8; 300]
        );
        assert_eq!(leaves[2].size, pdf.len() as u64);
        assert!(section(&raw, "3").is_none());
        assert!(
            section(&raw, "1").is_none(),
            "a multipart has no content of its own"
        );

        let fields = section(&raw, "HEADER.FIELDS (SUBJECT MESSAGE-ID)").unwrap();
        let parsed = crate::mime::parse_headers(&fields);
        assert_eq!(parsed.subject, "Café menu — spring");
        assert_eq!(parsed.message_id.as_deref(), Some(mail.message_id.as_str()));
        assert!(parsed.from.email.is_empty(), "only the requested fields");
        let all = crate::mime::parse_headers(&section(&raw, "HEADER").unwrap());
        assert_eq!(all.from.name.as_deref(), Some("Élodie Marchand"));
        assert_eq!(
            all.date,
            Some(rumomail_core::Timestamp::from_secs(mail.date))
        );
    }

    #[test]
    fn a_single_part_message_is_section_one() {
        let raw = MockMail::new(("A", "a@example.com"), "b@example.com", "s", "hello").to_rfc822();
        assert_eq!(section(&raw, "1").unwrap(), b"hello\r\n");
        assert!(section(&raw, "2").is_none());
        let text = section(&raw, "TEXT").unwrap();
        assert_eq!(text, b"hello\r\n");
        let reply = MockMail::new(("B", "b@example.com"), "a@example.com", "Re: s", "ok").reply_to(
            &MockMail::new(("A", "a@example.com"), "b@example.com", "s", "hello"),
        );
        let fields = crate::mime::parse_headers(&reply.to_rfc822());
        assert_eq!(fields.references.len(), 1);
        assert_eq!(fields.in_reply_to, fields.references.first().cloned());
    }
}
