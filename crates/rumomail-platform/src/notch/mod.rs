//! The notch popup (requirement H): a Dynamic-Island-style panel that grows
//! out of the camera housing of a MacBook's built-in display, or a pill at
//! top centre under the menu bar on displays without a notch.
//!
//! * [`layout`] — geometry, a pure function of screen metrics.
//! * [`presentation`] — what the popup says, a pure function of the request.
//! * [`NotchPanel`] (macOS) — the AppKit panel: borderless, non-activating,
//!   above the menu bar, on all Spaces, never key or main, so it cannot take
//!   keyboard focus.

pub mod layout;
#[cfg(target_os = "macos")]
mod panel;

#[cfg(target_os = "macos")]
pub use panel::{NotchPanel, PANEL_LEVEL, PanelFacts, Placement, panel_facts, screen_metrics};

use layout::ContentSize;
use rumomail_core::otp::OneTimeCode;
use rumomail_core::platform::{NotchContent, NotchRequest};

#[cfg(not(target_os = "macos"))]
pub use unavailable::NotchPanel;

#[cfg(not(target_os = "macos"))]
mod unavailable {
    use super::NotchRequest;
    use rumomail_core::event::EventBus;
    use rumomail_core::platform::{Clipboard, NotchPresenter, PlatformEvent};
    use rumomail_core::{Error, Result};
    use std::sync::Arc;

    pub struct NotchPanel;

    impl NotchPanel {
        pub fn new(_: Arc<EventBus<PlatformEvent>>) -> Self {
            Self
        }

        pub fn with_clipboard(self, _: Arc<dyn Clipboard>) -> Self {
            self
        }
    }

    impl NotchPresenter for NotchPanel {
        fn show(&self, _: &NotchRequest) -> Result<()> {
            Err(Error::Io(
                "the notch popup is only available on macOS".into(),
            ))
        }

        fn dismiss(&self) {}
    }
}

/// Which glyph the popup shows in its coloured tile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Glyph {
    /// A one-time code.
    Key,
    /// New mail.
    Envelope,
}

impl Glyph {
    /// SF Symbol name.
    pub fn symbol(self) -> &'static str {
        match self {
            Glyph::Key => "key.fill",
            Glyph::Envelope => "envelope.fill",
        }
    }
}

/// The text of a popup, ready to draw. Everything is single-line plain text.
#[derive(Clone, PartialEq, Eq)]
pub enum Body {
    /// Large monospaced code with a status on the right.
    Code {
        /// The code grouped for reading (`493 817`).
        text: String,
        /// "Copied" or the hint to click.
        status: &'static str,
        copied: bool,
    },
    /// Subject and snippet of a new message.
    Mail { subject: String, snippet: String },
}

/// What the popup shows.
#[derive(Clone, PartialEq, Eq)]
pub struct Presentation {
    pub glyph: Glyph,
    /// Service name (codes) or sender (mail).
    pub title: String,
    /// Account alias, shown next to the title.
    pub caption: String,
    pub body: Body,
    /// Account colour as sRGB components in 0..=1.
    pub accent: (u8, u8, u8),
}

/// The code text never appears in `Debug` output.
impl std::fmt::Debug for Presentation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Presentation")
            .field("glyph", &self.glyph)
            .field("title", &self.title)
            .field("caption", &self.caption)
            .finish_non_exhaustive()
    }
}

pub const STATUS_COPIED: &str = "Copied";
pub const STATUS_CLICK_TO_COPY: &str = "Click to copy";

/// Content area of a one-time-code popup, in points.
pub const CODE_CONTENT: ContentSize = ContentSize {
    width: 372.0,
    height: 72.0,
};
/// Content area of a new-mail popup.
pub const MAIL_CONTENT: ContentSize = ContentSize {
    width: 392.0,
    height: 80.0,
};

/// Accent used when the account colour cannot be parsed.
pub const DEFAULT_ACCENT: (u8, u8, u8) = (0x4a, 0x86, 0xe8);

impl Presentation {
    pub fn content_size(&self) -> ContentSize {
        match self.body {
            Body::Code { .. } => CODE_CONTENT,
            Body::Mail { .. } => MAIL_CONTENT,
        }
    }
}

/// Turn a request into what is drawn. Untrusted text is cleaned (one line,
/// no control characters, bounded).
pub fn presentation(request: &NotchRequest) -> Presentation {
    let clean = crate::notifications::clean;
    let caption = clean(&request.account_label, 28);
    let accent = parse_hex_color(&request.account_color).unwrap_or(DEFAULT_ACCENT);
    match &request.content {
        NotchContent::OneTimeCode { code, copied } => Presentation {
            glyph: Glyph::Key,
            title: code
                .service
                .as_deref()
                .map(|s| clean(s, 32))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "Verification code".to_owned()),
            caption,
            body: Body::Code {
                text: display_code(code),
                status: if *copied {
                    STATUS_COPIED
                } else {
                    STATUS_CLICK_TO_COPY
                },
                copied: *copied,
            },
            accent,
        },
        NotchContent::NewMail {
            sender,
            subject,
            snippet,
        } => Presentation {
            glyph: Glyph::Envelope,
            title: {
                let sender = clean(sender, 48);
                if sender.is_empty() {
                    "New mail".to_owned()
                } else {
                    sender
                }
            },
            caption,
            body: Body::Mail {
                subject: clean(subject, 90),
                snippet: clean(snippet, 110),
            },
            accent,
        },
    }
}

/// The code as shown in the popup: digit-only codes of 6, 8 or 9 digits are
/// grouped for reading (`493 817`, `4820 1937`, `204 817 395`); anything
/// else is shown as the mail wrote it, cleaned up.
pub fn display_code(code: &OneTimeCode) -> String {
    let compact = &code.code;
    if compact.bytes().all(|b| b.is_ascii_digit()) {
        let group = match compact.len() {
            6 | 9 => Some(3),
            8 => Some(4),
            _ => None,
        };
        if let Some(group) = group {
            return compact
                .as_bytes()
                .chunks(group)
                .map(|c| std::str::from_utf8(c).unwrap_or_default())
                .collect::<Vec<_>>()
                .join(" ");
        }
        return compact.clone();
    }
    // Alphanumeric: keep the mail's own grouping ("G7K-2QX") when it is
    // sane, otherwise the compact form.
    let display: String = code
        .display
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | ' '))
        .take(16)
        .collect();
    let display = display.trim();
    if display.is_empty() {
        compact.chars().take(16).collect()
    } else {
        display.to_owned()
    }
}

/// Parse `#rrggbb` (or `rrggbb`, or `#rgb`).
pub fn parse_hex_color(color: &str) -> Option<(u8, u8, u8)> {
    let hex = color.trim().trim_start_matches('#');
    if !hex.is_ascii() {
        return None;
    }
    match hex.len() {
        6 => {
            let v = u32::from_str_radix(hex, 16).ok()?;
            Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
        }
        3 => {
            let v = u16::from_str_radix(hex, 16).ok()?;
            let expand = |n: u16| ((n & 0xf) * 17) as u8;
            Some((expand(v >> 8), expand(v >> 4), expand(v)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rumomail_core::ids::{AccountId, MessageId, ThreadKey};

    fn code(code: &str, display: &str, service: Option<&str>) -> OneTimeCode {
        OneTimeCode {
            code: code.into(),
            display: display.into(),
            service: service.map(str::to_owned),
            confidence: 95,
        }
    }

    fn request(content: NotchContent) -> NotchRequest {
        NotchRequest {
            content,
            account_label: "Work".into(),
            account_color: "#34a853".into(),
            thread: ThreadKey::new(AccountId(1), "t"),
            message_id: MessageId::new("m"),
            duration_ms: 6000,
        }
    }

    #[test]
    fn codes_are_grouped_for_reading() {
        assert_eq!(display_code(&code("493817", "493817", None)), "493 817");
        assert_eq!(
            display_code(&code("48201937", "4820 1937", None)),
            "4820 1937"
        );
        assert_eq!(
            display_code(&code("204817395", "204-817-395", None)),
            "204 817 395"
        );
        assert_eq!(display_code(&code("4821", "4821", None)), "4821");
        assert_eq!(display_code(&code("60417", "60417", None)), "60417");
        assert_eq!(display_code(&code("G7K2QX", "G7K-2QX", None)), "G7K-2QX");
        assert_eq!(display_code(&code("G7K2QX", "G7K2QX", None)), "G7K2QX");
        // A hostile display string cannot smuggle markup or length in.
        assert_eq!(
            display_code(&code("AB12CD", "<b>\u{202e}AB12CD</b>", None)),
            "bAB12CDb"
        );
        assert_eq!(display_code(&code("AB12CD", "\n\n", None)), "AB12CD");
    }

    #[test]
    fn code_presentation() {
        let p = presentation(&request(NotchContent::OneTimeCode {
            code: code("493817", "493817", Some("GitHub")),
            copied: true,
        }));
        assert_eq!(p.glyph, Glyph::Key);
        assert_eq!(p.title, "GitHub");
        assert_eq!(p.caption, "Work");
        assert_eq!(p.accent, (0x34, 0xa8, 0x53));
        // (`Body` deliberately has no `Debug`: it holds the code.)
        assert!(
            p.body
                == Body::Code {
                    text: "493 817".into(),
                    status: STATUS_COPIED,
                    copied: true
                }
        );
        assert_eq!(p.content_size(), CODE_CONTENT);
        // Debug of the presentation has no code.
        assert!(!format!("{p:?}").contains("493"));

        let p = presentation(&request(NotchContent::OneTimeCode {
            code: code("493817", "493817", None),
            copied: false,
        }));
        assert_eq!(p.title, "Verification code");
        assert!(matches!(
            p.body,
            Body::Code {
                status: STATUS_CLICK_TO_COPY,
                copied: false,
                ..
            }
        ));
    }

    #[test]
    fn mail_presentation_cleans_untrusted_text() {
        let mut r = request(NotchContent::NewMail {
            sender: "Grace\nHopper\u{202e}".into(),
            subject: "S".repeat(500),
            snippet: "line one\r\nline two".into(),
        });
        r.account_color = "not a colour".into();
        let p = presentation(&r);
        assert_eq!(p.glyph, Glyph::Envelope);
        assert_eq!(p.title, "Grace Hopper");
        assert_eq!(p.accent, DEFAULT_ACCENT);
        let Body::Mail { subject, snippet } = &p.body else {
            panic!("mail body expected");
        };
        assert!(subject.chars().count() <= 90);
        assert_eq!(snippet, "line one line two");
        assert_eq!(p.content_size(), MAIL_CONTENT);

        let p = presentation(&request(NotchContent::NewMail {
            sender: String::new(),
            subject: String::new(),
            snippet: String::new(),
        }));
        assert_eq!(p.title, "New mail");
    }

    #[test]
    fn hex_colours() {
        assert_eq!(parse_hex_color("#4a86e8"), Some((0x4a, 0x86, 0xe8)));
        assert_eq!(parse_hex_color("FFFFFF"), Some((255, 255, 255)));
        assert_eq!(parse_hex_color("#f80"), Some((255, 136, 0)));
        assert_eq!(parse_hex_color(" #000000 "), Some((0, 0, 0)));
        for bad in ["", "#12", "#12345g", "#1234567", "ééé", "rgb(1,2,3)"] {
            assert_eq!(parse_hex_color(bad), None, "{bad:?}");
        }
    }
}
