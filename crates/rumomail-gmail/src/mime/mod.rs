//! MIME: parsing what Gmail returns, building what Gmail accepts, and
//! turning untrusted bodies into the safe display model.
//!
//! * [`parse`]  Gmail `Message` JSON (payload tree or `raw`) -> [`rumomail_core::backend::RemoteMessage`]
//! * [`build`]  [`rumomail_core::Draft`] -> RFC 5322 bytes for `messages.send` / drafts
//! * [`render`] [`rumomail_core::MessageBody`] -> [`rumomail_core::RenderedBody`]
//!   (no markup, no remote content, only http/https/mailto links)

pub mod build;
pub mod parse;
pub mod render;

pub use build::{
    MAX_MESSAGE_BYTES, build_rfc822, estimated_encoded_size, is_valid_email, new_upload_message_id,
};
pub use parse::{
    ParsedRaw, RawAttachment, decode_entities, parse_gmail_message, parse_rfc822, part_data,
};
pub use render::{
    html_to_blocks, plain_to_blocks, quotable_text, render_body, render_body_with, sanitize_url,
};

/// Make an attachment file name safe to use inside the attachments
/// directory: no path separators, no leading dots, no control characters,
/// at most 120 bytes, never empty. The extension survives truncation.
pub fn sanitize_filename(name: &str) -> String {
    let mut cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '\0' => '_',
            c if c.is_control() => '_',
            // Bidi overrides can disguise an extension ("exe.fdp" tricks).
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => '_',
            c => c,
        })
        .collect();
    cleaned = cleaned
        .trim_start_matches(|c: char| c == '.' || c.is_whitespace())
        .trim_end()
        .to_owned();
    if cleaned.is_empty() {
        return "attachment".to_owned();
    }
    const MAX: usize = 120;
    if cleaned.len() > MAX {
        let (stem, ext) = match cleaned.rfind('.') {
            Some(dot) if cleaned.len() - dot <= 16 && dot > 0 => cleaned.split_at(dot),
            _ => (cleaned.as_str(), ""),
        };
        let mut keep = MAX.saturating_sub(ext.len());
        while keep > 0 && !stem.is_char_boundary(keep) {
            keep -= 1;
        }
        cleaned = format!("{}{}", &stem[..keep.min(stem.len())], ext);
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filenames_cannot_escape_or_hide() {
        assert_eq!(sanitize_filename("report.pdf"), "report.pdf");
        assert_eq!(sanitize_filename("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(sanitize_filename("..\\..\\boot.ini"), "_.._boot.ini");
        assert_eq!(sanitize_filename(".bashrc"), "bashrc");
        assert_eq!(sanitize_filename("...."), "attachment");
        assert_eq!(sanitize_filename(""), "attachment");
        assert_eq!(sanitize_filename("a\nb\u{0}c.txt"), "a_b_c.txt");
        assert_eq!(
            sanitize_filename("invoice\u{202E}fdp.exe"),
            "invoice_fdp.exe"
        );
        for name in ["../x", "/abs", "a/b", "c:\\d", ".hidden", " . ./x"] {
            let s = sanitize_filename(name);
            assert!(
                !s.contains('/') && !s.contains('\\') && !s.starts_with('.'),
                "{s}"
            );
        }
    }

    #[test]
    fn long_filenames_are_capped_and_keep_the_extension() {
        let long = format!("{}.tar.gz", "é".repeat(200));
        let s = sanitize_filename(&long);
        assert!(s.len() <= 120, "{}", s.len());
        assert!(s.ends_with(".gz"));
        let no_ext = sanitize_filename(&"x".repeat(500));
        assert_eq!(no_ext.len(), 120);
    }
}
