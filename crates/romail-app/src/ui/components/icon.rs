//! Monochrome line icons, embedded as SVG and tinted with the text colour.
//!
//! ```text
//! Icon::new(IconName::Archive)                 // 16 px, current text colour
//! Icon::new(IconName::Star).size(px(14.)).color(theme.star)
//! ```
//!
//! Icons are drawn on a 24-unit grid with a 2-unit round stroke (Lucide
//! conventions) and rasterised by GPUI as alpha masks, so any colour works.
//! To add one: add a variant, give it a body in [`IconName::body`] and list it
//! in [`IconName::ALL`].

use gpui::{
    App, AssetSource, Hsla, IntoElement, Pixels, RenderOnce, SharedString, Window, prelude::*, px,
    svg,
};
use std::borrow::Cow;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IconName {
    Inbox,
    Star,
    StarFilled,
    Send,
    File,
    Mail,
    MailOpen,
    Trash,
    Archive,
    Spam,
    Tag,
    Search,
    Compose,
    Reply,
    ReplyAll,
    Forward,
    Paperclip,
    Close,
    Check,
    ChevronDown,
    ChevronRight,
    Settings,
    Sparkles,
    Command,
    Refresh,
    Plus,
    Clock,
    Dot,
    Keyboard,
    Layers,
    Undo,
    Info,
    Warning,
    User,
    More,
}

impl IconName {
    /// What an icon-only control is called when nothing better was given.
    pub fn spoken(self) -> &'static str {
        match self {
            IconName::Inbox => "Inbox",
            IconName::Star | IconName::StarFilled => "Star",
            IconName::Send => "Send",
            IconName::File => "File",
            IconName::Mail => "Mail",
            IconName::MailOpen => "Read",
            IconName::Trash => "Trash",
            IconName::Archive => "Archive",
            IconName::Spam => "Spam",
            IconName::Tag => "Label",
            IconName::Search => "Search",
            IconName::Compose => "Compose",
            IconName::Reply => "Reply",
            IconName::ReplyAll => "Reply all",
            IconName::Forward => "Forward",
            IconName::Paperclip => "Attachment",
            IconName::Close => "Close",
            IconName::Check => "Done",
            IconName::ChevronDown => "Collapse",
            IconName::ChevronRight => "Expand",
            IconName::Settings => "Settings",
            IconName::Sparkles => "Assistant",
            IconName::Command => "Commands",
            IconName::Refresh => "Refresh",
            IconName::Plus => "Add",
            IconName::Clock => "Snooze",
            IconName::Dot => "Marker",
            IconName::Keyboard => "Keyboard",
            IconName::Layers => "Move",
            IconName::Undo => "Undo",
            IconName::Info => "Information",
            IconName::Warning => "Warning",
            IconName::User => "Contact",
            IconName::More => "More",
        }
    }

    pub const ALL: [IconName; 35] = [
        IconName::Inbox,
        IconName::Star,
        IconName::StarFilled,
        IconName::Send,
        IconName::File,
        IconName::Mail,
        IconName::MailOpen,
        IconName::Trash,
        IconName::Archive,
        IconName::Spam,
        IconName::Tag,
        IconName::Search,
        IconName::Compose,
        IconName::Reply,
        IconName::ReplyAll,
        IconName::Forward,
        IconName::Paperclip,
        IconName::Close,
        IconName::Check,
        IconName::ChevronDown,
        IconName::ChevronRight,
        IconName::Settings,
        IconName::Sparkles,
        IconName::Command,
        IconName::Refresh,
        IconName::Plus,
        IconName::Clock,
        IconName::Dot,
        IconName::Keyboard,
        IconName::Layers,
        IconName::Undo,
        IconName::Info,
        IconName::Warning,
        IconName::User,
        IconName::More,
    ];

    /// Asset path served by [`Assets`]; a `&'static str`, so building an icon
    /// element allocates nothing.
    pub fn path(self) -> &'static str {
        match self {
            IconName::Inbox => "icons/inbox.svg",
            IconName::Star => "icons/star.svg",
            IconName::StarFilled => "icons/star-filled.svg",
            IconName::Send => "icons/send.svg",
            IconName::File => "icons/file.svg",
            IconName::Mail => "icons/mail.svg",
            IconName::MailOpen => "icons/mail-open.svg",
            IconName::Trash => "icons/trash.svg",
            IconName::Archive => "icons/archive.svg",
            IconName::Spam => "icons/spam.svg",
            IconName::Tag => "icons/tag.svg",
            IconName::Search => "icons/search.svg",
            IconName::Compose => "icons/compose.svg",
            IconName::Reply => "icons/reply.svg",
            IconName::ReplyAll => "icons/reply-all.svg",
            IconName::Forward => "icons/forward.svg",
            IconName::Paperclip => "icons/paperclip.svg",
            IconName::Close => "icons/close.svg",
            IconName::Check => "icons/check.svg",
            IconName::ChevronDown => "icons/chevron-down.svg",
            IconName::ChevronRight => "icons/chevron-right.svg",
            IconName::Settings => "icons/settings.svg",
            IconName::Sparkles => "icons/sparkles.svg",
            IconName::Command => "icons/command.svg",
            IconName::Refresh => "icons/refresh.svg",
            IconName::Plus => "icons/plus.svg",
            IconName::Clock => "icons/clock.svg",
            IconName::Dot => "icons/dot.svg",
            IconName::Keyboard => "icons/keyboard.svg",
            IconName::Layers => "icons/layers.svg",
            IconName::Undo => "icons/undo.svg",
            IconName::Info => "icons/info.svg",
            IconName::Warning => "icons/warning.svg",
            IconName::User => "icons/user.svg",
            IconName::More => "icons/more.svg",
        }
    }

    /// The SVG elements inside the 24×24 stroke-styled root.
    fn body(self) -> &'static str {
        match self {
            IconName::Inbox => {
                r#"<path d="M22 12h-6l-2 3h-4l-2-3H2"/><path d="M5.45 5.11 2 12v6a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2v-6l-3.45-6.89A2 2 0 0 0 16.76 4H7.24a2 2 0 0 0-1.79 1.11z"/>"#
            }
            IconName::Star => {
                r#"<path d="M12 2.5l2.94 5.96 6.56.96-4.75 4.63 1.12 6.55L12 17.5l-5.87 3.1 1.12-6.55L2.5 9.42l6.56-.96z"/>"#
            }
            IconName::StarFilled => {
                r#"<path fill="black" d="M12 2.5l2.94 5.96 6.56.96-4.75 4.63 1.12 6.55L12 17.5l-5.87 3.1 1.12-6.55L2.5 9.42l6.56-.96z"/>"#
            }
            IconName::Send => r#"<path d="M21.5 2.5 11 13"/><path d="M21.5 2.5 15 21l-4-8-8-4z"/>"#,
            IconName::File => {
                r#"<path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"/><path d="M14 2v6h6"/>"#
            }
            IconName::Mail => {
                r#"<rect x="2" y="4" width="20" height="16" rx="2"/><path d="m22 7-10 6L2 7"/>"#
            }
            IconName::MailOpen => {
                r#"<path d="M21.2 8.4c.5.38.8.97.8 1.6v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V10a2 2 0 0 1 .8-1.6l8-6a2 2 0 0 1 2.4 0z"/><path d="m22 10-8.97 5.7a1.94 1.94 0 0 1-2.06 0L2 10"/>"#
            }
            IconName::Trash => {
                r#"<path d="M3 6h18"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/><path d="M10 11v6"/><path d="M14 11v6"/>"#
            }
            IconName::Archive => {
                r#"<rect x="2" y="3" width="20" height="5" rx="1"/><path d="M4 8v11a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8"/><path d="M10 12h4"/>"#
            }
            IconName::Spam => {
                r#"<path d="M7.86 2h8.28L22 7.86v8.28L16.14 22H7.86L2 16.14V7.86z"/><path d="M12 8v4"/><path d="M12 16h.01"/>"#
            }
            IconName::Tag => {
                r#"<path d="M12.59 2.59A2 2 0 0 0 11.17 2H4a2 2 0 0 0-2 2v7.17a2 2 0 0 0 .59 1.42l8.7 8.7a2.43 2.43 0 0 0 3.42 0l6.58-6.58a2.43 2.43 0 0 0 0-3.42z"/><circle cx="7.5" cy="7.5" r="1"/>"#
            }
            IconName::Search => r#"<circle cx="11" cy="11" r="7"/><path d="m21 21-4.3-4.3"/>"#,
            IconName::Compose => {
                r#"<path d="M12 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"/><path d="M18.4 2.6a2.12 2.12 0 0 1 3 3L12 15l-4 1 1-4z"/>"#
            }
            IconName::Reply => r#"<path d="m9 17-5-5 5-5"/><path d="M20 18v-2a4 4 0 0 0-4-4H4"/>"#,
            IconName::ReplyAll => {
                r#"<path d="m7 17-5-5 5-5"/><path d="m12 17-5-5 5-5"/><path d="M22 18v-2a4 4 0 0 0-4-4H7"/>"#
            }
            IconName::Forward => {
                r#"<path d="m15 17 5-5-5-5"/><path d="M4 18v-2a4 4 0 0 1 4-4h12"/>"#
            }
            IconName::Paperclip => {
                r#"<path d="m21.44 11.05-9.19 9.19a6 6 0 0 1-8.49-8.49l8.57-8.57A4 4 0 1 1 18 8.84l-8.59 8.57a2 2 0 0 1-2.83-2.83l8.49-8.48"/>"#
            }
            IconName::Close => r#"<path d="M18 6 6 18"/><path d="m6 6 12 12"/>"#,
            IconName::Check => r#"<path d="M20 6 9 17l-5-5"/>"#,
            IconName::ChevronDown => r#"<path d="m6 9 6 6 6-6"/>"#,
            IconName::ChevronRight => r#"<path d="m9 18 6-6-6-6"/>"#,
            IconName::Settings => {
                r#"<path d="M20 7h-9"/><path d="M14 17H5"/><circle cx="17" cy="17" r="3"/><circle cx="7" cy="7" r="3"/>"#
            }
            IconName::Sparkles => {
                r#"<path d="M10 3l1.9 5.1L17 10l-5.1 1.9L10 17l-1.9-5.1L3 10l5.1-1.9z"/><path d="M19 3v4"/><path d="M21 5h-4"/><path d="M19 17v4"/><path d="M21 19h-4"/>"#
            }
            IconName::Command if cfg!(windows) => IconName::Keyboard.body(),
            IconName::Command => {
                r#"<path d="M15 6v12a3 3 0 1 0 3-3H6a3 3 0 1 0 3 3V6a3 3 0 1 0-3 3h12a3 3 0 1 0-3-3"/>"#
            }
            IconName::Refresh => {
                r#"<path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/><path d="M21 3v5h-5"/><path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/><path d="M8 16H3v5"/>"#
            }
            IconName::Plus => r#"<path d="M5 12h14"/><path d="M12 5v14"/>"#,
            IconName::Clock => r#"<circle cx="12" cy="12" r="10"/><path d="M12 6v6l4 2"/>"#,
            IconName::Dot => r#"<circle cx="12" cy="12" r="5" fill="black" stroke="none"/>"#,
            IconName::Keyboard => {
                r#"<rect x="2" y="5" width="20" height="14" rx="2"/><path d="M6 9h.01"/><path d="M10 9h.01"/><path d="M14 9h.01"/><path d="M18 9h.01"/><path d="M6 13h.01"/><path d="M18 13h.01"/><path d="M8 16h8"/><path d="M10 13h.01"/><path d="M14 13h.01"/>"#
            }
            IconName::Layers => {
                r#"<path d="m12.83 2.18a2 2 0 0 0-1.66 0L2.6 6.08a1 1 0 0 0 0 1.83l8.58 3.91a2 2 0 0 0 1.66 0l8.58-3.9a1 1 0 0 0 0-1.83z"/><path d="m22 12-9.17 4.17a2 2 0 0 1-1.66 0L2 12"/><path d="m22 17-9.17 4.17a2 2 0 0 1-1.66 0L2 17"/>"#
            }
            IconName::Undo => {
                r#"<path d="M3 7v6h6"/><path d="M21 17a9 9 0 0 0-9-9 9 9 0 0 0-6 2.3L3 13"/>"#
            }
            IconName::Info => {
                r#"<circle cx="12" cy="12" r="10"/><path d="M12 16v-4"/><path d="M12 8h.01"/>"#
            }
            IconName::Warning => {
                r#"<path d="m21.73 18-8-14a2 2 0 0 0-3.46 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3"/><path d="M12 9v4"/><path d="M12 17h.01"/>"#
            }
            IconName::User => {
                r#"<path d="M19 21v-2a4 4 0 0 0-4-4H9a4 4 0 0 0-4 4v2"/><circle cx="12" cy="7" r="4"/>"#
            }
            IconName::More => {
                r#"<circle cx="12" cy="12" r="1"/><circle cx="19" cy="12" r="1"/><circle cx="5" cy="12" r="1"/>"#
            }
        }
    }

    /// The complete SVG document for this icon.
    pub fn svg(self) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="black" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">{}</svg>"#,
            self.body()
        )
    }
}

/// GPUI asset source serving the embedded icons under `icons/<name>.svg`.
/// Installed with `Application::with_assets(Assets)` in `app::run`. GPUI caches
/// the rasterised result per (path, size), so an icon costs one lookup a frame.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(IconName::ALL
            .into_iter()
            .find(|icon| icon.path() == path)
            .map(|icon| Cow::Owned(icon.svg().into_bytes())))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(IconName::ALL
            .into_iter()
            .map(IconName::path)
            .filter(|p| p.starts_with(path))
            .map(SharedString::from)
            .collect())
    }
}

/// An icon element. Defaults: 16 px, inherits the text colour.
#[derive(IntoElement)]
pub struct Icon {
    name: IconName,
    size: Pixels,
    color: Option<Hsla>,
}

impl Icon {
    pub fn new(name: IconName) -> Self {
        Self {
            name,
            size: px(16.),
            color: None,
        }
    }

    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }

    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
}

impl RenderOnce for Icon {
    fn render(self, window: &mut Window, _cx: &mut App) -> impl IntoElement {
        // GPUI's `svg` paints with its own text colour only; it does not
        // inherit, so resolve the surrounding text colour here.
        let color = self.color.unwrap_or_else(|| window.text_style().color);
        svg()
            .path(self.name.path())
            .size(self.size)
            .flex_none()
            .text_color(color)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_icon_is_a_distinct_well_formed_svg() {
        let mut seen = HashSet::new();
        for name in IconName::ALL {
            let svg = name.svg();
            assert!(svg.starts_with("<svg ") && svg.ends_with("</svg>"));
            // Balanced quotes and tags: cheap well-formedness checks that
            // catch a truncated path string.
            assert_eq!(svg.matches('"').count() % 2, 0, "{name:?}");
            assert_eq!(
                svg.matches('<').count(),
                svg.matches('>').count(),
                "{name:?}"
            );
            assert!(seen.insert(name.body()), "{name:?} duplicates another icon");
        }
        assert_eq!(seen.len(), IconName::ALL.len());
    }

    #[test]
    fn assets_serve_every_icon_by_path() {
        for name in IconName::ALL {
            let bytes = Assets.load(name.path()).unwrap().expect("icon is served");
            assert_eq!(bytes.as_ref(), name.svg().as_bytes());
        }
        assert!(Assets.load("icons/nope.svg").unwrap().is_none());
        assert_eq!(Assets.list("icons/").unwrap().len(), IconName::ALL.len());
    }
}
