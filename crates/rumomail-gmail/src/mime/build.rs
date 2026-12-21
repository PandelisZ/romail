//! Building RFC 5322 messages from drafts for `messages.send` and the
//! Drafts API.

use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address as BuilderAddress;
use rumomail_core::{Address, Draft, Error, Result, Timestamp};

/// Gmail rejects messages above 25 MB (after encoding).
pub const MAX_MESSAGE_BYTES: u64 = 25 * 1024 * 1024;

/// Remove anything that could break out of a header line.
fn header_safe(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// An addr-spec we are willing to put on the wire: `local@domain` without
/// whitespace, control characters or header syntax.
pub fn is_valid_email(email: &str) -> bool {
    let email = email.trim();
    let mut parts = email.split('@');
    let shape_ok = matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(local), Some(domain), None) if !local.is_empty() && !domain.is_empty()
    );
    shape_ok
        && !email.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '<' | '>' | ',' | ';' | '"' | '(' | ')' | '\\')
        })
}

fn builder_address(address: &Address) -> Result<BuilderAddress<'static>> {
    if !is_valid_email(&address.email) {
        return Err(Error::Invalid(format!(
            "\"{}\" is not a valid e-mail address",
            header_safe(&address.email)
        )));
    }
    let name = address
        .name
        .as_deref()
        .map(header_safe)
        .filter(|n| !n.is_empty());
    Ok(BuilderAddress::new_address(
        name,
        address.email.trim().to_owned(),
    ))
}

fn builder_list(list: &[Address]) -> Result<BuilderAddress<'static>> {
    Ok(BuilderAddress::new_list(
        list.iter()
            .map(builder_address)
            .collect::<Result<Vec<_>>>()?,
    ))
}

fn strip_brackets(id: &str) -> String {
    header_safe(id)
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_owned()
}

/// The size the message will roughly have on the wire (base64 grows
/// attachments by 4/3), for the 25 MB check before anything is read.
pub fn estimated_encoded_size(draft: &Draft) -> u64 {
    let attachments: u64 = draft
        .attachments
        .iter()
        .map(|a| a.size.div_ceil(3) * 4 + a.size / 57 * 2 + 512)
        .sum();
    attachments + draft.full_text().len() as u64 * 2 + 4096
}

/// A fresh `Message-ID` value (without angle brackets) for mail sent by
/// `from`.
pub fn new_message_id(from: &Address) -> String {
    format!(
        "{}@{}",
        uuid::Uuid::new_v4().simple(),
        message_id_domain(from)
    )
}

/// A fresh `Message-ID` value for the *uploads* of one draft written by
/// `from` (`Draft::upload_message_id`): unique per draft, the same for
/// every version of it, and never an id a message is sent under.
pub fn new_upload_message_id(from: &Address) -> String {
    format!(
        "draft-{}@{}",
        uuid::Uuid::new_v4().simple(),
        message_id_domain(from)
    )
}

/// The right-hand side of ids generated for `from`: the sender's domain
/// when it is a plain host name.
fn message_id_domain(from: &Address) -> &str {
    from.email
        .rsplit('@')
        .next()
        .filter(|d| {
            !d.is_empty()
                && d.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        })
        .unwrap_or("rumomail.invalid")
}

/// `id` if it can stand in a `Message-ID` header as is.
fn valid_message_id(id: &str) -> Option<&str> {
    let id = id.trim().trim_start_matches('<').trim_end_matches('>');
    let ok = id.len() <= 200
        && id.split('@').count() == 2
        && id.split('@').all(|part| !part.is_empty())
        && id
            .chars()
            .all(|c| c.is_ascii_graphic() && !matches!(c, '<' | '>' | '"' | ',' | '\\'));
    ok.then_some(id)
}

/// The HTML alternative of a formatted draft: `richtext::draft_html` over the
/// sanitised document, wrapped in a minimal body. `None` for plain drafts.
pub fn html_alternative(draft: &Draft) -> Option<String> {
    let rich = draft.rich.as_ref().filter(|r| !r.is_plain())?;
    let mut clean = draft.clone();
    clean.rich = Some(rich.sanitized());
    let inner = rumomail_core::richtext::draft_html(&clean)?;
    Some(format!("<!DOCTYPE html><html><body>{inner}</body></html>"))
}

/// Build the message for `draft`, sent by `from`.
///
/// The `Message-ID` is `draft.send_message_id` when set (so every attempt
/// to send one draft produces the same message) and a new one otherwise.
///
/// Attachment files are read from disk here; an unreadable file is
/// `Error::Invalid` with a user-presentable message. Header values are
/// stripped of control characters, so nothing a user (or an AI draft) puts
/// in a subject or name can inject extra headers.
pub fn build_rfc822(draft: &Draft, from: &Address) -> Result<Vec<u8>> {
    let message_id = draft
        .send_message_id
        .as_deref()
        .and_then(valid_message_id)
        .map(str::to_owned)
        .unwrap_or_else(|| new_message_id(from));
    let mut builder = MessageBuilder::new()
        .from(builder_address(from)?)
        .subject(header_safe(&draft.subject))
        .date(Timestamp::now().as_secs())
        .message_id(message_id);
    if let Some(reply_to) = draft
        .reply_to
        .as_ref()
        .filter(|a| !a.email.trim().is_empty())
    {
        builder = builder.reply_to(builder_address(reply_to)?);
    }
    if !draft.to.is_empty() {
        builder = builder.to(builder_list(&draft.to)?);
    }
    if !draft.cc.is_empty() {
        builder = builder.cc(builder_list(&draft.cc)?);
    }
    if !draft.bcc.is_empty() {
        builder = builder.bcc(builder_list(&draft.bcc)?);
    }
    if let Some(in_reply_to) = draft
        .in_reply_to
        .as_deref()
        .map(strip_brackets)
        .filter(|s| !s.is_empty())
    {
        builder = builder.in_reply_to(in_reply_to);
    }
    let references: Vec<String> = draft
        .references
        .iter()
        .map(|r| strip_brackets(r))
        .filter(|r| !r.is_empty())
        .collect();
    if !references.is_empty() {
        builder = builder.references(references);
    }
    // Wire format wants CRLF; the composer works with LF.
    let text = draft
        .full_text()
        .replace("\r\n", "\n")
        .replace('\n', "\r\n");
    builder = builder.text_body(text);
    // A formatted draft also carries an HTML alternative; mail-builder then
    // writes `multipart/alternative` (text first, HTML second). The HTML is
    // generated from the structured document after `RichText::sanitized`,
    // never taken from anywhere as markup: allow-listed tags, escaped text,
    // safe links only. Unformatted drafts stay `text/plain` exactly as before.
    if let Some(html) = html_alternative(draft) {
        builder = builder.html_body(html);
    }
    for attachment in &draft.attachments {
        let bytes = std::fs::read(&attachment.path).map_err(|e| {
            Error::Invalid(format!(
                "cannot read attachment \"{}\": {}",
                header_safe(&attachment.filename),
                e.kind()
            ))
        })?;
        let mime = header_safe(&attachment.mime_type);
        let mime = if mime.contains('/') && !mime.contains(' ') {
            mime
        } else {
            "application/octet-stream".to_owned()
        };
        let filename = match header_safe(&attachment.filename) {
            name if name.is_empty() => "attachment".to_owned(),
            name => name,
        };
        builder = builder.attachment(mime, filename, bytes);
    }
    let bytes = builder
        .write_to_vec()
        .map_err(|e| Error::Internal(format!("cannot serialise message: {e}")))?;
    if bytes.len() as u64 > MAX_MESSAGE_BYTES {
        return Err(Error::Invalid(
            "the message is larger than Gmail's 25 MB limit".into(),
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mime::parse::parse_rfc822;
    use rumomail_core::{AccountId, DraftAttachment, DraftId, ThreadId};

    fn draft() -> Draft {
        let mut d = Draft::new(DraftId::new("local:1"), AccountId(1));
        d.to = vec![
            Address::new("Bob Ünïcode", "bob@example.com"),
            Address::bare("carol@example.com"),
        ];
        d.cc = vec![Address::new("Smith, Dan", "dan@example.com")];
        d.bcc = vec![Address::bare("secret@example.com")];
        d.subject = "Résumé for the 火 team".into();
        d.body = "Hello Bob,\n\nSee attached — thanks!\n".into();
        d
    }

    #[test]
    fn round_trips_through_the_parser() {
        let mut d = draft();
        d.thread_id = Some(ThreadId::new("t1"));
        d.in_reply_to = Some("<orig@mail.example.com>".into());
        d.references = vec![
            "<root@mail.example.com>".into(),
            "orig@mail.example.com".into(),
        ];
        d.quoted = Some("> earlier text".into());
        let from = Address::new("Ada Lovelace", "ada@example.org");
        let raw = build_rfc822(&d, &from).unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("MIME-Version: 1.0"));
        assert!(text.contains("\r\n"), "wire format uses CRLF");
        // Non-ASCII header text is RFC 2047 encoded, never raw 8-bit.
        let header_block = text.split("\r\n\r\n").next().unwrap();
        assert!(header_block.is_ascii(), "{header_block}");

        let parsed = parse_rfc822(&raw).unwrap();
        assert_eq!(parsed.fields.from, from);
        assert_eq!(parsed.fields.to, d.to);
        assert_eq!(parsed.fields.cc, d.cc);
        assert_eq!(parsed.fields.bcc, d.bcc);
        assert_eq!(parsed.fields.subject, d.subject);
        assert_eq!(
            parsed.fields.in_reply_to.as_deref(),
            Some("<orig@mail.example.com>")
        );
        assert_eq!(
            parsed.fields.references,
            vec!["<root@mail.example.com>", "<orig@mail.example.com>"]
        );
        let id = parsed.fields.message_id.unwrap();
        assert!(id.starts_with('<') && id.ends_with("@example.org>"), "{id}");
        assert!(parsed.fields.date.is_some());
        assert_eq!(
            parsed.body.plain.as_deref().map(str::trim_end),
            Some("Hello Bob,\n\nSee attached — thanks!\n\n> earlier text")
        );
        assert!(parsed.attachments.is_empty());
    }

    #[test]
    fn attachments_are_embedded_intact() {
        let dir = tempfile::tempdir().unwrap();
        let bin: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
        let bin_path = dir.path().join("data.bin");
        std::fs::write(&bin_path, &bin).unwrap();
        let txt_path = dir.path().join("notes.txt");
        std::fs::write(&txt_path, "plain notes\n").unwrap();
        let mut d = draft();
        d.attachments = vec![
            DraftAttachment {
                path: bin_path,
                filename: "dätä report.bin".into(),
                mime_type: "application/octet-stream".into(),
                size: bin.len() as u64,
            },
            DraftAttachment {
                path: txt_path,
                filename: "notes.txt".into(),
                mime_type: "text/plain".into(),
                size: 12,
            },
        ];
        let raw = build_rfc822(&d, &Address::bare("ada@example.org")).unwrap();
        assert!(estimated_encoded_size(&d) >= raw.len() as u64 * 9 / 10);
        let parsed = parse_rfc822(&raw).unwrap();
        assert_eq!(
            parsed.body.plain.as_deref().map(str::trim_end),
            Some("Hello Bob,\n\nSee attached — thanks!")
        );
        assert_eq!(parsed.attachments.len(), 2);
        assert_eq!(parsed.attachments[0].meta.filename, "dätä report.bin");
        assert_eq!(parsed.attachments[0].data, bin);
        assert!(!parsed.attachments[0].meta.inline);
        assert_eq!(parsed.attachments[1].meta.filename, "notes.txt");
        assert_eq!(parsed.attachments[1].data, b"plain notes\n");
    }

    #[test]
    fn the_send_marker_fixes_the_message_id() {
        let from = Address::new("Alex", "alex@example.com");
        let message_id = |d: &Draft| {
            parse_rfc822(&build_rfc822(d, &from).unwrap())
                .unwrap()
                .fields
                .message_id
                .unwrap()
        };
        let mut d = draft();
        // Without a marker every build is a new message.
        assert_ne!(message_id(&d), message_id(&d));
        d.send_message_id = Some(new_message_id(&from));
        let expected = format!("<{}>", d.send_message_id.as_deref().unwrap());
        assert!(expected.ends_with("@example.com>"));
        assert_eq!(message_id(&d), expected);
        assert_eq!(message_id(&d), expected);
        // Brackets are tolerated; anything that is not a plain id is not
        // put on the wire.
        d.send_message_id = Some("<abc@example.com>".into());
        assert_eq!(message_id(&d), "<abc@example.com>");
        for bad in [
            "",
            "no-at-sign",
            "a@b@c",
            "a b@c",
            "x@y>\r\nBcc: evil@example.com",
            "@x",
            "x@",
        ] {
            d.send_message_id = Some(bad.into());
            let raw = build_rfc822(&d, &from).unwrap();
            let id = parse_rfc822(&raw).unwrap().fields.message_id.unwrap();
            assert!(
                id.ends_with("@example.com>") && id.len() > 40,
                "{bad:?} -> {id}"
            );
            assert!(!String::from_utf8_lossy(&raw).contains("Bcc: evil"));
        }
    }

    #[test]
    fn header_injection_is_neutralised() {
        let mut d = draft();
        d.subject = "Hi\r\nBcc: attacker@evil.example\r\n\r\nbody".into();
        d.to = vec![Address::new("Bob\r\nX-Injected: 1", "bob@example.com")];
        let raw = build_rfc822(&d, &Address::bare("ada@example.org")).unwrap();
        let parsed = parse_rfc822(&raw).unwrap();
        assert_eq!(parsed.fields.bcc, d.bcc, "no extra Bcc was smuggled in");
        assert_eq!(parsed.fields.to.len(), 1);
        let text = String::from_utf8_lossy(&raw);
        let headers = text.split("\r\n\r\n").next().unwrap();
        assert!(!headers.lines().any(|l| l.starts_with("X-Injected")));
        assert!(parsed.fields.subject.starts_with("Hi Bcc: attacker"));
    }

    #[test]
    fn invalid_recipients_and_missing_files_are_reported() {
        let mut d = draft();
        d.to = vec![Address::bare("not an address")];
        let err = build_rfc822(&d, &Address::bare("ada@example.org")).unwrap_err();
        assert!(
            matches!(err, Error::Invalid(ref m) if m.contains("not a valid e-mail")),
            "{err}"
        );

        let mut d = draft();
        d.to = vec![Address::bare("x@example.com>\r\nBcc: e@evil.example")];
        assert!(build_rfc822(&d, &Address::bare("ada@example.org")).is_err());

        let mut d = draft();
        d.attachments = vec![DraftAttachment {
            path: "/nonexistent/rumomail/file.pdf".into(),
            filename: "file.pdf".into(),
            mime_type: "application/pdf".into(),
            size: 1,
        }];
        let err = build_rfc822(&d, &Address::bare("ada@example.org")).unwrap_err();
        assert!(
            matches!(err, Error::Invalid(ref m) if m.contains("file.pdf")),
            "{err}"
        );
    }
}
