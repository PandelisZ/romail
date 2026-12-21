//! **(R11)** A message attached as `message/rfc822` (a forward "as
//! attachment"), read in place under its chip.
//!
//! Its chip is already named after the inner Subject by the parsers. On
//! request (Enter or a click on the chip, or the chip's "Read here"
//! button) the attachment is fetched like any other, parsed with the same
//! RFC 5322 parser the demo and IMAP paths use, and rendered by the same
//! sanitising renderer (`MailService::render_body_with`): nothing in it is
//! more trusted than the outer message. **Depth limit:** a message nested
//! inside the nested one is listed by name only, never opened in place,
//! and a long body is cut at [`MAX_NESTED_BLOCKS`] blocks (open the file
//! for the rest). Bytes are capped at [`MAX_NESTED_BYTES`].

use super::body::PreparedBody;
use crate::format;
use gpui::SharedString;
use rumomail_core::service::MailService;
use rumomail_core::{
    AccountId, CancelToken, Error, MessageBody, MessageId, RenderOptions, RenderedBody, Result,
};
use std::path::PathBuf;

/// Largest attached message read in place.
pub const MAX_NESTED_BYTES: u64 = 10 * 1024 * 1024;
/// Blocks of a nested body drawn in place.
pub const MAX_NESTED_BLOCKS: usize = 400;

/// Whether an attachment is a message that can be read in place.
pub fn is_message(mime: &str) -> bool {
    mime.trim().eq_ignore_ascii_case("message/rfc822")
}

/// A nested message, ready to draw.
#[derive(Clone, Debug, PartialEq)]
pub struct NestedMessage {
    pub from: SharedString,
    pub to: SharedString,
    pub subject: SharedString,
    pub date: SharedString,
    pub body: PreparedBody,
    /// The body was cut at [`MAX_NESTED_BLOCKS`].
    pub truncated: bool,
    /// Names of its own attachments (listed, not opened: depth limit).
    pub attachments: Vec<SharedString>,
}

/// What the reader knows about one attached message.
#[derive(Clone, Debug)]
pub enum NestedState {
    Loading,
    Ready(std::sync::Arc<NestedMessage>),
    Failed(SharedString),
}

/// Parse and render attached message bytes. `render` is the service's
/// display renderer (sanitising).
pub fn from_bytes(
    bytes: &[u8],
    render: impl FnOnce(&MessageBody) -> RenderedBody,
) -> Result<NestedMessage> {
    if bytes.len() as u64 > MAX_NESTED_BYTES {
        return Err(Error::invalid(
            "the attached message is too large to show here",
        ));
    }
    let parsed = rumomail_gmail::mime::parse_rfc822(bytes)?;
    let fields = &parsed.fields;
    let mut rendered = render(&parsed.body);
    let truncated = rendered.blocks.len() > MAX_NESTED_BLOCKS;
    rendered.blocks.truncate(MAX_NESTED_BLOCKS);
    let address = |a: &rumomail_core::Address| -> String {
        match a.name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => format!("{name} <{}>", a.email),
            _ => a.email.clone(),
        }
    };
    let to = fields
        .to
        .iter()
        .chain(&fields.cc)
        .map(address)
        .collect::<Vec<_>>()
        .join(", ");
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok(NestedMessage {
        from: one_line(&address(&fields.from)).into(),
        to: one_line(&to).into(),
        subject: if fields.subject.trim().is_empty() {
            "(no subject)".into()
        } else {
            one_line(&fields.subject).into()
        },
        date: fields
            .date
            .map(format::full_date)
            .unwrap_or_default()
            .into(),
        body: PreparedBody::new(&rendered),
        truncated,
        attachments: parsed
            .attachments
            .iter()
            .filter(|a| !a.meta.inline)
            .map(|a| SharedString::from(one_line(&a.meta.filename)))
            .collect(),
    })
}

/// Fetch, parse and render an attached message. Blocking: background
/// executor only.
pub fn load(
    service: &dyn MailService,
    account: AccountId,
    message: &MessageId,
    part_id: &str,
    options: &RenderOptions,
    cancel: &CancelToken,
) -> Result<NestedMessage> {
    load_with(
        || service.fetch_attachment(account, message, part_id, cancel),
        |body| service.render_body_with(body, options),
    )
}

/// [`load`] with the download and the renderer as functions.
pub fn load_with(
    fetch: impl FnOnce() -> Result<PathBuf>,
    render: impl FnOnce(&MessageBody) -> RenderedBody,
) -> Result<NestedMessage> {
    let path = fetch()?;
    let length = std::fs::metadata(&path).map_err(Error::from)?.len();
    if length > MAX_NESTED_BYTES {
        return Err(Error::invalid(
            "the attached message is too large to show here",
        ));
    }
    let bytes = std::fs::read(&path).map_err(Error::from)?;
    from_bytes(&bytes, render)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(body: &MessageBody) -> RenderedBody {
        rumomail_gmail::mime::render_body_with(body, &RenderOptions::default())
    }

    #[test]
    fn an_attached_message_is_parsed_and_sanitised_like_any_other() {
        let raw = "From: Vendor Sales <sales@vendor.example>\r\nTo: Jonas <jonas@x.example>\r\n\
                   Subject: Revised\r\n offer\r\nDate: Mon, 14 Dec 2026 10:00:00 +0000\r\n\
                   Content-Type: text/html; charset=utf-8\r\n\r\n\
                   <p>Price below.</p><script>alert(1)</script>\
                   <a href=\"javascript:alert(2)\">Click</a><img src=\"https://t.example/p.gif\">";
        let nested = from_bytes(raw.as_bytes(), render).unwrap();
        assert_eq!(nested.subject.as_ref(), "Revised offer");
        assert_eq!(nested.from.as_ref(), "Vendor Sales <sales@vendor.example>");
        assert_eq!(nested.to.as_ref(), "Jonas <jonas@x.example>");
        assert!(!nested.date.is_empty());
        let text = nested.body.to_plain_text();
        assert!(text.contains("Price below."), "{text}");
        assert!(!text.contains("alert"), "{text}");
        assert!(nested.body.links.is_empty(), "no unsafe link survives");
        assert!(!nested.truncated);
    }

    #[test]
    fn depth_and_size_are_limited() {
        // A message inside the attached one is listed by name only.
        let inner = "From: a@x.example\r\nSubject: Deepest\r\n\r\nhi\r\n";
        let raw = format!(
            "From: b@x.example\r\nSubject: Middle\r\nContent-Type: multipart/mixed; boundary=B\r\n\r\n\
             --B\r\nContent-Type: text/plain\r\n\r\nmiddle text\r\n\
             --B\r\nContent-Type: message/rfc822\r\n\r\n{inner}\r\n--B--\r\n"
        );
        let nested = from_bytes(raw.as_bytes(), render).unwrap();
        assert_eq!(nested.attachments, vec![SharedString::from("Deepest.eml")]);
        assert!(nested.body.to_plain_text().contains("middle text"));
        assert!(!nested.body.to_plain_text().contains("hi"));

        // A long body is cut.
        let long: String = (0..MAX_NESTED_BLOCKS + 50)
            .map(|n| format!("Paragraph {n}.\n\n"))
            .collect();
        let raw = format!("From: c@x.example\r\nSubject: Long\r\n\r\n{long}");
        let nested = from_bytes(raw.as_bytes(), render).unwrap();
        assert!(nested.truncated);
        assert!(nested.body.blocks.len() <= MAX_NESTED_BLOCKS);

        // Too many bytes: refused before parsing.
        let huge = vec![b'a'; MAX_NESTED_BYTES as usize + 1];
        assert!(from_bytes(&huge, render).is_err());
        // Garbage still parses to something harmless or fails cleanly.
        let _ = from_bytes(&[0xFF, 0x00, 0x13], render);
    }
}
