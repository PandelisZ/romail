//! **Full HTML mail** ("Show emails as designed", `[reading] full_html`).
//!
//! The opt-in mode that shows an HTML message with a real web engine,
//! exactly as its sender laid it out. Off by default: the reader's own
//! readable renderer (`romail-gmail` `mime::render`) stays the default and
//! the fallback.
//!
//! * [`policy`] (pure): what the web view may navigate to (only the
//!   initial load of the message; a link click is cancelled and handed
//!   to the app to open in the browser), which context-menu items stay,
//!   and how the content is measured and fitted to the reading column.
//! * `MailWebView` (macOS only): a locked-down `WKWebView` the app embeds
//!   through GPUI's `NativeView`. JavaScript off, a non-persistent website
//!   data store per message, no navigation, no pop-ups, no downloads, no
//!   link previews, light appearance (mail designed for white stays on
//!   white). What the document may load (remote images or nothing) is the
//!   document's own Content-Security-Policy, which the app writes
//!   (`romail-app` `reader::designed::prepare_document`).
//!
//! Every other platform has no web view here: [`available`] is `false` and
//! the app keeps the readable renderer (the setting is hidden).

pub mod policy;

#[cfg(target_os = "macos")]
mod mac;

#[cfg(target_os = "macos")]
pub use mac::MailWebView;

/// What a web view reports to the app. Delivered on the main thread, from
/// inside AppKit callbacks: the receiver must not re-enter the web view
/// synchronously (queue it).
#[derive(Clone, Debug, PartialEq)]
pub enum WebViewEvent {
    /// The content's height in points at the view's current width (and
    /// zoom), once loaded and again after every width change.
    ContentHeight(f64),
    /// The user activated a link: open it outside (it was not followed).
    OpenLink(String),
    /// The web content process ended or the load failed: show the
    /// readable view instead.
    Failed(String),
}

/// Whether this platform can show full HTML at all.
pub const fn available() -> bool {
    cfg!(target_os = "macos")
}
