//! Attachments: what the reader shows for them and what it is willing to do
//! with them.
//!
//! An attachment is untrusted. The reader never opens one by itself; the
//! user asks for one of three things:
//!
//! * **Preview** (`enter` on a selected attachment, click): Quick Look.
//! * **Open** (`shift-o`): hand the file to its default application.
//! * **Save** (`d`): copy it to a place the user picks.
//!
//! Preview and Open are both refused for file types that run code when
//! opened ([`runs_code_when_opened`]: programs, scripts, installers, and
//! HTML/SVG, whose Quick Look preview can load remote content). Those can
//! only be saved, and are refused before anything is downloaded.
//!
//! The bytes come from `MailService::fetch_attachment` on the background
//! executor; the service stores them under the app's attachment directory
//! with a sanitised name. Launching Quick Look or the default application
//! goes through [`AttachmentOpener`] so tests can observe it instead.

use gpui::SharedString;
use rumomail_core::Attachment;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Launches things outside the app. The system implementation spawns
/// `qlmanage` / `open`; tests record the calls.
pub trait AttachmentOpener: Send + Sync + 'static {
    /// Quick Look preview of a file.
    fn preview(&self, path: &Path) -> std::io::Result<()>;
    /// Open a file in its default application.
    fn open(&self, path: &Path) -> std::io::Result<()>;
}

pub struct SystemOpener;

fn spawn_detached(program: &str, args: &[&std::ffi::OsStr]) -> std::io::Result<()> {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
}

impl AttachmentOpener for SystemOpener {
    fn preview(&self, path: &Path) -> std::io::Result<()> {
        spawn_detached("/usr/bin/qlmanage", &["-p".as_ref(), path.as_os_str()])
    }
    fn open(&self, path: &Path) -> std::io::Result<()> {
        // `--` so a file name can never be read as an option.
        spawn_detached("/usr/bin/open", &["--".as_ref(), path.as_os_str()])
    }
}

/// A file name that is safe to suggest in a save dialog or join to a
/// directory: no path separators, no control characters, no leading dots,
/// bounded length. Falls back to `attachment`.
pub fn safe_file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '\0' => '_',
            c if c.is_control() => '_',
            // Bidi overrides can disguise an extension ("exe.pdf").
            '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.').trim();
    if trimmed.is_empty() {
        return "attachment".to_owned();
    }
    // Keep the extension when shortening.
    const MAX: usize = 120;
    if trimmed.chars().count() <= MAX {
        return trimmed.to_owned();
    }
    let extension = extension_of(trimmed)
        .filter(|ext| ext.len() <= 10)
        .map(|ext| format!(".{ext}"))
        .unwrap_or_default();
    let stem: String = trimmed
        .chars()
        .take(MAX - extension.chars().count())
        .collect();
    format!("{stem}{extension}")
}

fn extension_of(name: &str) -> Option<String> {
    let (stem, extension) = name.rsplit_once('.')?;
    (!stem.is_empty() && !extension.is_empty()).then(|| extension.to_ascii_lowercase())
}

/// File types that execute (or can be made to execute) when opened with
/// their default application on macOS. Decided by the extension **and** the
/// declared MIME type; either one is enough.
pub fn runs_code_when_opened(filename: &str, mime_type: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "app",
        "command",
        "tool",
        "sh",
        "bash",
        "zsh",
        "csh",
        "ksh",
        "fish",
        "pl",
        "py",
        "rb",
        "js",
        "jse",
        "mjs",
        "php",
        "scpt",
        "scptd",
        "applescript",
        "workflow",
        "action",
        "pkg",
        "mpkg",
        "dmg",
        "iso",
        "jar",
        "jnlp",
        "exe",
        "msi",
        "bat",
        "cmd",
        "com",
        "scr",
        "vbs",
        "ps1",
        "lnk",
        "url",
        "webloc",
        "inetloc",
        "fileloc",
        "terminal",
        "term",
        "prefpane",
        "osax",
        "kext",
        "dylib",
        "so",
        "bundle",
        "plugin",
        "service",
        "wflow",
        "shortcut",
        "mobileconfig",
        "configprofile",
        "html",
        "htm",
        "xhtml",
        "svg",
        "hta",
    ];
    let mime = mime_type.trim().to_ascii_lowercase();
    let risky_mime = mime.starts_with("application/x-sh")
        || mime.starts_with("application/x-msdownload")
        || mime.starts_with("application/x-apple-diskimage")
        || mime.starts_with("application/java-archive")
        || mime.starts_with("application/x-executable")
        || mime.starts_with("application/x-mach-binary")
        || mime.starts_with("application/javascript")
        || mime.starts_with("text/javascript")
        || mime.starts_with("text/html")
        || mime.starts_with("application/xhtml")
        || mime.starts_with("image/svg")
        || mime.starts_with("text/x-shellscript")
        || mime.starts_with("text/x-python");
    risky_mime
        || extension_of(filename.trim().trim_end_matches('.'))
            .is_some_and(|ext| EXTENSIONS.contains(&ext.as_str()))
}

/// Short description of the kind of file, for the chip.
pub fn kind_label(filename: &str, mime_type: &str) -> &'static str {
    let mime = mime_type.to_ascii_lowercase();
    let extension = extension_of(filename).unwrap_or_default();
    match (mime.as_str(), extension.as_str()) {
        (m, _) if m.starts_with("image/") => "Image",
        (m, _) if m.starts_with("audio/") => "Audio",
        (m, _) if m.starts_with("video/") => "Video",
        ("application/pdf", _) | (_, "pdf") => "PDF",
        ("text/calendar", _) | (_, "ics") => "Calendar invite",
        (_, "doc" | "docx" | "pages" | "rtf" | "odt") => "Document",
        (_, "xls" | "xlsx" | "numbers" | "csv" | "ods") => "Spreadsheet",
        (_, "ppt" | "pptx" | "key" | "odp") => "Presentation",
        (_, "zip" | "gz" | "tar" | "tgz" | "7z" | "rar" | "bz2" | "xz") => "Archive",
        (m, _) if m.starts_with("text/") => "Text",
        _ => "File",
    }
}

/// Ready-to-draw data for one attachment chip.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentDisplay {
    /// Index into the message's `attachments`.
    pub index: usize,
    pub name: SharedString,
    /// `PDF · 340 KB`.
    pub detail: SharedString,
    /// Opening it would run code: preview and save only.
    pub risky: bool,
}

impl AttachmentDisplay {
    /// The chips of a message: its non-inline attachments.
    pub fn for_message(attachments: &[Attachment]) -> Vec<AttachmentDisplay> {
        attachments
            .iter()
            .enumerate()
            .filter(|(_, attachment)| !attachment.inline)
            .map(|(index, attachment)| AttachmentDisplay {
                index,
                name: safe_file_name(&attachment.filename).into(),
                detail: format!(
                    "{} · {}",
                    kind_label(&attachment.filename, &attachment.mime_type),
                    crate::format::file_size(attachment.size)
                )
                .into(),
                risky: runs_code_when_opened(&attachment.filename, &attachment.mime_type),
            })
            .collect()
    }
}

/// Where the save dialog starts: `~/Downloads` when it exists.
pub fn default_save_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    match home {
        Some(home) if home.join("Downloads").is_dir() => home.join("Downloads"),
        Some(home) => home,
        None => std::env::temp_dir(),
    }
}

/// Copy a fetched attachment to where the user asked. Blocking: call on the
/// background executor.
pub fn save_copy(source: &Path, destination: &Path) -> std::io::Result<u64> {
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(source, destination)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::AttachmentId;

    #[test]
    fn file_names_cannot_escape_or_hide() {
        assert_eq!(safe_file_name("report.pdf"), "report.pdf");
        assert_eq!(safe_file_name("../../etc/passwd"), "_.._etc_passwd");
        assert_eq!(safe_file_name("a\\b:c\u{0}d\n.txt"), "a_b_c_d_.txt");
        assert_eq!(safe_file_name("...hidden"), "hidden");
        assert_eq!(safe_file_name("  "), "attachment");
        assert_eq!(safe_file_name("."), "attachment");
        assert_eq!(safe_file_name("invoice\u{202E}fdp.exe"), "invoice_fdp.exe");
        let long = format!("{}.pdf", "x".repeat(400));
        let safe = safe_file_name(&long);
        assert_eq!(safe.chars().count(), 120);
        assert!(safe.ends_with(".pdf"));
    }

    #[test]
    fn executable_types_are_not_opened() {
        for (name, mime) in [
            ("invoice.pdf.exe", "application/pdf"),
            ("Install.pkg", "application/octet-stream"),
            ("run.command", "text/plain"),
            ("setup.DMG", ""),
            ("page.html", "text/plain"),
            ("picture.svg", "image/svg+xml"),
            ("notes.txt", "text/x-shellscript"),
            ("RumoMail.app", ""),
            ("link.webloc", ""),
            ("script.sh.", ""),
            ("data", "application/x-msdownload"),
        ] {
            assert!(runs_code_when_opened(name, mime), "{name} ({mime})");
        }
        for (name, mime) in [
            ("report.pdf", "application/pdf"),
            ("photo.JPG", "image/jpeg"),
            ("notes.txt", "text/plain"),
            ("budget.xlsx", "application/vnd.ms-excel"),
            ("invite.ics", "text/calendar"),
            ("archive.zip", "application/zip"),
            ("README", ""),
        ] {
            assert!(!runs_code_when_opened(name, mime), "{name} ({mime})");
        }
    }

    #[test]
    fn chips_describe_non_inline_attachments() {
        let attachment = |name: &str, mime: &str, size: u64, inline: bool| Attachment {
            id: AttachmentId::new("a"),
            part_id: "2".into(),
            filename: name.into(),
            mime_type: mime.into(),
            size,
            content_id: None,
            inline,
        };
        let chips = AttachmentDisplay::for_message(&[
            attachment("logo.png", "image/png", 2_000, true),
            attachment("Q3 report.pdf", "application/pdf", 348_160, false),
            attachment("../run.sh", "text/plain", 12, false),
        ]);
        assert_eq!(chips.len(), 2);
        assert_eq!(chips[0].index, 1);
        assert_eq!(chips[0].name.as_ref(), "Q3 report.pdf");
        assert_eq!(chips[0].detail.as_ref(), "PDF · 340 KB");
        assert!(!chips[0].risky);
        assert_eq!(chips[1].name.as_ref(), "_run.sh");
        assert_eq!(chips[1].detail.as_ref(), "Text · 12 B");
        assert!(chips[1].risky);
        assert_eq!(kind_label("deck.key", ""), "Presentation");
        assert_eq!(kind_label("x.tar", "application/x-tar"), "Archive");
        assert_eq!(kind_label("x", "audio/mpeg"), "Audio");
    }

    #[test]
    fn saving_copies_the_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let source = dir.path().join("source.bin");
        std::fs::write(&source, b"attachment bytes").unwrap();
        let destination = dir.path().join("nested/dir/copy.bin");
        assert_eq!(save_copy(&source, &destination).unwrap(), 16);
        assert_eq!(std::fs::read(&destination).unwrap(), b"attachment bytes");
        assert!(save_copy(&dir.path().join("missing"), &destination).is_err());
    }
}
