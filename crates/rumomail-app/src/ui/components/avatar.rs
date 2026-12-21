//! A person's avatar: their real picture when one is known, otherwise a
//! round initials bubble. `Avatar::new("Ada Lovelace").email("ada@…")`.
//!
//! Real pictures come from the resolver installed with
//! [`install`] (crate `rumomail-avatars`; owner avatars): Contacts, the mail's
//! own BIMI / `Face` headers, the user's Google photo, Gravatar, BIMI and
//! domain icons, heavily cached. Drawing never waits for one: the bubble is
//! drawn at its final size, and a picture that arrives later replaces the
//! initials on the next frame without moving anything (only the views that
//! drew that address re-render). Faces are circles; logos (BIMI, domain
//! icons) are rounded squares on a light tile so transparent marks read in
//! both themes.
//!
//! The address comes from [`Avatar::email`], or from `name` when the name is
//! itself an address. Without either (or without an installed resolver) it
//! is the initials bubble, exactly as before.

// The resolver global and texture cache live next to this file
// (`ui/components/avatar_store.rs`); declared here so `components/mod.rs`
// needs no change.
#[path = "avatar_store.rs"]
mod store;
pub use store::{
    AvatarStore, Picture, TEXTURE_LIMIT, install, picture, prefetch, resolver, set_config,
};
/// A18: the contact header card (`ui/components/avatar_contact_card.rs`).
#[path = "avatar_contact_card.rs"]
pub mod contact_card;
use crate::theme::{Theme, radius};
pub use contact_card::{ContactCard, VipMarker};
use gpui::{
    App, FontWeight, Hsla, ImageSource, IntoElement, ObjectFit, Pixels, RenderOnce, SharedString,
    StyledImage, Window, div, img, prelude::*, px,
};
use rumomail_avatars::{AvatarShape, AvatarSlot};

#[derive(IntoElement)]
pub struct Avatar {
    name: SharedString,
    email: Option<SharedString>,
    size: Pixels,
    color: Option<Hsla>,
    slot: Option<AvatarSlot>,
    pictures: bool,
    outline: Option<Hsla>,
    round: bool,
    edge: Option<Hsla>,
}

impl Avatar {
    /// `name` is a display name or an e-mail address.
    pub fn new(name: impl Into<SharedString>) -> Self {
        Self {
            name: name.into(),
            email: None,
            size: px(28.),
            color: None,
            slot: None,
            pictures: true,
            outline: None,
            round: false,
            edge: None,
        }
    }
    pub fn size(mut self, size: Pixels) -> Self {
        self.size = size;
        self
    }
    /// Fixed colour (account avatars); otherwise derived from the name.
    /// With a picture, this colour is kept as a ring around it (the account
    /// stays identifiable by colour, UI_GUIDE); the box does not change.
    pub fn color(mut self, color: Hsla) -> Self {
        self.color = Some(color);
        self
    }
    /// The address whose picture to show (otherwise `name`, when it is an
    /// address).
    pub fn email(mut self, email: impl Into<SharedString>) -> Self {
        let email: SharedString = email.into();
        if !email.trim().is_empty() {
            self.email = Some(email);
        }
        self
    }
    /// The bitmap size class (default: the smallest slot at least as big as
    /// [`Avatar::size`]).
    pub fn slot(mut self, slot: AvatarSlot) -> Self {
        self.slot = Some(slot);
        self
    }
    /// Initials only, even when a picture is known (e.g. an account's
    /// colour swatch).
    pub fn initials_only(mut self) -> Self {
        self.pictures = false;
        self
    }

    /// A ring of `color` (the surface behind) inside the box, so avatars
    /// that overlap in a stack stay apart. Unlike [`Avatar::color`] it does
    /// not change the initials.
    pub fn outline(mut self, color: Hsla) -> Self {
        self.outline = Some(color);
        self
    }
    /// Always a circle: a logo is inset on a round plate (scaled so its
    /// corners stay inside it) instead of drawn as a rounded square, so
    /// mixed faces and logos line up in a stack.
    pub fn round(mut self) -> Self {
        self.round = true;
        self
    }
    /// A hairline of `color` around a logo's plate, so a logo on white
    /// still has an edge on a light card.
    pub fn edge(mut self, color: Hsla) -> Self {
        self.edge = Some(color);
        self
    }

    /// The address this avatar looks up, if any.
    pub fn address(&self) -> Option<&str> {
        let candidate = self.email.as_deref().unwrap_or(&self.name);
        let candidate = candidate.trim();
        rumomail_avatars::plausible_email(&candidate.to_lowercase()).then_some(candidate)
    }

    fn effective_slot(&self) -> AvatarSlot {
        self.slot
            .unwrap_or_else(|| AvatarSlot::for_points(f32::from(self.size)))
    }
}

/// Bubble tint and initials colour for `color` (A18: the initials keep at
/// least 3:1 against their bubble in both themes, so the bubble reads as a
/// person's mark and not as a smudge).
pub fn initials_colors(color: Hsla, dark: bool, surface: Hsla) -> (Hsla, Hsla) {
    let tint = color.opacity(if dark { 0.24 } else { 0.16 });
    let behind = crate::theme::composite(tint, surface);
    let mut ink = if dark {
        // Lifted towards white so the initials read on the tint.
        Hsla {
            l: (color.l + 0.16).min(0.92),
            a: 1.,
            ..color
        }
    } else {
        Hsla { a: 1., ..color }
    };
    for _ in 0..24 {
        if crate::theme::contrast_ratio(ink, behind) >= 3.0 {
            break;
        }
        ink.l = if dark {
            (ink.l + 0.03).min(0.98)
        } else {
            (ink.l - 0.03).max(0.05)
        };
    }
    (tint, ink)
}

/// Corner radius of a logo tile of `size`.
pub fn logo_radius(size: Pixels) -> Pixels {
    (size * 0.24).max(px(3.))
}

/// Up to two initials: first letters of the first and last word, or the first
/// letter of an e-mail's local part.
pub fn initials(name: &str) -> String {
    let name = name.split('@').next().unwrap_or(name);
    let mut words = name
        .split(|c: char| c.is_whitespace() || matches!(c, '.' | '_' | '-' | '"' | '\''))
        .filter(|w| w.chars().next().is_some_and(char::is_alphanumeric));
    let first = words.next();
    let last = words.next_back();
    let letter = |w: Option<&str>| w.and_then(|w| w.chars().next());
    let mut out = String::new();
    out.extend(letter(first).into_iter().flat_map(char::to_uppercase));
    out.extend(letter(last).into_iter().flat_map(char::to_uppercase));
    if out.is_empty() {
        out.push('?');
    }
    out
}

/// Stable palette slot for a name (FNV-1a), so a sender keeps their colour.
pub fn color_slot(name: &str, slots: usize) -> usize {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in name.trim().to_lowercase().bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash as usize % slots.max(1)
}

impl RenderOnce for Avatar {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let found = if self.pictures {
            self.address()
                .map(str::to_owned)
                .and_then(|email| picture(window, cx, &email, self.effective_slot()))
        } else {
            None
        };
        if let Some(found) = found {
            // An account's avatar is identified by its colour (UI_GUIDE):
            // with a picture, the colour stays visible as a ring.
            let plate = Theme::get(cx).on_tile;
            let look = Look {
                ring: self.color,
                outline: self.outline,
                round: self.round,
                edge: self.edge,
                plate,
            };
            return render_picture(self.size, found, look).into_any_element();
        }
        let theme = Theme::get(cx);
        let color = self.color.unwrap_or_else(|| {
            theme.account_colors[color_slot(&self.name, theme.account_colors.len())]
        });
        let (tint, ink) = initials_colors(color, theme.dark, theme.surface_content);
        let inset = self.outline.map_or(px(0.), |_| outline_width(self.size));
        let inner = self.size - inset * 2.;
        let bubble = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(inner)
            .rounded(radius::FULL)
            .bg(tint)
            .text_color(ink)
            .font_family(theme.font_ui.clone())
            .text_size(inner * 0.4)
            .font_weight(FontWeight::SEMIBOLD)
            .child(SharedString::from(initials(&self.name)));
        match self.outline {
            // The tint is translucent: an opaque disc under it keeps the
            // avatar behind in a stack from showing through.
            Some(outline) => div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(self.size)
                .rounded(radius::FULL)
                .bg(outline)
                .child(bubble)
                .into_any_element(),
            None => bubble.into_any_element(),
        }
    }
}

/// Width of the account-colour ring around a picture of `size`.
pub fn ring_width(size: Pixels) -> Pixels {
    (size * 0.08).max(px(1.5))
}

/// Width of the separating ring of [`Avatar::outline`].
pub fn outline_width(size: Pixels) -> Pixels {
    (size * 0.07).max(px(2.))
}

/// How much of a round plate a logo takes. A logo is a rounded square
/// (corner radius 0.24 of its side), whose farthest point from the centre
/// is about 0.61 of its side, so up to 0.82 of the diameter fits inside
/// the circle; this leaves a little air.
pub const ROUND_LOGO_SCALE: f32 = 0.76;

/// How a picture is framed (see the builder methods on [`Avatar`]).
struct Look {
    ring: Option<Hsla>,
    outline: Option<Hsla>,
    round: bool,
    edge: Option<Hsla>,
    plate: Hsla,
}

/// The picture at exactly the bubble's size (same box as the initials, so
/// swapping one for the other never changes layout). With a ring (an
/// account colour or an outline), the picture is inset inside it, still in
/// the same box.
fn render_picture(size: Pixels, found: Picture, look: Look) -> impl IntoElement {
    let logo = found.shape == AvatarShape::RoundedSquare;
    let radius = if logo && !look.round {
        logo_radius(size)
    } else {
        radius::FULL
    };
    // Logos often have transparent backgrounds: a light tile under them
    // reads in both themes, like a Dock icon.
    let tile = logo.then_some(look.plate);
    let ring = look.ring.or(look.outline);
    let inset = match (look.ring, look.outline) {
        (Some(_), _) => ring_width(size),
        (None, Some(_)) => outline_width(size),
        (None, None) => px(0.),
    };
    let inner = size - inset * 2.;
    // On a round plate a logo is scaled down so nothing of it is cut off.
    let picture = if logo && look.round {
        (inner * ROUND_LOGO_SCALE).round()
    } else {
        inner
    };
    let picture_radius = if logo {
        logo_radius(picture)
    } else {
        radius::FULL
    };
    div()
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(size)
        .rounded(radius)
        .when_some(ring, |d, ring| d.bg(ring))
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .size(inner)
                .rounded(radius)
                .relative()
                .when_some(tile, |d, tile| d.bg(tile))
                .child(
                    img(ImageSource::Render(found.image))
                        .flex_none()
                        .size(picture)
                        .rounded(picture_radius)
                        .object_fit(ObjectFit::Contain),
                )
                // Over the picture, so a full-bleed logo cannot hide it.
                .when_some(look.edge.filter(|_| logo), |d, edge| {
                    d.child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded(radius)
                            .border_1()
                            .border_color(edge),
                    )
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_from_names_and_addresses() {
        assert_eq!(initials("Ada Lovelace"), "AL");
        assert_eq!(initials("grace"), "G");
        assert_eq!(initials("Jean-Luc Picard"), "JP");
        assert_eq!(initials("linus.torvalds@example.com"), "LT");
        assert_eq!(initials("  "), "?");
        assert_eq!(initials("\"Quoted Name\""), "QN");
        assert_eq!(initials("émile zola"), "ÉZ");
    }

    #[test]
    fn initials_keep_three_to_one_against_their_bubble() {
        for theme in [Theme::light(), Theme::dark()] {
            for color in &theme.account_colors {
                let (tint, ink) = initials_colors(*color, theme.dark, theme.surface_content);
                let behind = crate::theme::composite(tint, theme.surface_content);
                let ratio = crate::theme::contrast_ratio(ink, behind);
                assert!(
                    ratio >= 3.0,
                    "{color:?} in {} theme: {ratio:.2}",
                    if theme.dark { "dark" } else { "light" }
                );
            }
        }
    }

    #[test]
    fn addresses_and_slots() {
        assert_eq!(Avatar::new("Ada Lovelace").address(), None);
        assert_eq!(
            Avatar::new("Ada Lovelace")
                .email("ada@example.com")
                .address(),
            Some("ada@example.com")
        );
        assert_eq!(
            Avatar::new("ada@example.com").address(),
            Some("ada@example.com")
        );
        assert_eq!(Avatar::new("Ada").email("  ").address(), None);
        assert_eq!(
            Avatar::new("x").size(px(18.)).effective_slot(),
            AvatarSlot::ListRow
        );
        assert_eq!(
            Avatar::new("x").size(px(16.)).effective_slot(),
            AvatarSlot::Chip
        );
        assert_eq!(
            Avatar::new("x")
                .size(px(30.))
                .slot(AvatarSlot::ReaderHeader)
                .effective_slot(),
            AvatarSlot::ReaderHeader
        );
    }

    #[test]
    fn colour_slots_are_stable_and_case_insensitive() {
        assert_eq!(color_slot("Ada", 8), color_slot("ada ", 8));
        assert!(color_slot("anything", 8) < 8);
        assert_eq!(color_slot("x", 0), 0);
        let distinct: std::collections::HashSet<_> = ["a", "b", "c", "d", "e", "f", "g", "h", "i"]
            .iter()
            .map(|n| color_slot(n, 8))
            .collect();
        assert!(distinct.len() > 3, "names should spread over the palette");
    }
}
