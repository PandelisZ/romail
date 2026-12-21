//! Accessibility: how RumoMail describes itself to VoiceOver and other
//! assistive clients.
//!
//! GPUI builds an AccessKit tree from the elements of a frame and hands it to
//! the macOS adapter, which serves `NSAccessibility`. An element is in that
//! tree only when it has **both** an id and a role; plain strings are not.
//! This module is the small vocabulary the views use so that they agree on
//! roles:
//!
//! * [`Accessible::a11y`] — give a `div` an id, a role and a name;
//! * [`Accessible::a11y_text`] / [`text`] — a piece of static text;
//! * [`Accessible::a11y_heading`] — a heading with a level;
//! * [`live`] — mark an element as a live region (its name is spoken when it
//!   appears or changes): toasts use it;
//! * [`announce`] — speak a sentence that has no element of its own (new
//!   mail). [`Announcer`] is the view that carries it.
//!
//! Cost when no assistive client is attached: GPUI skips node building
//! entirely (`Window::is_a11y_active` is false), so what remains is the
//! `SharedString` clones for the names. Names that need formatting per row
//! are therefore prepared with the row (see `thread_list::row`) or behind
//! `window.is_a11y_active()`.
//!
//! Ids matter: the id path of a node must be unique in a frame (GPUI panics
//! on a duplicate in debug builds while a client is attached, and drops the
//! second node in release builds) and stable across frames.

use gpui::{
    App, AppContext as _, Context, Div, ElementId, Entity, Global, IntoElement, Render, Role,
    SharedString, Stateful, StatefulInteractiveElement, Task, Text, Window, accesskit, div,
    prelude::*,
};
use std::time::Duration;

/// Shorthands on a bare `div()`.
pub trait Accessible {
    /// An element with a role and an accessible name.
    fn a11y(
        self,
        id: impl Into<ElementId>,
        role: Role,
        label: impl Into<SharedString>,
    ) -> Stateful<Div>;
    /// Static text whose visible string is drawn by the caller's children.
    fn a11y_text(self, id: impl Into<ElementId>, text: impl Into<SharedString>) -> Stateful<Div>;
    /// A heading (`level` 1 is the title of a pane or dialog).
    fn a11y_heading(
        self,
        id: impl Into<ElementId>,
        level: usize,
        text: impl Into<SharedString>,
    ) -> Stateful<Div>;
}

impl Accessible for Div {
    fn a11y(
        self,
        id: impl Into<ElementId>,
        role: Role,
        label: impl Into<SharedString>,
    ) -> Stateful<Div> {
        self.id(id).role(role).aria_label(label)
    }

    fn a11y_text(self, id: impl Into<ElementId>, text: impl Into<SharedString>) -> Stateful<Div> {
        self.a11y(id, Role::Label, text)
    }

    fn a11y_heading(
        self,
        id: impl Into<ElementId>,
        level: usize,
        text: impl Into<SharedString>,
    ) -> Stateful<Div> {
        self.a11y(id, Role::Heading, text).aria_level(level)
    }
}

/// A string that is drawn and also read: the accessible form of
/// `.child("…")`. `id` must be unique among the siblings under the nearest
/// ancestor with an id.
pub fn text(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Text {
    Text::new(id.into(), text.into())
}

/// Make `element` a live region: assistive technology speaks its name when
/// it appears and whenever the name changes. The element needs a role and an
/// `aria_label`. `assertive` interrupts what is being spoken (errors).
pub fn live<E: StatefulInteractiveElement>(element: E, assertive: bool) -> E {
    element.a11y_synthetic_children(move |builder| {
        builder.parent_node().set_live(if assertive {
            accesskit::Live::Assertive
        } else {
            accesskit::Live::Polite
        });
    })
}

/// How long a spoken sentence stays in the tree. Long enough for the
/// adapter to have delivered it, short enough not to be found again as
/// stale text by someone exploring the window.
const ANNOUNCEMENT_LIFETIME: Duration = Duration::from_secs(8);

/// The invisible live region behind [`announce`]. One per application; the
/// shell draws it.
pub struct Announcer {
    sequence: u64,
    current: Option<(SharedString, bool)>,
    last: Option<SharedString>,
    _clear: Option<Task<()>>,
}

struct GlobalAnnouncer(Entity<Announcer>);
impl Global for GlobalAnnouncer {}

impl Announcer {
    /// Create the announcer and make it the target of [`announce`].
    pub fn install(cx: &mut App) -> Entity<Announcer> {
        let announcer = cx.new(|_| Announcer {
            sequence: 0,
            current: None,
            last: None,
            _clear: None,
        });
        cx.set_global(GlobalAnnouncer(announcer.clone()));
        announcer
    }

    fn say(&mut self, text: SharedString, assertive: bool, cx: &mut Context<Self>) {
        // A new node every time, so the same sentence is spoken again.
        self.sequence += 1;
        self.last = Some(text.clone());
        self.current = Some((text, assertive));
        let sequence = self.sequence;
        self._clear = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(ANNOUNCEMENT_LIFETIME).await;
            this.update(cx, |this, cx| {
                if this.sequence == sequence {
                    this.current = None;
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    /// The sentence in the live region right now.
    pub fn current(&self) -> Option<&SharedString> {
        self.current.as_ref().map(|(text, _)| text)
    }

    /// The most recent sentence, also after it left the tree.
    pub fn last(&self) -> Option<&SharedString> {
        self.last.as_ref()
    }
}

impl Render for Announcer {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        // No size and no paint: it exists for the accessibility tree only.
        div()
            .absolute()
            .size_0()
            .children(self.current.as_ref().map(|(text, assertive)| {
                live(
                    div().a11y(
                        ("announcement", self.sequence as usize),
                        Role::Status,
                        text.clone(),
                    ),
                    *assertive,
                )
            }))
    }
}

/// Have assistive technology speak `text` (politely: after what it is
/// saying). Does nothing visible, and nothing at all when no announcer is
/// installed. Never pass secrets: one-time codes are announced as "copied",
/// not by value.
pub fn announce(text: impl Into<SharedString>, cx: &mut App) {
    say(text.into(), false, cx);
}

/// Like [`announce`], interrupting current speech. For failures.
pub fn announce_now(text: impl Into<SharedString>, cx: &mut App) {
    say(text.into(), true, cx);
}

fn say(text: SharedString, assertive: bool, cx: &mut App) {
    let Some(announcer) = cx.try_global::<GlobalAnnouncer>().map(|g| g.0.clone()) else {
        return;
    };
    announcer.update(cx, |announcer, cx| announcer.say(text, assertive, cx));
}

/// The announcer installed by the shell, for tests.
pub fn announcer(cx: &App) -> Option<Entity<Announcer>> {
    cx.try_global::<GlobalAnnouncer>().map(|g| g.0.clone())
}

// ---------------------------------------------------------------------------
// Readable colour text (A17)
// ---------------------------------------------------------------------------

/// WCAG relative luminance of an opaque colour.
pub fn relative_luminance(color: gpui::Hsla) -> f32 {
    let rgba = gpui::Rgba::from(color);
    let channel = |c: f32| {
        if c <= 0.039_28 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(rgba.r) + 0.7152 * channel(rgba.g) + 0.0722 * channel(rgba.b)
}

/// WCAG contrast ratio of two opaque colours (1..=21).
pub fn contrast_ratio(a: gpui::Hsla, b: gpui::Hsla) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// `top` painted over the opaque `bottom` (selection fills are translucent).
pub fn composite(top: gpui::Hsla, bottom: gpui::Hsla) -> gpui::Hsla {
    let (t, b) = (gpui::Rgba::from(top), gpui::Rgba::from(bottom));
    let a = top.a.clamp(0., 1.);
    let mix = |x: f32, y: f32| x * a + y * (1. - a);
    gpui::Hsla::from(gpui::Rgba {
        r: mix(t.r, b.r),
        g: mix(t.g, b.g),
        b: mix(t.b, b.b),
        a: 1.,
    })
}

/// The minimum contrast for text: 4.5:1, 7:1 under Increase Contrast.
pub fn min_text_contrast(high_contrast: bool) -> f32 {
    if high_contrast { 7.0 } else { 4.5 }
}

/// A text variant of `color` (same hue and saturation) that reaches `min`
/// contrast on every one of `backgrounds` (opaque): lightness is moved away
/// from the backgrounds (darker on light surfaces, lighter on dark ones)
/// until it does. The swatch itself stays as it is for dots and stripes.
pub fn readable_text(color: gpui::Hsla, backgrounds: &[gpui::Hsla], min: f32) -> gpui::Hsla {
    let ok = |c: gpui::Hsla| backgrounds.iter().all(|bg| contrast_ratio(c, *bg) >= min);
    let color = gpui::Hsla { a: 1., ..color };
    if ok(color) {
        return color;
    }
    let mean: f32 = backgrounds
        .iter()
        .map(|bg| relative_luminance(*bg))
        .sum::<f32>()
        / backgrounds.len().max(1) as f32;
    let step = if mean > 0.18 { -0.01 } else { 0.01 };
    let mut candidate = color;
    for _ in 0..100 {
        candidate.l = (candidate.l + step).clamp(0., 1.);
        if ok(candidate) {
            return candidate;
        }
    }
    // Black or white, whichever reads.
    if step < 0. {
        gpui::Hsla { l: 0., ..candidate }
    } else {
        gpui::Hsla { l: 1., ..candidate }
    }
}

/// The account colour as text on the list and sidebar surfaces and on both
/// selection fills, for the current theme (A17).
pub fn account_text_color(color: gpui::Hsla, theme: &crate::theme::Theme) -> gpui::Hsla {
    let base = gpui::Hsla {
        a: 1.,
        ..theme.surface
    };
    let backgrounds = [
        base,
        gpui::Hsla {
            a: 1.,
            ..theme.background
        },
        composite(theme.selection, base),
        composite(theme.selection_inactive, base),
        composite(theme.surface_hover, base),
    ];
    readable_text(color, &backgrounds, min_text_contrast(theme.high_contrast))
}

#[cfg(test)]
mod contrast_tests {
    use super::*;
    use crate::theme::{Theme, ThemeEnv, ThemeMode};
    use rumomail_core::color::ACCOUNT_COLORS;

    fn themes() -> Vec<Theme> {
        let mut out = vec![Theme::light(), Theme::dark()];
        for dark in [false, true] {
            out.push(Theme::build(
                ThemeMode::System,
                dark,
                ThemeEnv {
                    high_contrast: true,
                    ..ThemeEnv::default()
                },
            ));
        }
        out
    }

    #[test]
    fn every_account_colour_has_readable_text_in_both_themes() {
        for theme in themes() {
            let base = gpui::Hsla {
                a: 1.,
                ..theme.surface
            };
            let min = min_text_contrast(theme.high_contrast);
            let swatches = ACCOUNT_COLORS
                .iter()
                .filter_map(|hex| crate::theme::hex_color(hex))
                .chain((0..8).map(|i| theme.account_color(i)));
            for swatch in swatches {
                let text = account_text_color(swatch, &theme);
                for bg in [
                    base,
                    gpui::Hsla {
                        a: 1.,
                        ..theme.background
                    },
                    composite(theme.selection, base),
                    composite(theme.selection_inactive, base),
                ] {
                    let ratio = contrast_ratio(text, bg);
                    assert!(
                        ratio >= min,
                        "{swatch:?} -> {text:?} on {bg:?}: {ratio:.2} < {min} (dark {}, hc {})",
                        theme.dark,
                        theme.high_contrast
                    );
                }
                // Same hue: the text is recognisably the account's colour.
                assert!((text.h - swatch.h).abs() < 0.01 || swatch.s < 0.05);
            }
        }
    }

    #[test]
    fn the_light_theme_green_was_too_faint_and_is_now_darkened() {
        let theme = Theme::light();
        let green = crate::theme::hex_color("#16a766").unwrap();
        let surface = gpui::Hsla {
            a: 1.,
            ..theme.surface
        };
        assert!(contrast_ratio(green, surface) < 4.5, "the audit's finding");
        let text = account_text_color(green, &theme);
        assert!(contrast_ratio(text, surface) >= 4.5);
        assert!(text.l < green.l);
    }

    #[test]
    fn swatches_are_not_near_duplicates() {
        fn lab(hex: &str) -> [f32; 3] {
            let (r, g, b) = rumomail_core::color::parse_hex(hex).unwrap();
            let lin = |c: u8| {
                let c = f32::from(c) / 255.;
                if c <= 0.04045 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            let (r, g, b) = (lin(r), lin(g), lin(b));
            let x = (r * 0.4124 + g * 0.3576 + b * 0.1805) / 0.95047;
            let y = r * 0.2126 + g * 0.7152 + b * 0.0722;
            let z = (r * 0.0193 + g * 0.1192 + b * 0.9505) / 1.08883;
            let f = |t: f32| {
                if t > 0.008856 {
                    t.cbrt()
                } else {
                    7.787 * t + 16. / 116.
                }
            };
            [
                116. * f(y) - 16.,
                500. * (f(x) - f(y)),
                200. * (f(y) - f(z)),
            ]
        }
        for (i, a) in ACCOUNT_COLORS.iter().enumerate() {
            for b in &ACCOUNT_COLORS[i + 1..] {
                let (la, lb) = (lab(a), lab(b));
                let distance =
                    ((la[0] - lb[0]).powi(2) + (la[1] - lb[1]).powi(2) + (la[2] - lb[2]).powi(2))
                        .sqrt();
                assert!(distance >= 15., "{a} and {b} look alike (ΔE {distance:.1})");
            }
        }
    }
}
