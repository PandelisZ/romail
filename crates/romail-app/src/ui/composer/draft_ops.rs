//! Pure composer logic: attachments, signatures, validation. No GPUI here,
//! so all of it is unit-tested directly.

use crate::ui::text_input::rich::{Content, LineKind, StyleRuns};
use romail_core::{Address, ComposeMode, Draft, DraftAttachment};
use std::path::Path;

/// Gmail refuses messages over 25 MB (after encoding; attachments grow by a
/// third in base64, so the raw budget is lower).
pub const MAX_MESSAGE_BYTES: u64 = 25 * 1024 * 1024;
/// Raw attachment bytes that still fit once base64-encoded.
pub const MAX_ATTACHMENT_BYTES: u64 = MAX_MESSAGE_BYTES / 4 * 3 - 256 * 1024;

/// Window title for a compose mode.
pub fn title_for(mode: ComposeMode) -> &'static str {
    match mode {
        ComposeMode::New => "New message",
        ComposeMode::Reply => "Reply",
        ComposeMode::ReplyAll => "Reply all",
        ComposeMode::Forward => "Forward",
    }
}

/// MIME type from a file name. Unknown extensions are sent as a generic
/// binary, which every mail client offers as a download.
pub fn guess_mime(filename: &str) -> &'static str {
    let extension = filename
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default();
    match extension.as_str() {
        "txt" | "log" | "md" => "text/plain",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "ics" => "text/calendar",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "key" => "application/vnd.apple.keynote",
        "pages" => "application/vnd.apple.pages",
        "numbers" => "application/vnd.apple.numbers",
        _ => "application/octet-stream",
    }
}

/// Describe a file as an attachment. Blocking (one `stat`): call on the
/// background executor. Folders and unreadable files are refused with a
/// message that can be shown as is.
pub fn attachment_from_path(path: &Path) -> Result<DraftAttachment, String> {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let metadata =
        std::fs::metadata(path).map_err(|error| format!("\"{name}\" cannot be read: {error}"))?;
    if metadata.is_dir() {
        return Err(format!(
            "\"{name}\" is a folder. Compress it first to attach it."
        ));
    }
    Ok(DraftAttachment {
        path: path.to_path_buf(),
        mime_type: guess_mime(&name).to_owned(),
        filename: name,
        size: metadata.len(),
    })
}

pub fn total_attachment_bytes(attachments: &[DraftAttachment]) -> u64 {
    attachments.iter().map(|a| a.size).sum()
}

/// Add `new` to `existing`, skipping files already attached (same path).
/// Returns how many were added.
pub fn merge_attachments(existing: &mut Vec<DraftAttachment>, new: Vec<DraftAttachment>) -> usize {
    let mut added = 0;
    for attachment in new {
        if !existing.iter().any(|a| a.path == attachment.path) {
            existing.push(attachment);
            added += 1;
        }
    }
    added
}

/// The body with the account signature exchanged, for when the From account
/// changes. The signature is the trailing block `service.new_draft` appended
/// (`"\n\n<signature>"`); text the user wrote above it is kept. If the old
/// signature is no longer at the end (the user edited it), the new one is
/// appended instead of guessing.
pub fn swap_signature(body: &str, old: &str, new: &str) -> String {
    let old = old.trim_end();
    let new = new.trim_end();
    let trimmed = body.trim_end();
    let base = if !old.is_empty() && trimmed.ends_with(old) {
        trimmed[..trimmed.len() - old.len()].trim_end()
    } else {
        trimmed
    };
    match (base.is_empty(), new.is_empty()) {
        (true, true) => String::new(),
        (true, false) => format!("\n\n{new}"),
        (false, true) => base.to_owned(),
        (false, false) => format!("{base}\n\n{new}"),
    }
}

/// Split typed recipient text into addresses and the pieces that are not
/// addresses. Separators are `,`, `;` and line breaks.
pub fn parse_recipients(text: &str) -> (Vec<Address>, Vec<String>) {
    let normalized = text.replace([';', '\n'], ",");
    Address::parse_list(&normalized)
}

/// What stops this draft from being sent, as a sentence for the user.
pub fn validate_for_send(draft: &Draft) -> Result<(), String> {
    if !draft.has_recipients() {
        return Err("Add at least one recipient.".to_owned());
    }
    let total = total_attachment_bytes(&draft.attachments);
    if total > MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "The attachments are {} in total; Gmail accepts about {}.",
            crate::format::file_size(total),
            crate::format::file_size(MAX_ATTACHMENT_BYTES)
        ));
    }
    Ok(())
}

/// Whether two drafts hold the same content (ids and timestamps aside).
pub fn same_content(a: &Draft, b: &Draft) -> bool {
    a.account_id == b.account_id
        && a.to == b.to
        && a.cc == b.cc
        && a.bcc == b.bcc
        && a.subject == b.subject
        && a.body == b.body
        // Formatting is content: making a word bold is an edit to save.
        && a.rich == b.rich
        && a.quoted == b.quoted
        && a.attachments == b.attachments
}

/// Move the quoted original into the editable body (so it can be trimmed or
/// answered inline).
pub fn inline_quote(body: &str, quoted: &str) -> String {
    let body = body.trim_end();
    if body.is_empty() {
        format!("\n\n{quoted}")
    } else {
        format!("{body}\n\n{quoted}")
    }
}

/// The quoted original as editor content, to be inserted on a line of its
/// own below what was written: every `> ` line becomes a quote line without
/// its marker (deeper levels keep theirs as text), everything else (the
/// "On … wrote:" line, a forward's header block) stays a paragraph. The
/// content starts with the line break that ends the line above, and with a
/// blank line when the quote opens with such a paragraph.
pub fn quote_content(quoted: &str) -> Content {
    let mut content = Content::plain("");
    let mut text = String::new();
    let quoted = quoted.replace("\r\n", "\n");
    if !quoted.starts_with('>') {
        text.push('\n');
        content.lines.push(LineKind::Paragraph);
    }
    for line in quoted.split('\n') {
        text.push('\n');
        let (kind, body) = match line.strip_prefix("> ") {
            Some(body) => (LineKind::Quote, body),
            None if line == ">" => (LineKind::Quote, ""),
            None => (LineKind::Paragraph, line),
        };
        content.lines.push(kind);
        text.push_str(body);
    }
    content.styles = StyleRuns::plain(text.len());
    content.text = text;
    content
}

/// The first `max_lines` lines of the quoted text and how many were left out.
pub fn quote_preview(quoted: &str, max_lines: usize) -> (String, usize) {
    let lines: Vec<&str> = quoted.lines().collect();
    let shown = lines.len().min(max_lines);
    (lines[..shown].join("\n"), lines.len() - shown)
}

#[cfg(test)]
mod tests {
    use super::*;
    use romail_core::{AccountId, DraftId};

    #[test]
    fn the_quote_becomes_quote_lines_with_the_same_plain_text() {
        use crate::ui::text_input::rich::to_document;
        let quoted = "On Mon, Ada wrote:\n> first\n>\n> > older\n> last";
        let content = quote_content(quoted);
        assert_eq!(
            content.text,
            "\n\nOn Mon, Ada wrote:\nfirst\n\n> older\nlast"
        );
        assert_eq!(
            content.lines,
            vec![
                LineKind::Paragraph,
                LineKind::Paragraph,
                LineKind::Paragraph,
                LineKind::Quote,
                LineKind::Quote,
                LineKind::Quote,
                LineKind::Quote,
            ]
        );
        assert_eq!(content.styles.len(), content.text.len());
        // Below a line of text it reads like the plain quote did, with the
        // quote set off as a block.
        let text = format!("Thanks{}", content.text);
        let document = to_document(&text, &StyleRuns::plain(text.len()), &content.lines);
        assert_eq!(
            document.to_plain(),
            "Thanks\n\nOn Mon, Ada wrote:\n\n> first\n> \n> > older\n> last"
        );
        // A quote that starts with quoted lines needs no blank line.
        let bare = quote_content("> a\n> b");
        assert_eq!(bare.text, "\na\nb");
        assert_eq!(
            to_document("\na\nb", &bare.styles, &bare.lines).to_plain(),
            "\n\n> a\n> b"
        );
        assert_eq!(
            document.to_html(),
            "<p>Thanks</p><p>On Mon, Ada wrote:</p>\
             <blockquote><p>first</p><p></p><p>&gt; older</p><p>last</p></blockquote>"
        );
    }

    #[test]
    fn formatting_counts_as_content() {
        use romail_core::richtext::RichText;
        use romail_core::{BodyBlock, TextSpan};
        let mut plain = Draft::new(DraftId::new("local:1"), AccountId(1));
        plain.body = "hello".into();
        let mut bold = plain.clone();
        bold.set_rich(RichText {
            blocks: vec![BodyBlock::Paragraph {
                spans: vec![TextSpan {
                    text: "hello".into(),
                    bold: true,
                    ..TextSpan::default()
                }],
            }],
        });
        assert_eq!(plain.body, bold.body);
        assert!(!same_content(&plain, &bold));
        assert!(same_content(&bold, &bold.clone()));
    }

    #[test]
    fn mime_types_follow_the_extension() {
        assert_eq!(guess_mime("Report.PDF"), "application/pdf");
        assert_eq!(guess_mime("photo.jpeg"), "image/jpeg");
        assert_eq!(guess_mime("archive.tar.gz"), "application/gzip");
        assert_eq!(guess_mime("README"), "application/octet-stream");
        assert_eq!(guess_mime("weird.xyz"), "application/octet-stream");
    }

    #[test]
    fn attachments_are_described_and_folders_refused() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("notes.txt");
        std::fs::write(&file, b"hello world").unwrap();
        let attachment = attachment_from_path(&file).unwrap();
        assert_eq!(attachment.filename, "notes.txt");
        assert_eq!(attachment.mime_type, "text/plain");
        assert_eq!(attachment.size, 11);

        let error = attachment_from_path(dir.path()).unwrap_err();
        assert!(error.contains("folder"), "{error}");
        let error = attachment_from_path(&dir.path().join("missing.bin")).unwrap_err();
        assert!(error.contains("missing.bin"), "{error}");

        let mut list = vec![attachment.clone()];
        assert_eq!(merge_attachments(&mut list, vec![attachment]), 0);
        assert_eq!(list.len(), 1);
    }

    #[test]
    fn signatures_are_swapped_only_at_the_end() {
        assert_eq!(swap_signature("\n\nAda", "Ada", "Grace"), "\n\nGrace");
        assert_eq!(
            swap_signature("Hi there\n\nAda", "Ada", "Grace"),
            "Hi there\n\nGrace"
        );
        assert_eq!(swap_signature("Hi there\n\nAda", "Ada", ""), "Hi there");
        assert_eq!(swap_signature("Hi there", "", "Grace"), "Hi there\n\nGrace");
        // The user changed the signature: keep their text, append the new one.
        assert_eq!(
            swap_signature("Hi\n\nAda L.", "Ada", "Grace"),
            "Hi\n\nAda L.\n\nGrace"
        );
        assert_eq!(swap_signature("", "", ""), "");
    }

    #[test]
    fn recipients_split_on_commas_semicolons_and_lines() {
        let (ok, bad) = parse_recipients("a@x.org; Bob <b@x.org>\nnot-an-address, c@x.org");
        let emails: Vec<&str> = ok.iter().map(|a| a.email.as_str()).collect();
        assert_eq!(emails, ["a@x.org", "b@x.org", "c@x.org"]);
        assert_eq!(bad, ["not-an-address"]);
        assert_eq!(ok[1].name.as_deref(), Some("Bob"));
    }

    #[test]
    fn sending_needs_a_recipient_and_a_message_gmail_accepts() {
        let mut draft = Draft::new(DraftId::new("local:t"), AccountId(1));
        assert!(validate_for_send(&draft).unwrap_err().contains("recipient"));
        draft.bcc.push(Address::bare("a@x.org"));
        assert!(validate_for_send(&draft).is_ok());
        draft.attachments.push(DraftAttachment {
            path: "/tmp/big.bin".into(),
            filename: "big.bin".into(),
            mime_type: "application/octet-stream".into(),
            size: MAX_ATTACHMENT_BYTES + 1,
        });
        assert!(validate_for_send(&draft).unwrap_err().contains("Gmail"));
    }

    #[test]
    fn quotes_can_be_previewed_and_inlined() {
        let quoted = "Ada wrote:\n> one\n> two\n> three";
        assert_eq!(quote_preview(quoted, 2), ("Ada wrote:\n> one".into(), 2));
        assert_eq!(quote_preview(quoted, 9).1, 0);
        assert_eq!(
            inline_quote("Thanks!\n", quoted),
            format!("Thanks!\n\n{quoted}")
        );
        assert_eq!(inline_quote("", quoted), format!("\n\n{quoted}"));
    }

    #[test]
    fn content_comparison_ignores_ids_and_times() {
        let a = Draft::new(DraftId::new("local:a"), AccountId(1));
        let mut b = Draft::new(DraftId::new("local:b"), AccountId(1));
        assert!(same_content(&a, &b));
        b.subject = "Hello".into();
        assert!(!same_content(&a, &b));
    }
}
