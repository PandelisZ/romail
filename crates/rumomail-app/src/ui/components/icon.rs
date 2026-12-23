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
    App, AssetSource, Hsla, IntoElement, Pixels, RenderOnce, SharedString, Transformation, Window,
    prelude::*, px, svg,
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
    Download,
    Printer,
    Folder,
    MoveTo,
    PopOut,
    Filter,
    Bell,
    Canvas,
    Link,
    AllMail,
    SharedLabel,
    Copy,
    /// The sidebar toggle (A8).
    Sidebar,
    Hourglass,
    Heading1,
    Heading2,
    Heading3,
    List,
    ListOrdered,
    Quote,
    Code,
    /// A designed page (the Designed / Readable switch).
    Layout,
    /// Plain text lines (the Designed / Readable switch).
    Text,
    /// The assistant panel's show / hide button (a panel at the right).
    AssistantPanel,
    /// A mail in its original (light) colours (the reader's dark-mode button).
    Sun,
    /// A mail darkened for dark mode (the reader's dark-mode button).
    Moon,
    /// A channel.
    Hash,
    /// A cog: the settings of one part of the window.
    Gear,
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
            IconName::Download => "Download",
            IconName::Printer => "Print",
            IconName::Folder => "Folder",
            IconName::MoveTo => "Move to",
            IconName::PopOut => "Open in new window",
            IconName::Filter => "Rules",
            IconName::Bell => "Notifications",
            IconName::Canvas => "Canvas",
            IconName::Link => "Link",
            IconName::AllMail => "All mail",
            IconName::SharedLabel => "Shared label",
            IconName::Copy => "Copy",
            IconName::Sidebar => "Sidebar",
            IconName::Hourglass => "Waiting",
            IconName::Heading1 => "Heading 1",
            IconName::Heading2 => "Heading 2",
            IconName::Heading3 => "Heading 3",
            IconName::List => "Bulleted list",
            IconName::ListOrdered => "Numbered list",
            IconName::Quote => "Quote",
            IconName::Code => "Code",
            IconName::Layout => "Designed layout",
            IconName::Text => "Text",
            IconName::AssistantPanel => "Assistant panel",
            IconName::Sun => "Original colours",
            IconName::Moon => "Darkened",
            IconName::Hash => "Channel",
            IconName::Gear => "Options",
        }
    }

    pub const ALL: [IconName; 63] = [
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
        IconName::Download,
        IconName::Printer,
        IconName::Folder,
        IconName::MoveTo,
        IconName::PopOut,
        IconName::Filter,
        IconName::Bell,
        IconName::Canvas,
        IconName::Link,
        IconName::AllMail,
        IconName::SharedLabel,
        IconName::Copy,
        IconName::Sidebar,
        IconName::Hourglass,
        IconName::Heading1,
        IconName::Heading2,
        IconName::Heading3,
        IconName::List,
        IconName::ListOrdered,
        IconName::Quote,
        IconName::Code,
        IconName::Layout,
        IconName::Text,
        IconName::AssistantPanel,
        IconName::Sun,
        IconName::Moon,
        IconName::Hash,
        IconName::Gear,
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
            IconName::Download => "icons/download.svg",
            IconName::Printer => "icons/printer.svg",
            IconName::Folder => "icons/folder.svg",
            IconName::MoveTo => "icons/move-to.svg",
            IconName::PopOut => "icons/pop-out.svg",
            IconName::Filter => "icons/filter.svg",
            IconName::Bell => "icons/bell.svg",
            IconName::Canvas => "icons/canvas.svg",
            IconName::Link => "icons/link.svg",
            IconName::AllMail => "icons/all-mail.svg",
            IconName::SharedLabel => "icons/shared-label.svg",
            IconName::Copy => "icons/copy.svg",
            IconName::Sidebar => "icons/sidebar.svg",
            IconName::Hourglass => "icons/hourglass.svg",
            IconName::Heading1 => "icons/heading-1.svg",
            IconName::Heading2 => "icons/heading-2.svg",
            IconName::Heading3 => "icons/heading-3.svg",
            IconName::List => "icons/list.svg",
            IconName::ListOrdered => "icons/list-ordered.svg",
            IconName::Quote => "icons/quote.svg",
            IconName::Code => "icons/code.svg",
            IconName::Layout => "icons/layout.svg",
            IconName::Text => "icons/text.svg",
            IconName::AssistantPanel => "icons/assistant-panel.svg",
            IconName::Sun => "icons/sun.svg",
            IconName::Moon => "icons/moon.svg",
            IconName::Hash => "icons/hash.svg",
            IconName::Gear => "icons/gear.svg",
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
            IconName::Download => {
                r#"<path d="M12 15V3"/><path d="m7 10 5 5 5-5"/><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/>"#
            }
            IconName::Printer => {
                r#"<path d="M6 9V2h12v7"/><path d="M6 18H4a2 2 0 0 1-2-2v-5a2 2 0 0 1 2-2h16a2 2 0 0 1 2 2v5a2 2 0 0 1-2 2h-2"/><rect x="6" y="14" width="12" height="8" rx="1"/>"#
            }
            IconName::Folder => {
                r#"<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2z"/>"#
            }
            IconName::MoveTo => {
                r#"<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2z"/><path d="M8 13h7"/><path d="m12 10 3 3-3 3"/>"#
            }
            IconName::PopOut => {
                r#"<path d="M15 3h6v6"/><path d="M10 14 21 3"/><path d="M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6"/>"#
            }
            IconName::Filter => r#"<path d="M22 3H2l8 9.46V19l4 2v-8.54z"/>"#,
            IconName::Bell => {
                r#"<path d="M6 8a6 6 0 0 1 12 0c0 7 3 9 3 9H3s3-2 3-9"/><path d="M10.3 21a1.94 1.94 0 0 0 3.4 0"/>"#
            }
            IconName::Canvas => {
                r#"<path d="M12 2v4"/><path d="m4.93 10.93 1.41 1.41"/><path d="M2 18h2"/><path d="M20 18h2"/><path d="m19.07 10.93-1.41 1.41"/><path d="M22 22H2"/><path d="M16 18a4 4 0 0 0-8 0"/>"#
            }
            IconName::Link => {
                r#"<path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71"/><path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71"/>"#
            }
            IconName::AllMail => {
                r#"<rect x="6" y="3" width="16" height="13" rx="2"/><path d="m22 6-8 5-8-5"/><path d="M2 8v11a2 2 0 0 0 2 2h14"/>"#
            }
            IconName::SharedLabel => {
                r#"<path d="M9 5H2v7l6.29 6.29c.94.94 2.48.94 3.42 0l3.58-3.58c.94-.94.94-2.48 0-3.42z"/><path d="M6 9h.01"/><path d="m15 5 6.3 6.3a2.4 2.4 0 0 1 0 3.4L17 19"/>"#
            }
            IconName::Copy => {
                r#"<rect x="8" y="8" width="14" height="14" rx="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/>"#
            }
            IconName::Sidebar => {
                r#"<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M9 4v16"/>"#
            }
            IconName::Hourglass => {
                r#"<path d="M5 22h14"/><path d="M5 2h14"/><path d="M17 22v-4.17a2 2 0 0 0-.59-1.42L12 12l-4.41 4.41A2 2 0 0 0 7 17.83V22"/><path d="M7 2v4.17a2 2 0 0 0 .59 1.42L12 12l4.41-4.41A2 2 0 0 0 17 6.17V2"/>"#
            }
            IconName::Heading1 => {
                r#"<path d="M4 12h8"/><path d="M4 18V6"/><path d="M12 18V6"/><path d="m17 12 3-2v8"/>"#
            }
            IconName::Heading2 => {
                r#"<path d="M4 12h8"/><path d="M4 18V6"/><path d="M12 18V6"/><path d="M21 18h-4c0-4 4-3 4-6 0-1.5-2-2.5-4-1"/>"#
            }
            IconName::Heading3 => {
                r#"<path d="M4 12h8"/><path d="M4 18V6"/><path d="M12 18V6"/><path d="M17.5 10.5c1.7-1 3.5 0 3.5 1.5a2 2 0 0 1-2 2"/><path d="M17 17.5c2 1.5 4 .3 4-1.5a2 2 0 0 0-2-2"/>"#
            }
            IconName::List => {
                r#"<path d="M3 6h.01"/><path d="M3 12h.01"/><path d="M3 18h.01"/><path d="M8 6h13"/><path d="M8 12h13"/><path d="M8 18h13"/>"#
            }
            IconName::ListOrdered => {
                r#"<path d="M10 6h11"/><path d="M10 12h11"/><path d="M10 18h11"/><path d="M4 6h1v4"/><path d="M4 10h2"/><path d="M6 18H4c0-1 2-2 2-3s-1-1.5-2-1"/>"#
            }
            IconName::Quote => {
                r#"<path d="M17 6H3"/><path d="M21 12H8"/><path d="M21 18H8"/><path d="M3 12v6"/>"#
            }
            IconName::Code => r#"<path d="m16 18 6-6-6-6"/><path d="m8 6-6 6 6 6"/>"#,
            IconName::Layout => {
                r#"<rect width="18" height="7" x="3" y="3" rx="1"/><rect width="9" height="7" x="3" y="14" rx="1"/><rect width="5" height="7" x="16" y="14" rx="1"/>"#
            }
            IconName::Text => r#"<path d="M17 6H3"/><path d="M21 12H3"/><path d="M15 18H3"/>"#,
            IconName::AssistantPanel => {
                r#"<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M15 4v16"/><path d="M8.5 8.5l.9 2.1 2.1.9-2.1.9-.9 2.1-.9-2.1-2.1-.9 2.1-.9z"/>"#
            }
            IconName::Sun => {
                r#"<circle cx="12" cy="12" r="4"/><path d="M12 2v2"/><path d="M12 20v2"/><path d="m4.93 4.93 1.41 1.41"/><path d="m17.66 17.66 1.41 1.41"/><path d="M2 12h2"/><path d="M20 12h2"/><path d="m6.34 17.66-1.41 1.41"/><path d="m19.07 4.93-1.41 1.41"/>"#
            }
            // Lucide's settings cog.
            IconName::Gear => {
                r#"<path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/>"#
            }
            IconName::Hash => {
                r#"<path d="M4 9h16"/><path d="M4 15h16"/><path d="M10 3 8 21"/><path d="m16 3-2 18"/>"#
            }
            IconName::Moon => r#"<path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z"/>"#,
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
            .map(|icon| Cow::Owned(icon.svg().into_bytes()))
            .or_else(|| crate::brand::asset(path).map(Cow::Borrowed)))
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
    transformation: Option<Transformation>,
}

impl Icon {
    pub fn new(name: IconName) -> Self {
        Self {
            name,
            size: px(16.),
            color: None,
            transformation: None,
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

    /// Scale, rotate, nudge or fade the glyph inside its box without
    /// changing layout: the motion flourishes (`motion::Flourish`) animate
    /// icons with this. The box stays square and centred (alignment rule).
    pub fn transformation(mut self, transformation: Transformation) -> Self {
        self.transformation = Some(transformation);
        self
    }
}

impl RenderOnce for Icon {
    fn render(self, window: &mut Window, _cx: &mut App) -> impl IntoElement {
        // GPUI's `svg` paints with its own text colour only; it does not
        // inherit, so resolve the surrounding text colour here.
        let color = self.color.unwrap_or_else(|| window.text_style().color);
        let icon = svg()
            .path(self.name.path())
            .size(self.size)
            .flex_none()
            .text_color(color);
        match self.transformation {
            Some(transformation) => icon.with_transformation(transformation),
            None => icon,
        }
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

    /// Every variant is in `ALL`, in declaration order, and has a spoken
    /// name: the `match` below has no wildcard, so a new variant that is not
    /// listed here does not compile.
    #[test]
    fn all_lists_every_variant_once_with_a_spoken_name() {
        fn ordinal(name: IconName) -> usize {
            use IconName::*;
            match name {
                Inbox => 0,
                Star => 1,
                StarFilled => 2,
                Send => 3,
                File => 4,
                Mail => 5,
                MailOpen => 6,
                Trash => 7,
                Archive => 8,
                Spam => 9,
                Tag => 10,
                Search => 11,
                Compose => 12,
                Reply => 13,
                ReplyAll => 14,
                Forward => 15,
                Paperclip => 16,
                Close => 17,
                Check => 18,
                ChevronDown => 19,
                ChevronRight => 20,
                Settings => 21,
                Sparkles => 22,
                Command => 23,
                Refresh => 24,
                Plus => 25,
                Clock => 26,
                Dot => 27,
                Keyboard => 28,
                Layers => 29,
                Undo => 30,
                Info => 31,
                Warning => 32,
                User => 33,
                More => 34,
                Download => 35,
                Printer => 36,
                Folder => 37,
                MoveTo => 38,
                PopOut => 39,
                Filter => 40,
                Bell => 41,
                Canvas => 42,
                Link => 43,
                AllMail => 44,
                SharedLabel => 45,
                Copy => 46,
                Sidebar => 47,
                Hourglass => 48,
                Heading1 => 49,
                Heading2 => 50,
                Heading3 => 51,
                List => 52,
                ListOrdered => 53,
                Quote => 54,
                Code => 55,
                Layout => 56,
                Text => 57,
                AssistantPanel => 58,
                Sun => 59,
                Moon => 60,
                Hash => 61,
                Gear => 62,
            }
        }
        for (ix, name) in IconName::ALL.into_iter().enumerate() {
            assert_eq!(ordinal(name), ix, "{name:?} is out of place in ALL");
            assert!(!name.spoken().is_empty());
        }
        // One meaning per icon (A24): the new glyphs each read differently.
        let spoken: HashSet<&str> = [
            IconName::Download,
            IconName::Printer,
            IconName::MoveTo,
            IconName::PopOut,
            IconName::Filter,
            IconName::Bell,
            IconName::Canvas,
            IconName::Link,
            IconName::AllMail,
            IconName::SharedLabel,
            IconName::Layers,
            IconName::Archive,
        ]
        .into_iter()
        .map(IconName::spoken)
        .collect();
        assert_eq!(spoken.len(), 12);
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
