//! **Full HTML** ("Show emails as designed", `[reading] full_html`).
//!
//! Opt-in: an HTML message is shown with the system web engine instead of
//! the readable renderer, exactly as its sender laid it out. The readable
//! view stays the default, the fallback (no web view on this platform, the
//! web view failed) and one click away per message.
//!
//! * The document handed to the web view is built here, off the UI thread
//!   ([`load_document`], [`prepare_document`]): `cid:` images become `data:`
//!   URIs from the message's own parts (the same bytes the readable view
//!   decodes, `inline_images`), and a Content-Security-Policy written in
//!   front of the sender's markup allows no script, frame, object, form
//!   target or base URL, and (with "Load remote images" off) no `http(s)`
//!   load at all. `<link>` elements go too when remote loads are off.
//! * The web view itself is behind [`HtmlSurfaceFactory`]: on macOS a
//!   locked-down `WKWebView` (`romail_platform::webview::MailWebView`) in a
//!   GPUI `NativeView`, which GPUI moves, clips and hides with its element
//!   every frame and paints overlays (palette, menus, sheets, toasts) over.
//!   Tests install [`FakeHtmlSurfaces`]; with no factory installed (Windows,
//!   GPUI test windows) full HTML is simply unavailable.

use super::inline_images::{MAX_IMAGES_PER_THREAD, MAX_INPUT_BYTES, normalize_cid};
use base64::Engine as _;
use gpui::{
    AnyElement, App, FocusHandle, Global, InteractiveElement, IntoElement, Styled, Window, div,
};
use romail_core::service::MailService;
use romail_core::{AccountId, Attachment, CancelToken, MessageId};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

/// Height of a message shown as designed until its content is measured.
pub const INITIAL_HEIGHT: f32 = 160.;
/// Largest HTML part shown as designed; bigger ones stay readable.
pub const MAX_DOCUMENT_BYTES: usize = 4 * 1024 * 1024;
/// `data:` bytes inlined into one document.
const MAX_INLINE_BYTES_PER_MESSAGE: usize = 24 * 1024 * 1024;

// ---------------------------------------------------------------------------
// The document
// ---------------------------------------------------------------------------

/// The Content-Security-Policy every full-HTML document carries. Remote
/// images on lets `http(s)` images, styles and fonts load; off allows
/// nothing but `data:`. Scripts, frames, objects, media, workers, fetches,
/// form targets and `<base>` are never allowed.
pub fn content_security_policy(allow_remote: bool) -> String {
    let remote = if allow_remote { " https: http:" } else { "" };
    format!(
        "default-src 'none'; img-src data:{remote}; style-src 'unsafe-inline' data:{remote}; \
         font-src data:{remote}; media-src 'none'; script-src 'none'; object-src 'none'; \
         frame-src 'none'; child-src 'none'; worker-src 'none'; connect-src 'none'; \
         form-action 'none'; base-uri 'none'"
    )
}

/// What goes in front of the sender's markup: the policy (first, so it
/// governs every element after it), no DNS prefetching, no referrer, a
/// light colour scheme (mail designed for white stays on white in Dark
/// Mode) and a page that is only as tall as its content (the view is sized
/// to it).
fn prelude(allow_remote: bool) -> String {
    format!(
        "<meta http-equiv=\"Content-Security-Policy\" content=\"{}\">\
         <meta http-equiv=\"x-dns-prefetch-control\" content=\"off\">\
         <meta name=\"referrer\" content=\"no-referrer\">\
         <meta name=\"color-scheme\" content=\"light only\">\
         <style>html,body{{height:auto!important;min-height:0!important}}</style>",
        content_security_policy(allow_remote)
    )
}

/// Where [`prelude`] goes: after a byte-order mark, leading comments and
/// the doctype (anything before the doctype would put the page in quirks
/// mode), before everything else.
fn insertion_point(html: &str) -> usize {
    let mut at = 0;
    if html.starts_with('\u{feff}') {
        at = '\u{feff}'.len_utf8();
    }
    loop {
        let rest = &html[at..];
        let trimmed = rest.trim_start();
        at += rest.len() - trimmed.len();
        if trimmed.starts_with("<!--") {
            match trimmed.find("-->") {
                Some(end) => at += end + 3,
                None => return at,
            }
        } else {
            break;
        }
    }
    let rest = &html[at..];
    // `get`: the ninth byte may fall inside a character.
    if rest
        .get(..9)
        .is_some_and(|head| head.eq_ignore_ascii_case("<!doctype"))
        && let Some(end) = rest.find('>')
    {
        at += end + 1;
    }
    at
}

/// The document a web view loads for `html`: `cid:` references replaced
/// by `cids` (normalised Content-ID -> `data:` URI), `<link>` elements
/// removed when remote loads are off (a preconnect or DNS prefetch would
/// reach the sender's server without any fetch the policy could stop), and
/// the [`prelude`] in front.
pub fn prepare_document(html: &str, cids: &HashMap<String, String>, allow_remote: bool) -> String {
    let rewritten = rewrite_cid_urls(html, cids);
    let body = if allow_remote {
        rewritten
    } else {
        strip_link_tags(&rewritten)
    };
    let at = insertion_point(&body);
    let prelude = prelude(allow_remote);
    let mut out = String::with_capacity(body.len() + prelude.len());
    out.push_str(&body[..at]);
    out.push_str(&prelude);
    out.push_str(&body[at..]);
    out
}

/// Byte ranges of the `cid:` URLs in `html` (attribute values and CSS
/// `url()`s: the `cid:` follows a quote, `=` or `(`), with the
/// normalised Content-ID each names.
fn cid_references(html: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let bytes = html.as_bytes();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(found) = find_ascii_ci(&bytes[from..], b"cid:") {
        let start = from + found;
        from = start + 4;
        let before = bytes[..start]
            .iter()
            .rev()
            .find(|byte| !byte.is_ascii_whitespace());
        if !matches!(before, Some(b'"' | b'\'' | b'(' | b'=')) {
            continue;
        }
        let end = bytes[from..]
            .iter()
            .position(|byte| {
                byte.is_ascii_whitespace() || matches!(byte, b'"' | b'\'' | b')' | b'>' | b'<')
            })
            .map_or(bytes.len(), |len| from + len);
        if end == from {
            continue;
        }
        let raw = &html[from..end];
        out.push((start..end, normalize_cid(&percent_decode(raw))));
        from = end;
    }
    out
}

/// The normalised Content-IDs `html` refers to, each once, in order.
pub fn referenced_cids(html: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    cid_references(html)
        .into_iter()
        .map(|(_, cid)| cid)
        .filter(|cid| seen.insert(cid.clone()))
        .collect()
}

/// Replace every `cid:` URL that `cids` has a `data:` URI for. Others are
/// left alone (the policy blocks them: a broken image, as in any client
/// without the part).
pub fn rewrite_cid_urls(html: &str, cids: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    for (range, cid) in cid_references(html) {
        if let Some(uri) = cids.get(&cid) {
            out.push_str(&html[last..range.start]);
            out.push_str(uri);
            last = range.end;
        }
    }
    out.push_str(&html[last..]);
    out
}

/// Remove every `<link …>` element (stylesheets, icons, preconnect,
/// prefetch, prerender).
pub fn strip_link_tags(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut last = 0;
    let mut from = 0;
    while let Some(found) = find_ascii_ci(&bytes[from..], b"<link") {
        let start = from + found;
        let after = start + 5;
        from = after;
        if !matches!(bytes.get(after), Some(b'>' | b'/') | None)
            && !bytes.get(after).is_some_and(u8::is_ascii_whitespace)
        {
            continue; // `<linkfoo>`
        }
        // The end of the tag, skipping quoted attribute values.
        let mut quote: Option<u8> = None;
        let mut end = bytes.len();
        for (offset, byte) in bytes[after..].iter().enumerate() {
            match (quote, byte) {
                (Some(q), b) if *b == q => quote = None,
                (Some(_), _) => {}
                (None, b'"' | b'\'') => quote = Some(*byte),
                (None, b'>') => {
                    end = after + offset + 1;
                    break;
                }
                _ => {}
            }
        }
        out.push_str(&html[last..start]);
        last = end;
        from = end;
    }
    out.push_str(&html[last..]);
    out
}

fn find_ascii_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn percent_decode(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push(h * 16 + l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|digit| digit as u8)
}

/// A `data:` URI for an image part, or `None` when it is not a picture.
/// The type comes from the bytes when the part's label is missing or
/// generic; a label is only trusted when it is a plain `image/…` token (it
/// ends up inside an attribute value).
pub fn image_data_uri(mime: &str, bytes: &[u8]) -> Option<String> {
    let label = mime.trim().to_ascii_lowercase();
    let labelled = label
        .strip_prefix("image/")
        .filter(|sub| {
            !sub.is_empty()
                && sub
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-'))
        })
        .map(|_| label.clone());
    let mime = labelled.or_else(|| sniff_image(bytes).map(str::to_owned))?;
    let mut uri = format!("data:{mime};base64,");
    base64::engine::general_purpose::STANDARD.encode_string(bytes, &mut uri);
    Some(uri)
}

fn sniff_image(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xFF\xD8\xFF") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Build the document for one message: fetch the image parts its HTML
/// refers to (from the account's own server and the on-disk cache, as the
/// readable view does), inline them, and [`prepare_document`]. Blocking:
/// background executor only. A part that cannot be had is left out.
pub fn load_document(
    service: &dyn MailService,
    account: AccountId,
    message: &MessageId,
    attachments: &[Attachment],
    html: &str,
    allow_remote: bool,
    cancel: &CancelToken,
) -> String {
    let mut cids = HashMap::new();
    let mut budget = MAX_INLINE_BYTES_PER_MESSAGE;
    for cid in referenced_cids(html)
        .into_iter()
        .take(MAX_IMAGES_PER_THREAD)
    {
        if cancel.is_cancelled() {
            break;
        }
        let Some(part) = attachments.iter().find(|attachment| {
            attachment
                .content_id
                .as_deref()
                .is_some_and(|id| normalize_cid(id) == cid)
        }) else {
            continue;
        };
        if part.size > MAX_INPUT_BYTES as u64 {
            continue;
        }
        let bytes = service
            .fetch_attachment(account, message, &part.part_id, cancel)
            .and_then(|path| {
                let length = std::fs::metadata(&path)?.len();
                if length > MAX_INPUT_BYTES as u64 {
                    return Err(romail_core::Error::invalid("inline image is too large"));
                }
                Ok(std::fs::read(&path)?)
            });
        match bytes {
            Ok(bytes) if bytes.len() <= budget => {
                if let Some(uri) = image_data_uri(&part.mime_type, &bytes) {
                    budget -= bytes.len();
                    cids.insert(cid, uri);
                }
            }
            Ok(_) => {}
            Err(error) => tracing::debug!(%error, "inline image of a full-HTML message not loaded"),
        }
    }
    prepare_document(html, &cids, allow_remote)
}

// ---------------------------------------------------------------------------
// The platform seam
// ---------------------------------------------------------------------------

/// What a shown message's web view reports.
#[derive(Clone, Debug, PartialEq)]
pub enum SurfaceEvent {
    /// The content's height in points at the current width.
    Height(f32),
    /// A link was activated (it was not followed): open it as the readable
    /// view would.
    OpenLink(String),
    /// The web view cannot show this message: fall back to readable.
    Failed(String),
}

/// One message's web view, as the reader sees it.
pub trait HtmlSurface {
    /// The element to place where the body goes; it fills its parent.
    fn element(&self) -> AnyElement;
}

/// Makes web views. Installed once per app ([`install`]).
pub trait HtmlSurfaceFactory {
    /// Start showing `document`. `on_event` is called on the main thread
    /// from platform callbacks (queue, do not re-enter). `None` when the
    /// view could not be made: the message stays readable.
    fn create(
        &self,
        document: &str,
        on_event: Box<dyn Fn(SurfaceEvent)>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Box<dyn HtmlSurface>>;
}

struct InstalledSurfaces(Rc<dyn HtmlSurfaceFactory>);
impl Global for InstalledSurfaces {}

/// Make full HTML available, with `factory`'s web views.
pub fn install(factory: Rc<dyn HtmlSurfaceFactory>, cx: &mut App) {
    cx.set_global(InstalledSurfaces(factory));
}

/// The platform's web views: WebKit on macOS, nothing elsewhere.
pub fn install_platform(cx: &mut App) {
    #[cfg(target_os = "macos")]
    install(Rc::new(webkit::WebKitSurfaces), cx);
    #[cfg(not(target_os = "macos"))]
    let _ = cx;
}

pub fn factory(cx: &App) -> Option<Rc<dyn HtmlSurfaceFactory>> {
    cx.try_global::<InstalledSurfaces>()
        .map(|installed| installed.0.clone())
}

/// Whether messages can be shown as designed here at all.
pub fn available(cx: &App) -> bool {
    cx.has_global::<InstalledSurfaces>()
}

#[cfg(target_os = "macos")]
mod webkit {
    use super::{HtmlSurface, HtmlSurfaceFactory, SurfaceEvent};
    use gpui::{AnyElement, App, IntoElement, NativeView, Window};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use romail_platform::webview::{MailWebView, WebViewEvent};

    pub struct WebKitSurfaces;

    impl HtmlSurfaceFactory for WebKitSurfaces {
        fn create(
            &self,
            document: &str,
            on_event: Box<dyn Fn(SurfaceEvent)>,
            window: &mut Window,
            cx: &mut App,
        ) -> Option<Box<dyn HtmlSurface>> {
            // GPUI's own NSView takes the vertical scrolling over the mail.
            let scroll_target =
                window
                    .window_handle()
                    .ok()
                    .and_then(|handle| match handle.as_raw() {
                        RawWindowHandle::AppKit(appkit) => Some(appkit.ns_view),
                        _ => None,
                    });
            let web = MailWebView::new(document, scroll_target, move |event| {
                on_event(match event {
                    WebViewEvent::ContentHeight(height) => SurfaceEvent::Height(height as f32),
                    WebViewEvent::OpenLink(url) => SurfaceEvent::OpenLink(url),
                    WebViewEvent::Failed(reason) => SurfaceEvent::Failed(reason),
                })
            })?;
            // SAFETY: `ns_view` is a live WKWebView in no view hierarchy;
            // GPUI owns its frame, visibility and order from here on.
            let native = match unsafe { NativeView::new(web.ns_view(), window, cx) } {
                Ok(native) => native,
                Err(error) => {
                    tracing::warn!(%error, "the full-HTML web view could not be shown");
                    return None;
                }
            };
            // Mail pages are white where the view lags its element.
            native.set_background(crate::theme::Theme::get(cx).mail_page, cx);
            Some(Box::new(WebKitSurface { native, _web: web }))
        }
    }

    /// Field order matters: GPUI's handle (detaching the view) goes first,
    /// then the web view stops and loses its callbacks.
    struct WebKitSurface {
        native: NativeView,
        _web: MailWebView,
    }

    impl HtmlSurface for WebKitSurface {
        fn element(&self) -> AnyElement {
            self.native.clone().into_any_element()
        }
    }
}

// ---------------------------------------------------------------------------
// The fake (tests)
// ---------------------------------------------------------------------------

/// Web views for tests and GPUI test windows, which cannot host a real
/// one: records what was created and lets a test play the platform's
/// events.
#[derive(Clone, Default)]
pub struct FakeHtmlSurfaces {
    inner: Rc<FakeInner>,
}

/// Where a fake web view's events go.
type FakeSink = Rc<dyn Fn(SurfaceEvent)>;

#[derive(Default)]
struct FakeInner {
    created: Cell<usize>,
    live: Rc<Cell<usize>>,
    /// Times a surface's element was built (it is on screen).
    drawn: Rc<Cell<usize>>,
    documents: RefCell<Vec<String>>,
    sinks: RefCell<Vec<FakeSink>>,
    /// What a click in each web view would focus.
    focus: RefCell<Vec<FocusHandle>>,
    refuse: Cell<bool>,
}

impl FakeHtmlSurfaces {
    pub fn new() -> Self {
        Self::default()
    }

    /// Install as the app's web views.
    pub fn install(&self, cx: &mut App) {
        install(Rc::new(self.clone()), cx);
    }

    /// Web views made so far.
    pub fn created(&self) -> usize {
        self.inner.created.get()
    }

    /// Web views alive now (made and not dropped).
    pub fn live(&self) -> usize {
        self.inner.live.get()
    }

    /// Times any web view's element was built (drawn).
    pub fn drawn(&self) -> usize {
        self.inner.drawn.get()
    }

    /// The documents loaded, in order of creation.
    pub fn documents(&self) -> Vec<String> {
        self.inner.documents.borrow().clone()
    }

    /// Fail every later creation (a platform without a web view).
    pub fn refuse(&self, refuse: bool) {
        self.inner.refuse.set(refuse);
    }

    /// The focus handle of the `index`th web view made (focusing it is a
    /// click into the page).
    pub fn focus_handle(&self, index: usize) -> Option<FocusHandle> {
        self.inner.focus.borrow().get(index).cloned()
    }

    /// Play `event` from the `index`th web view made.
    pub fn emit(&self, index: usize, event: SurfaceEvent) {
        let sink = self.inner.sinks.borrow().get(index).cloned();
        if let Some(sink) = sink {
            sink(event);
        }
    }
}

impl HtmlSurfaceFactory for FakeHtmlSurfaces {
    fn create(
        &self,
        document: &str,
        on_event: Box<dyn Fn(SurfaceEvent)>,
        _window: &mut Window,
        cx: &mut App,
    ) -> Option<Box<dyn HtmlSurface>> {
        if self.inner.refuse.get() {
            return None;
        }
        let inner = &self.inner;
        inner.created.set(inner.created.get() + 1);
        inner.live.set(inner.live.get() + 1);
        inner.documents.borrow_mut().push(document.to_owned());
        inner.sinks.borrow_mut().push(Rc::from(on_event));
        let focus = cx.focus_handle();
        inner.focus.borrow_mut().push(focus.clone());
        Some(Box::new(FakeSurface {
            live: inner.live.clone(),
            drawn: inner.drawn.clone(),
            focus,
        }))
    }
}

struct FakeSurface {
    live: Rc<Cell<usize>>,
    drawn: Rc<Cell<usize>>,
    focus: FocusHandle,
}

impl Drop for FakeSurface {
    fn drop(&mut self) {
        self.live.set(self.live.get() - 1);
    }
}

impl HtmlSurface for FakeSurface {
    fn element(&self) -> AnyElement {
        self.drawn.set(self.drawn.get() + 1);
        div()
            .track_focus(&self.focus)
            .size_full()
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn cid_references_become_data_uris() {
        let html = r#"<img src="cid:Logo@Example"><img src='CID:%3Cpart.2%40x%3E'>
<td style="background:url( cid:bg@x )"><img src=cid:bare@x alt=x><p>see cid:text@x</p>
<img src="cid:unknown@x">"#;
        assert_eq!(
            referenced_cids(html),
            vec!["logo@example", "part.2@x", "bg@x", "bare@x", "unknown@x"]
        );
        let cids = map(&[
            ("logo@example", "data:image/png;base64,AAA"),
            ("part.2@x", "data:image/gif;base64,BBB"),
            ("bg@x", "data:image/jpeg;base64,CCC"),
            ("bare@x", "data:image/png;base64,DDD"),
            ("text@x", "data:image/png;base64,EEE"),
        ]);
        let out = rewrite_cid_urls(html, &cids);
        assert!(
            out.contains(r#"<img src="data:image/png;base64,AAA">"#),
            "{out}"
        );
        assert!(
            out.contains("<img src='data:image/gif;base64,BBB'>"),
            "{out}"
        );
        assert!(out.contains("url( data:image/jpeg;base64,CCC )"), "{out}");
        assert!(
            out.contains("<img src=data:image/png;base64,DDD alt=x>"),
            "{out}"
        );
        // Text that merely mentions a cid: is not an image reference.
        assert!(out.contains("see cid:text@x"), "{out}");
        // No part for it: left as it was (and blocked by the policy).
        assert!(out.contains(r#"src="cid:unknown@x""#), "{out}");
        // Nothing to do.
        assert_eq!(rewrite_cid_urls("<p>plain</p>", &cids), "<p>plain</p>");
        assert_eq!(rewrite_cid_urls("cid:", &cids), "cid:");
    }

    #[test]
    fn image_parts_become_typed_data_uris() {
        assert_eq!(
            image_data_uri("image/png", b"abc").as_deref(),
            Some("data:image/png;base64,YWJj")
        );
        // Generic or missing labels are sniffed.
        let png = b"\x89PNG\r\n\x1a\nrest";
        assert!(
            image_data_uri("application/octet-stream", png)
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert!(
            image_data_uri("", b"GIF89a....")
                .unwrap()
                .starts_with("data:image/gif;base64,")
        );
        // Not a picture, or a label that would break out of the attribute.
        assert_eq!(image_data_uri("application/pdf", b"%PDF-1.4"), None);
        assert_eq!(image_data_uri("text/html", b"<script>"), None);
        assert_eq!(image_data_uri("image/png\" onerror=\"x", b"abc"), None);
    }

    #[test]
    fn the_policy_blocks_scripts_always_and_remote_loads_when_asked() {
        let off = content_security_policy(false);
        assert!(off.starts_with("default-src 'none'"));
        assert!(off.contains("script-src 'none'"));
        assert!(off.contains("img-src data:;"));
        assert!(!off.contains("http"));
        assert!(off.contains("form-action 'none'"));
        assert!(off.contains("base-uri 'none'"));
        let on = content_security_policy(true);
        assert!(on.contains("img-src data: https: http:;"));
        assert!(on.contains("script-src 'none'"));
        assert!(on.contains("frame-src 'none'"));
    }

    #[test]
    fn the_prelude_comes_first_but_after_the_doctype() {
        let cids = HashMap::new();
        let doc = prepare_document(
            "<!DOCTYPE html>\n<html><head><title>x</title></head><body>Hi</body></html>",
            &cids,
            false,
        );
        assert!(
            doc.starts_with("<!DOCTYPE html><meta http-equiv=\"Content-Security-Policy\""),
            "{doc}"
        );
        assert!(doc.ends_with("\n<html><head><title>x</title></head><body>Hi</body></html>"));
        // Comments and a BOM before the doctype stay before it.
        let doc = prepare_document("\u{feff} <!-- a --><!doctype html><p>x", &cids, true);
        assert!(
            doc.starts_with("\u{feff} <!-- a --><!doctype html><meta http-equiv"),
            "{doc}"
        );
        assert!(doc.contains("img-src data: https: http:"));
        // No doctype: first thing in the document.
        let doc = prepare_document("<p>Hello</p>", &cids, false);
        assert!(doc.starts_with("<meta http-equiv=\"Content-Security-Policy\""));
        assert!(doc.ends_with("<p>Hello</p>"));
        // Unterminated comment: nothing before the policy is lost.
        let doc = prepare_document("<!-- open", &cids, false);
        assert!(doc.contains("<!-- open"));
    }

    #[test]
    fn link_elements_go_when_remote_loads_are_off() {
        let html = "<head><LINK rel=\"preconnect\" href=\"https://t.example\">\
                    <link rel='stylesheet' href='https://x.example/a.css?a>b'/>\
                    <link\nrel=dns-prefetch href=//y.example><linkish>keep</linkish></head>\
                    <p>link text stays</p>";
        let stripped = strip_link_tags(html);
        assert_eq!(
            stripped,
            "<head><linkish>keep</linkish></head><p>link text stays</p>"
        );
        let cids = HashMap::new();
        assert!(!prepare_document(html, &cids, false).contains("preconnect"));
        assert!(prepare_document(html, &cids, true).contains("preconnect"));
        // An unterminated tag is dropped to the end.
        assert_eq!(strip_link_tags("<p>a</p><link href=\"x"), "<p>a</p>");
    }

    #[test]
    fn non_ascii_at_the_start_does_not_break_the_prelude() {
        // The ninth byte falls inside "é": no doctype, no panic.
        for html in ["<p>Olá é</p>", "abcdefgé<p>x</p>", "é", ""] {
            let doc = prepare_document(html, &HashMap::new(), true);
            assert!(doc.starts_with("<meta http-equiv=\"Content-Security-Policy\""));
            assert!(doc.ends_with(html));
        }
    }
}
