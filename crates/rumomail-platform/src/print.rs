//! Print a conversation, or save it as a PDF (`cmd-shift-p`).
//!
//! [`AppKitPrinter`] implements [`Printer`](rumomail_core::platform::Printer):
//! it lays the [`PrintDocument`] out as an attributed string in an off-screen
//! `NSTextView` and runs `NSPrintOperation` with the standard print panel,
//! whose PDF menu provides "Save as PDF".
//!
//! **Nothing remote is ever loaded.** The input is the reader's sanitised
//! [`RenderedBody`](rumomail_core::model::RenderedBody): text, a few style
//! flags and link targets. It is turned into text runs here ([`layout`],
//! pure and tested); there is no HTML import, no web view, no image
//! fetching. Images that the reader did not load are printed as a
//! placeholder line; link targets are printed next to the link text, since
//! paper cannot be hovered.
//!
//! No bundle, entitlement or permission is needed to print. The hardened
//! runtime does not need `com.apple.security.print` either: that
//! entitlement only exists inside the App Sandbox, and the app is not
//! sandboxed.

use rumomail_core::error::{Error, Result};
use rumomail_core::model::{BodyBlock, TextSpan};
use rumomail_core::platform::{PrintDocument, Printer};
use std::path::Path;

/// Base font size in points.
pub const BODY_SIZE: f64 = 11.0;
/// Indent per quote/list level, in points.
pub const INDENT_STEP: f64 = 14.0;
/// Longest link target printed after its text.
const MAX_PRINTED_URL: usize = 96;

/// One run of text with uniform styling.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub monospace: bool,
    /// Grey instead of black (metadata, quotes, link targets).
    pub secondary: bool,
}

impl Run {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }
    fn secondary(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            secondary: true,
            ..Self::default()
        }
    }
    fn bold(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            bold: true,
            ..Self::default()
        }
    }
}

/// One paragraph of the printed page.
#[derive(Clone, Debug, PartialEq)]
pub struct Paragraph {
    pub runs: Vec<Run>,
    /// Font size in points.
    pub size: f64,
    /// Left indent in points.
    pub indent: f64,
    /// Space above, in points.
    pub space_before: f64,
    /// A thin rule instead of text (`runs` is empty).
    pub rule: bool,
}

impl Paragraph {
    fn text(runs: Vec<Run>) -> Self {
        Self {
            runs,
            size: BODY_SIZE,
            indent: 0.0,
            space_before: 0.0,
            rule: false,
        }
    }
    fn rule(space_before: f64) -> Self {
        Self {
            runs: Vec::new(),
            size: BODY_SIZE,
            indent: 0.0,
            space_before,
            rule: true,
        }
    }
    /// The paragraph's text without styling.
    pub fn plain_text(&self) -> String {
        self.runs.iter().map(|r| r.text.as_str()).collect()
    }
}

/// Characters that must not reach the page or the job name: control
/// characters (a subject is untrusted), and the bidirectional overrides
/// that can make printed text read differently from what was sent.
fn is_unprintable(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

fn clean(text: &str) -> String {
    text.chars().filter(|c| !is_unprintable(*c)).collect()
}

fn clean_line(text: &str) -> String {
    clean(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The print job's name, which is also the default file name of "Save as
/// PDF": the subject with everything a file system dislikes removed.
pub fn job_title(title: &str) -> String {
    let cleaned: String = clean_line(title)
        .chars()
        .map(|c| {
            if matches!(c, '/' | ':' | '\\') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches(|c: char| c == '.' || c.is_whitespace());
    let short: String = cleaned.chars().take(120).collect();
    if short.is_empty() {
        "RumoMail conversation".to_owned()
    } else {
        short
    }
}

fn printed_link(target: &str) -> Option<String> {
    let target = clean_line(target);
    let shown = target
        .strip_prefix("mailto:")
        .map(str::to_owned)
        .unwrap_or(target);
    if shown.is_empty() {
        return None;
    }
    let mut out: String = shown.chars().take(MAX_PRINTED_URL).collect();
    if shown.chars().count() > MAX_PRINTED_URL {
        out.push('…');
    }
    Some(out)
}

fn span_runs(spans: &[TextSpan], secondary: bool, out: &mut Vec<Run>) {
    for span in spans {
        let text = clean(&span.text);
        if text.is_empty() {
            continue;
        }
        out.push(Run {
            text: text.clone(),
            bold: span.bold,
            italic: span.italic,
            underline: span.underline || span.link.is_some(),
            strikethrough: span.strikethrough,
            monospace: span.code,
            secondary,
        });
        // Where the link really goes, unless the text already says so.
        if let Some(target) = span.link.as_deref().and_then(printed_link)
            && !text.contains(&target)
        {
            out.push(Run::secondary(format!(" <{target}>")));
        }
    }
}

/// Widest column of a printed table, in characters.
const MAX_PRINTED_CELL: usize = 28;

fn cell_text(cell: &rumomail_core::model::TableCell) -> String {
    let text = clean_line(
        &cell
            .spans
            .iter()
            .map(|s| s.text.as_str())
            .collect::<String>(),
    );
    if text.chars().count() > MAX_PRINTED_CELL {
        let mut cut: String = text.chars().take(MAX_PRINTED_CELL - 1).collect();
        cut.push('…');
        cut
    } else {
        text
    }
}

/// (R4) A data table as an aligned monospace grid: the header in bold,
/// numeric (end-aligned) columns padded on the left.
fn table_paragraphs(
    table: &rumomail_core::model::TableBlock,
    space: f64,
    out: &mut Vec<Paragraph>,
) {
    use rumomail_core::model::CellAlign;
    let header: Vec<String> = table.header.iter().map(cell_text).collect();
    let rows: Vec<Vec<String>> = table
        .rows
        .iter()
        .map(|row| row.iter().map(cell_text).collect())
        .collect();
    let columns = rows
        .iter()
        .map(Vec::len)
        .chain(std::iter::once(header.len()))
        .max()
        .unwrap_or(0);
    if columns == 0 {
        return;
    }
    let mut widths = vec![0usize; columns];
    for row in rows.iter().chain(std::iter::once(&header)) {
        for (column, cell) in row.iter().enumerate() {
            widths[column] = widths[column].max(cell.chars().count());
        }
    }
    let line = |cells: &[String]| -> String {
        let mut text = String::new();
        for (column, width) in widths.iter().enumerate() {
            let cell = cells.get(column).map(String::as_str).unwrap_or("");
            let pad = width.saturating_sub(cell.chars().count());
            if column > 0 {
                text.push_str("  ");
            }
            match table.align.get(column) {
                Some(CellAlign::End) => {
                    text.extend(std::iter::repeat_n(' ', pad));
                    text.push_str(cell);
                }
                Some(CellAlign::Center) => {
                    text.extend(std::iter::repeat_n(' ', pad / 2));
                    text.push_str(cell);
                    text.extend(std::iter::repeat_n(' ', pad - pad / 2));
                }
                _ => {
                    text.push_str(cell);
                    text.extend(std::iter::repeat_n(' ', pad));
                }
            }
        }
        text.trim_end().to_owned()
    };
    let mono = |text: String, bold: bool| Run {
        text,
        monospace: true,
        bold,
        ..Run::default()
    };
    let mut first = true;
    if !header.is_empty() {
        out.push(Paragraph {
            size: BODY_SIZE - 1.0,
            space_before: space,
            ..Paragraph::text(vec![mono(line(&header), true)])
        });
        first = false;
    }
    for row in &rows {
        out.push(Paragraph {
            size: BODY_SIZE - 1.0,
            space_before: if first { space } else { 1.0 },
            ..Paragraph::text(vec![mono(line(row), false)])
        });
        first = false;
    }
    if table.truncated {
        out.push(Paragraph {
            size: BODY_SIZE - 1.0,
            space_before: 2.0,
            ..Paragraph::text(vec![Run::secondary("(table shortened)")])
        });
    }
}

/// Lay a document out as paragraphs. Pure: no AppKit, no I/O.
pub fn layout(document: &PrintDocument) -> Vec<Paragraph> {
    let mut out = Vec::new();
    let title = clean_line(&document.title);
    out.push(Paragraph {
        size: 17.0,
        ..Paragraph::text(vec![Run::bold(if title.is_empty() {
            "(no subject)".to_owned()
        } else {
            title
        })])
    });
    let count = document.messages.len();
    let account = clean_line(&document.account);
    let summary = match (account.is_empty(), count) {
        (true, 1) => "1 message".to_owned(),
        (true, n) => format!("{n} messages"),
        (false, 1) => format!("{account} · 1 message"),
        (false, n) => format!("{account} · {n} messages"),
    };
    out.push(Paragraph {
        space_before: 2.0,
        ..Paragraph::text(vec![Run::secondary(summary)])
    });

    for message in &document.messages {
        out.push(Paragraph::rule(14.0));
        let mut head = vec![Run::bold(clean_line(&message.from))];
        let date = clean_line(&message.date);
        if !date.is_empty() {
            head.push(Run::secondary(format!("    {date}")));
        }
        out.push(Paragraph {
            space_before: 8.0,
            ..Paragraph::text(head)
        });
        for line in &message.recipients {
            let line = clean_line(line);
            if !line.is_empty() {
                out.push(Paragraph {
                    size: BODY_SIZE - 1.0,
                    ..Paragraph::text(vec![Run::secondary(line)])
                });
            }
        }

        let mut first = true;
        for block in &message.body.blocks {
            let space = if first { 10.0 } else { 6.0 };
            first = false;
            let start = out.len();
            let (attrs, inner) = block.parts();
            match inner {
                BodyBlock::Paragraph { spans } => {
                    let mut runs = Vec::new();
                    span_runs(spans, false, &mut runs);
                    out.push(Paragraph {
                        space_before: space,
                        ..Paragraph::text(runs)
                    });
                }
                BodyBlock::Heading { level, spans } => {
                    let mut runs = Vec::new();
                    span_runs(spans, false, &mut runs);
                    for run in &mut runs {
                        run.bold = true;
                    }
                    let size = match level {
                        0 | 1 => 16.0,
                        2 => 14.0,
                        3 => 12.5,
                        _ => BODY_SIZE,
                    };
                    out.push(Paragraph {
                        size,
                        space_before: space + 2.0,
                        ..Paragraph::text(runs)
                    });
                }
                BodyBlock::Quote { depth, spans } => {
                    let mut runs = Vec::new();
                    span_runs(spans, true, &mut runs);
                    out.push(Paragraph {
                        indent: INDENT_STEP * f64::from((*depth).clamp(1, 6)),
                        space_before: space,
                        ..Paragraph::text(runs)
                    });
                }
                BodyBlock::ListItem {
                    depth,
                    ordinal,
                    spans,
                } => {
                    let marker = match ordinal {
                        Some(n) => format!("{n}. "),
                        None => "• ".to_owned(),
                    };
                    let mut runs = vec![Run::plain(marker)];
                    span_runs(spans, false, &mut runs);
                    out.push(Paragraph {
                        indent: INDENT_STEP * f64::from((*depth).clamp(1, 6)),
                        space_before: 2.0,
                        ..Paragraph::text(runs)
                    });
                }
                BodyBlock::Preformatted { text } => {
                    out.push(Paragraph {
                        size: BODY_SIZE - 1.0,
                        space_before: space,
                        ..Paragraph::text(vec![Run {
                            text: clean(text),
                            monospace: true,
                            ..Run::default()
                        }])
                    });
                }
                BodyBlock::Rule => out.push(Paragraph::rule(space)),
                BodyBlock::ImagePlaceholder { alt } => {
                    let alt = clean_line(alt);
                    let text = if alt.is_empty() {
                        "[image not loaded]".to_owned()
                    } else {
                        format!("[image not loaded: {alt}]")
                    };
                    out.push(Paragraph {
                        space_before: space,
                        ..Paragraph::text(vec![Run::secondary(text)])
                    });
                }
                BodyBlock::Table(table) => table_paragraphs(table, space, &mut out),
                BodyBlock::Button { label, link } => {
                    let mut runs = vec![Run::bold(format!("[ {} ]", clean_line(label)))];
                    if let Some(target) = printed_link(link) {
                        runs.push(Run::secondary(format!("  <{target}>")));
                    }
                    out.push(Paragraph {
                        space_before: space,
                        ..Paragraph::text(runs)
                    });
                }
                BodyBlock::Image(image) => {
                    let alt = clean_line(&image.alt);
                    let mut runs = vec![Run::secondary(if alt.is_empty() {
                        "[image]".to_owned()
                    } else {
                        format!("[image: {alt}]")
                    })];
                    if let Some(target) = image.link.as_deref().and_then(printed_link) {
                        runs.push(Run::secondary(format!(" <{target}>")));
                    }
                    out.push(Paragraph {
                        space_before: space,
                        ..Paragraph::text(runs)
                    });
                }
                BodyBlock::Forwarded(header) => {
                    out.push(Paragraph {
                        space_before: space + 4.0,
                        ..Paragraph::text(vec![Run::secondary("Forwarded message")])
                    });
                    for (label, value) in [
                        ("From", Some(&header.from)),
                        ("Date", header.date.as_ref()),
                        ("Subject", header.subject.as_ref()),
                        ("To", header.to.as_ref()),
                    ] {
                        let value = value.map(|v| clean_line(v)).unwrap_or_default();
                        if !value.is_empty() {
                            out.push(Paragraph {
                                size: BODY_SIZE - 1.0,
                                ..Paragraph::text(vec![
                                    Run::secondary(format!("{label}: ")),
                                    Run::plain(value),
                                ])
                            });
                        }
                    }
                }
                other => {
                    let text = clean(&other.plain_text());
                    if !text.trim().is_empty() {
                        out.push(Paragraph {
                            space_before: space,
                            ..Paragraph::text(vec![Run::plain(text)])
                        });
                    }
                }
            }
            // (R10, R13, R18) Presentation flags: fine print and signatures
            // are smaller and grey, quoted blocks are indented.
            for paragraph in &mut out[start..] {
                if attrs.small || attrs.signature {
                    paragraph.size = paragraph.size.min(BODY_SIZE - 1.5);
                }
                if attrs.muted || attrs.signature || attrs.history {
                    for run in &mut paragraph.runs {
                        run.secondary = true;
                    }
                }
                if attrs.quote_depth > 0 {
                    paragraph.indent += INDENT_STEP * f64::from(attrs.quote_depth.min(6));
                }
            }
        }
        if message.body.blocked_remote_images > 0 {
            let n = message.body.blocked_remote_images;
            out.push(Paragraph {
                size: BODY_SIZE - 1.0,
                space_before: 8.0,
                ..Paragraph::text(vec![Run::secondary(format!(
                    "{n} remote image{} not loaded.",
                    if n == 1 { " was" } else { "s were" }
                ))])
            });
        }
        if !message.attachments.is_empty() {
            let names: Vec<String> = message
                .attachments
                .iter()
                .map(|a| clean_line(a))
                .filter(|a| !a.is_empty())
                .collect();
            out.push(Paragraph {
                size: BODY_SIZE - 1.0,
                space_before: 8.0,
                ..Paragraph::text(vec![
                    Run::secondary("Attachments: "),
                    Run::secondary(names.join(", ")),
                ])
            });
        }
    }
    out
}

/// [`Printer`] on `NSPrintOperation`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppKitPrinter;

impl AppKitPrinter {
    pub fn new() -> Self {
        Self
    }

    /// Write the document straight to a PDF file, without any panel. Blocks
    /// until the file is written. Called off the main thread it hops there
    /// and waits, so the main run loop must be running; called on the main
    /// thread it runs in place.
    pub fn write_pdf(&self, document: &PrintDocument, path: &Path) -> Result<()> {
        #[cfg(target_os = "macos")]
        {
            imp::write_pdf(document, path)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (document, path);
            Err(Error::Io("printing is only implemented on macOS".into()))
        }
    }
}

impl Printer for AppKitPrinter {
    /// Show the print panel for `document`: as a sheet on the key window if
    /// there is one, else as a modal panel. Returns at once; the panel
    /// appears on the next turn of the main loop.
    fn print(&self, document: &PrintDocument) -> Result<()> {
        if document.messages.is_empty() {
            return Err(Error::Invalid("there is nothing to print".into()));
        }
        #[cfg(target_os = "macos")]
        {
            imp::print(document.clone());
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err(Error::Io("printing is only implemented on macOS".into()))
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use crate::main_thread::on_main;
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2::{AllocAnyThread, MainThreadMarker, MainThreadOnly, msg_send};
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSApplication, NSColor,
        NSFont, NSFontAttributeName, NSFontManager, NSFontTraitMask, NSFontWeightRegular,
        NSForegroundColorAttributeName, NSMutableParagraphStyle, NSParagraphStyleAttributeName,
        NSPrintHeaderAndFooter, NSPrintInfo, NSPrintJobDisposition, NSPrintJobSavingURL,
        NSPrintOperation, NSPrintSaveJob, NSPrintingPaginationMode,
        NSStrikethroughStyleAttributeName, NSTextView, NSUnderlineStyleAttributeName,
    };
    use objc2_foundation::{
        NSAttributedString, NSMutableAttributedString, NSMutableDictionary, NSNumber, NSPoint,
        NSRect, NSSize, NSString, NSURL,
    };
    use std::cell::RefCell;

    /// Page margins in points (3/4 inch).
    const MARGIN: f64 = 54.0;

    thread_local! {
        /// The operation and its view while a print sheet is open. AppKit
        /// does not promise to keep either alive for a sheet.
        static CURRENT_JOB: RefCell<Option<(Retained<NSPrintOperation>, Retained<NSTextView>)>> =
            const { RefCell::new(None) };
    }

    fn font(run: &Run, size: f64, mtm: MainThreadMarker) -> Retained<NSFont> {
        let base = if run.monospace {
            // SAFETY: the weight constant is a plain CGFloat.
            NSFont::monospacedSystemFontOfSize_weight(size - 0.5, unsafe { NSFontWeightRegular })
        } else if run.bold {
            NSFont::boldSystemFontOfSize(size)
        } else {
            NSFont::systemFontOfSize(size)
        };
        let manager = NSFontManager::sharedFontManager(mtm);
        let mut out = base;
        if run.monospace && run.bold {
            out = manager.convertFont_toHaveTrait(&out, NSFontTraitMask::BoldFontMask);
        }
        if run.italic {
            out = manager.convertFont_toHaveTrait(&out, NSFontTraitMask::ItalicFontMask);
        }
        out
    }

    fn attributed(paragraphs: &[Paragraph], mtm: MainThreadMarker) -> Retained<NSAttributedString> {
        let all = NSMutableAttributedString::new();
        let black = NSColor::colorWithSRGBRed_green_blue_alpha(0.0, 0.0, 0.0, 1.0);
        let grey = NSColor::colorWithSRGBRed_green_blue_alpha(0.38, 0.38, 0.40, 1.0);
        let one = NSNumber::new_isize(1);
        let last = paragraphs.len().saturating_sub(1);
        for (index, paragraph) in paragraphs.iter().enumerate() {
            let style = NSMutableParagraphStyle::new();
            style.setHeadIndent(paragraph.indent);
            style.setFirstLineHeadIndent(paragraph.indent);
            style.setParagraphSpacingBefore(paragraph.space_before);
            style.setLineSpacing(1.5);
            let newline = if index == last { "" } else { "\n" };

            let rule_run;
            let runs: &[Run] = if paragraph.rule {
                // A row of box-drawing dashes in a tiny font: a hairline
                // that needs no custom drawing and survives pagination.
                rule_run = [Run::secondary("─".repeat(400))];
                style.setLineBreakMode(objc2_app_kit::NSLineBreakMode::ByClipping);
                &rule_run
            } else {
                &paragraph.runs
            };
            let size = if paragraph.rule { 3.0 } else { paragraph.size };

            let count = runs.len();
            for (i, run) in runs.iter().enumerate() {
                let mut text = run.text.clone();
                if i + 1 == count {
                    text.push_str(newline);
                }
                let attrs: Retained<NSMutableDictionary<NSString, AnyObject>> =
                    NSMutableDictionary::new();
                let set = |key: &NSString, value: &AnyObject| {
                    // SAFETY: `setObject:forKey:` with a valid object and an
                    // NSString key (NSString is NSCopying).
                    let _: () = unsafe { msg_send![&*attrs, setObject: value, forKey: key] };
                };
                // SAFETY: the attribute-name constants are valid statics.
                unsafe {
                    set(NSFontAttributeName, &font(run, size, mtm));
                    set(
                        NSForegroundColorAttributeName,
                        if run.secondary { &grey } else { &black },
                    );
                    set(NSParagraphStyleAttributeName, &style);
                    if run.underline {
                        set(NSUnderlineStyleAttributeName, &one);
                    }
                    if run.strikethrough {
                        set(NSStrikethroughStyleAttributeName, &one);
                    }
                }
                // SAFETY: the dictionary maps attribute names to the value
                // types AppKit expects for them (font, colour, paragraph
                // style, number).
                let piece: Retained<NSAttributedString> = unsafe {
                    msg_send![
                        NSAttributedString::alloc(),
                        initWithString: &*NSString::from_str(&text),
                        attributes: &*attrs,
                    ]
                };
                all.appendAttributedString(&piece);
            }
            if count == 0 && index != last {
                all.appendAttributedString(&NSAttributedString::from_nsstring(
                    &NSString::from_str("\n"),
                ));
            }
        }
        Retained::into_super(all)
    }

    fn print_info(save_to: Option<&Path>) -> Retained<NSPrintInfo> {
        // A private copy: the shared print info must not pick up our
        // margins or a PDF destination.
        let shared = NSPrintInfo::sharedPrintInfo();
        // SAFETY: `copy` on an NSCopying object returns a retained copy of
        // the same class.
        let info: Retained<NSPrintInfo> = unsafe { msg_send![&*shared, copy] };
        info.setTopMargin(MARGIN);
        info.setBottomMargin(MARGIN);
        info.setLeftMargin(MARGIN);
        info.setRightMargin(MARGIN);
        info.setHorizontallyCentered(false);
        info.setVerticallyCentered(false);
        info.setHorizontalPagination(NSPrintingPaginationMode::Fit);
        info.setVerticalPagination(NSPrintingPaginationMode::Automatic);
        // SAFETY: the mutable dictionary is the print info's own settings
        // store; the keys are valid statics and the values have the types
        // AppKit documents for them (NSNumber, NSURL).
        unsafe {
            let settings = info.dictionary();
            let yes = NSNumber::new_bool(true);
            let _: () = msg_send![&*settings, setObject: &*yes, forKey: NSPrintHeaderAndFooter];
            if let Some(path) = save_to {
                let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
                let _: () =
                    msg_send![&*settings, setObject: NSPrintSaveJob, forKey: NSPrintJobDisposition];
                let _: () = msg_send![&*settings, setObject: &*url, forKey: NSPrintJobSavingURL];
            }
        }
        info
    }

    fn operation(
        document: &PrintDocument,
        save_to: Option<&Path>,
        mtm: MainThreadMarker,
    ) -> (Retained<NSPrintOperation>, Retained<NSTextView>) {
        let info = print_info(save_to);
        let paper = info.paperSize();
        let width = (paper.width - 2.0 * MARGIN).max(200.0);
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, 100.0));
        let view = NSTextView::initWithFrame(NSTextView::alloc(mtm), frame);
        // Paper is white whatever the system appearance is.
        // SAFETY: valid static appearance name.
        view.setAppearance(
            NSAppearance::appearanceNamed(unsafe { NSAppearanceNameAqua }).as_deref(),
        );
        view.setDrawsBackground(false);
        view.setEditable(false);
        view.setHorizontallyResizable(false);
        view.setVerticallyResizable(true);
        view.setTextContainerInset(NSSize::new(0.0, 0.0));
        let text = attributed(&layout(document), mtm);
        // SAFETY: main thread; the text view owns a text storage.
        if let Some(storage) = unsafe { view.textStorage() } {
            storage.setAttributedString(&text);
        }
        view.sizeToFit();

        let op = NSPrintOperation::printOperationWithView_printInfo(&view, &info);
        op.setJobTitle(Some(&NSString::from_str(&job_title(&document.title))));
        op.setCanSpawnSeparateThread(false);
        (op, view)
    }

    pub fn print(document: PrintDocument) {
        on_main(move |mtm| {
            let (op, view) = operation(&document, None, mtm);
            op.setShowsPrintPanel(true);
            op.setShowsProgressPanel(true);
            let app = NSApplication::sharedApplication(mtm);
            let window = app.keyWindow().or_else(|| app.mainWindow());
            match window {
                Some(window) => {
                    CURRENT_JOB.with(|job| *job.borrow_mut() = Some((op.clone(), view)));
                    // SAFETY: no delegate, no selector, no context: AppKit
                    // runs the panel as a sheet on `window` and returns.
                    unsafe {
                        op.runOperationModalForWindow_delegate_didRunSelector_contextInfo(
                            &window,
                            None,
                            None,
                            std::ptr::null_mut(),
                        );
                    }
                }
                None => {
                    // No window to attach to: an app-modal panel.
                    op.runOperation();
                    drop(view);
                }
            }
        });
    }

    fn write_pdf_on_main(
        document: &PrintDocument,
        path: &Path,
        mtm: MainThreadMarker,
    ) -> Result<()> {
        if document.messages.is_empty() {
            return Err(Error::Invalid("there is nothing to print".into()));
        }
        let (op, _view) = operation(document, Some(path), mtm);
        op.setShowsPrintPanel(false);
        op.setShowsProgressPanel(false);
        if op.runOperation() && path.is_file() {
            Ok(())
        } else {
            Err(Error::Io(format!(
                "could not write the PDF to {}",
                path.display()
            )))
        }
    }

    pub fn write_pdf(document: &PrintDocument, path: &Path) -> Result<()> {
        if let Some(mtm) = MainThreadMarker::new() {
            return write_pdf_on_main(document, path, mtm);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (document, path) = (document.clone(), path.to_path_buf());
        on_main(move |mtm| {
            let _ = tx.send(write_pdf_on_main(&document, &path, mtm));
        });
        rx.recv()
            .map_err(|_| Error::Io("the main thread did not run the print job".into()))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::model::RenderedBody;
    use rumomail_core::platform::PrintMessage;

    fn span(text: &str) -> TextSpan {
        TextSpan::plain(text)
    }

    fn document() -> PrintDocument {
        PrintDocument {
            title: "Quarterly\u{202E} plan: draft/2".into(),
            account: "ada@example.com".into(),
            messages: vec![PrintMessage {
                from: "Ada Lovelace <ada@example.com>".into(),
                recipients: vec!["To: Charles <charles@example.com>".into(), "  ".into()],
                date: "19 Dec 2026, 10:04".into(),
                body: RenderedBody {
                    blocks: vec![
                        BodyBlock::Heading {
                            level: 2,
                            spans: vec![span("Agenda")],
                        },
                        BodyBlock::Paragraph {
                            spans: vec![
                                span("See "),
                                TextSpan {
                                    text: "the plan".into(),
                                    link: Some("https://example.com/plan".into()),
                                    ..TextSpan::default()
                                },
                                TextSpan {
                                    text: " now\u{7}".into(),
                                    bold: true,
                                    ..TextSpan::default()
                                },
                            ],
                        },
                        BodyBlock::Quote {
                            depth: 2,
                            spans: vec![span("earlier words")],
                        },
                        BodyBlock::ListItem {
                            depth: 1,
                            ordinal: Some(3),
                            spans: vec![span("third")],
                        },
                        BodyBlock::ListItem {
                            depth: 1,
                            ordinal: None,
                            spans: vec![span("bullet")],
                        },
                        BodyBlock::Preformatted {
                            text: "fn main() {}\n  indented".into(),
                        },
                        BodyBlock::Rule,
                        BodyBlock::ImagePlaceholder {
                            alt: "chart".into(),
                        },
                    ],
                    blocked_remote_images: 2,
                },
                attachments: vec!["plan.pdf (120 KB)".into()],
            }],
        }
    }

    #[test]
    fn job_title_is_safe_as_a_file_name() {
        assert_eq!(job_title("Re: plans/2026"), "Re- plans-2026");
        assert_eq!(job_title("  \u{202E}evil\u{0}\n name.  "), "evil name");
        assert_eq!(job_title(""), "RumoMail conversation");
        assert_eq!(job_title("..."), "RumoMail conversation");
        assert_eq!(job_title(&"x".repeat(500)).chars().count(), 120);
    }

    #[test]
    fn layout_covers_every_block_kind() {
        let paragraphs = layout(&document());
        let texts: Vec<String> = paragraphs.iter().map(Paragraph::plain_text).collect();
        // Title (bidi override removed), summary line.
        assert_eq!(texts[0], "Quarterly plan: draft/2");
        assert!(paragraphs[0].runs[0].bold);
        assert_eq!(texts[1], "ada@example.com · 1 message");
        // Rule, then the message head.
        assert!(paragraphs[2].rule);
        assert_eq!(
            texts[3],
            "Ada Lovelace <ada@example.com>    19 Dec 2026, 10:04"
        );
        assert_eq!(texts[4], "To: Charles <charles@example.com>");
        // The blank recipients line is dropped.
        assert_eq!(texts[5], "Agenda");
        assert!(paragraphs[5].runs.iter().all(|r| r.bold));
        assert!(paragraphs[5].size > BODY_SIZE);
        // Link target printed after the link text; the bell is removed.
        assert_eq!(texts[6], "See the plan <https://example.com/plan> now");
        let link = &paragraphs[6].runs[1];
        assert!(link.underline && !link.secondary);
        assert!(paragraphs[6].runs[2].secondary);
        assert!(paragraphs[6].runs[3].bold);
        // Quote: indented two levels, grey.
        assert_eq!(texts[7], "earlier words");
        assert_eq!(paragraphs[7].indent, 2.0 * INDENT_STEP);
        assert!(paragraphs[7].runs[0].secondary);
        assert_eq!(texts[8], "3. third");
        assert_eq!(texts[9], "• bullet");
        assert_eq!(paragraphs[9].indent, INDENT_STEP);
        // Preformatted keeps its whitespace and is monospace.
        assert_eq!(texts[10], "fn main() {}\n  indented");
        assert!(paragraphs[10].runs[0].monospace);
        assert!(paragraphs[11].rule);
        assert_eq!(texts[12], "[image not loaded: chart]");
        assert_eq!(texts[13], "2 remote images were not loaded.");
        assert_eq!(texts[14], "Attachments: plan.pdf (120 KB)");
        assert_eq!(paragraphs.len(), 15);
    }

    #[test]
    fn link_targets_are_not_repeated_and_are_bounded() {
        let body = |text: &str, link: &str| PrintDocument {
            title: "t".into(),
            account: String::new(),
            messages: vec![PrintMessage {
                from: "a".into(),
                recipients: vec![],
                date: String::new(),
                body: RenderedBody {
                    blocks: vec![BodyBlock::Paragraph {
                        spans: vec![TextSpan {
                            text: text.into(),
                            link: Some(link.into()),
                            ..TextSpan::default()
                        }],
                    }],
                    blocked_remote_images: 0,
                },
                attachments: vec![],
            }],
        };
        let text = |d: &PrintDocument| layout(d).last().unwrap().plain_text();
        // The text is the URL: printed once.
        assert_eq!(
            text(&body("https://example.com/a", "https://example.com/a")),
            "https://example.com/a"
        );
        // mailto: shows the address only, and not twice.
        assert_eq!(
            text(&body("ada@example.com", "mailto:ada@example.com")),
            "ada@example.com"
        );
        assert_eq!(
            text(&body("write to Ada", "mailto:ada@example.com")),
            "write to Ada <ada@example.com>"
        );
        // A tracking URL of any length costs at most one line.
        let long = format!("https://example.com/{}", "x".repeat(4000));
        let printed = text(&body("click", &long));
        assert!(printed.chars().count() < 120, "{}", printed.len());
        assert!(printed.ends_with("…>"));
        // The summary line without an account.
        assert_eq!(
            layout(&body("a", "https://b.example"))[1].plain_text(),
            "1 message"
        );
    }

    #[test]
    fn round4_blocks_get_a_print_layout() {
        use rumomail_core::model::{
            BlockAttrs, CellAlign, ForwardedHeader, ImageBlock, ImageSource, RenderedBody,
            TableBlock, TableCell,
        };
        let cell = |t: &str| TableCell {
            spans: vec![TextSpan::plain(t)],
        };
        let quoted = BodyBlock::styled(
            BodyBlock::Paragraph {
                spans: vec![TextSpan::plain("earlier reply")],
            },
            BlockAttrs {
                history: true,
                quote_depth: 1,
                ..Default::default()
            },
        );
        let fine = BodyBlock::styled(
            BodyBlock::Paragraph {
                spans: vec![TextSpan::plain("Unsubscribe anytime.")],
            },
            BlockAttrs {
                small: true,
                muted: true,
                ..Default::default()
            },
        );
        let document = PrintDocument {
            title: "Receipt".into(),
            account: String::new(),
            messages: vec![rumomail_core::platform::PrintMessage {
                from: "Shop".into(),
                date: String::new(),
                recipients: Vec::new(),
                body: RenderedBody {
                    blocks: vec![
                        BodyBlock::Table(Box::new(TableBlock {
                            header: vec![cell("Item"), cell("Qty"), cell("Price")],
                            rows: vec![
                                vec![cell("Coffee beans"), cell("2"), cell("$18.00")],
                                vec![cell("Mug"), cell("1"), cell("$9.50")],
                            ],
                            align: vec![CellAlign::Start, CellAlign::End, CellAlign::End],
                            truncated: false,
                        })),
                        BodyBlock::Button {
                            label: "Track order".into(),
                            link: "https://shop.example/track/1".into(),
                        },
                        BodyBlock::Image(Box::new(ImageBlock {
                            alt: "Logo".into(),
                            source: ImageSource::Remote {
                                url: "https://img.example/l.png".into(),
                            },
                            ..Default::default()
                        })),
                        BodyBlock::Forwarded(Box::new(ForwardedHeader {
                            from: "Ada <ada@example.com>".into(),
                            subject: Some("Plans".into()),
                            ..Default::default()
                        })),
                        quoted,
                        fine,
                    ],
                    blocked_remote_images: 1,
                },
                attachments: Vec::new(),
            }],
        };
        let paragraphs = layout(&document);
        let texts: Vec<String> = paragraphs.iter().map(Paragraph::plain_text).collect();
        let find = |needle: &str| {
            paragraphs
                .iter()
                .find(|p| p.plain_text().contains(needle))
                .unwrap_or_else(|| panic!("{needle:?} not in {texts:#?}"))
        };
        // The table is an aligned grid; numbers line up on the right.
        let header = find("Item");
        assert!(header.runs[0].monospace && header.runs[0].bold);
        assert_eq!(header.plain_text(), "Item          Qty   Price");
        assert_eq!(find("Coffee").plain_text(), "Coffee beans    2  $18.00");
        assert_eq!(find("Mug").plain_text(), "Mug             1   $9.50");
        assert_eq!(
            find("Track order").plain_text(),
            "[ Track order ]  <https://shop.example/track/1>"
        );
        assert_eq!(find("[image").plain_text(), "[image: Logo]");
        assert!(find("Forwarded message").runs[0].secondary);
        assert_eq!(
            find("From: Ada").plain_text(),
            "From: Ada <ada@example.com>"
        );
        assert_eq!(find("Subject: ").plain_text(), "Subject: Plans");
        // Reply history is indented and grey; fine print small and grey.
        let history = find("earlier reply");
        assert!(history.indent > 0.0 && history.runs.iter().all(|r| r.secondary));
        let small = find("Unsubscribe anytime");
        assert!(small.size < BODY_SIZE && small.runs.iter().all(|r| r.secondary));
    }

    #[test]
    fn printing_nothing_is_refused() {
        let empty = PrintDocument {
            title: "t".into(),
            account: "a".into(),
            messages: vec![],
        };
        assert!(AppKitPrinter::new().print(&empty).is_err());
    }
}
