//! **Dark pages**: a laid-out mail's colours remapped for a dark reader,
//! in the spirit of Dark Reader's "dynamic" mode rather than an inversion.
//!
//! [`darken`] takes a finished [`Layout`] and returns a copy whose colours
//! are remapped; the original is untouched (printing, "Show original" and
//! light mode use it as it is). It runs over the display list, so it costs
//! no layout, and it is deterministic: the same layout and palette give the
//! same colours. Every colour is mapped once per page (a cache per input).
//!
//! * **Backgrounds** (fills, gradient stops, the page itself): lightness is
//!   folded so light becomes dark. White and near-white become the
//!   palette's surface exactly, so the page sits in the app; light greys and
//!   pastels land a little above it, keeping their hue (pastels lose most of
//!   their saturation, so a tint stays a tint). Colours already darker than mid-grey keep their
//!   lightness, so a dark header stays dark. Saturated mid-tones (a brand's
//!   button or header bar) are only darkened a little (×[`BRAND_DARKEN`]),
//!   blending into the fold for lighter tints.
//! * **Text** (and list markers): the colour keeps its hue, and its
//!   lightness is solved so that its contrast with the remapped background
//!   under it matches what the sender had, at least [`MIN_TEXT_CONTRAST`]
//!   (WCAG AA) and at most the palette's own text-on-surface contrast. So
//!   black becomes the app's text colour, grey stays quieter than black,
//!   links keep their colour lifted to AA, and dark text on a brand block
//!   that stays bright (a yellow button) stays dark. Text that was lighter
//!   than its background (white on a purple button) is kept when it still
//!   reads. Text the sender made invisible (the colour of its background,
//!   as preheaders are) stays invisible. Text over an image is left alone.
//! * **Borders**: as text, but at most [`MAX_BORDER_CONTRAST`] (chromatic
//!   ones [`MIN_TEXT_CONTRAST`]) and never more than the sender's, so rules
//!   stay subtle.
//! * **Images** are never touched here (the app may dim photos and put a
//!   light plate under dark logos on transparency: [`wants_plate`]).
//! * **Already-dark mail** ([`is_dark`]): when most of the page's area is
//!   dark and most of its text light, the items are left as they are.

use crate::{Item, Layout, Rect, Rgba, Side};
use std::collections::HashMap;

/// The colours a dark page is mapped towards (the app's theme).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    /// What white becomes: the card the page is drawn on.
    pub surface: Rgba,
    /// What black text on white becomes.
    pub text: Rgba,
}

/// A page with its colours remapped.
#[derive(Clone, Debug)]
pub struct Darkened {
    pub layout: Layout,
    /// The colour the page is drawn on (the default white canvas, mapped).
    pub page: Rgba,
    /// The mail was dark already: its items were left as they are.
    pub already_dark: bool,
}

/// Body text contrast (WCAG AA).
pub const MIN_TEXT_CONTRAST: f32 = 4.5;
/// The most contrast a neutral border or rule gets.
pub const MAX_BORDER_CONTRAST: f32 = 3.0;
/// Saturated mid-tone backgrounds keep this much of their lightness.
pub const BRAND_DARKEN: f32 = 0.8;
/// Backgrounds lighter than this fold onto `[surface, FOLD_TOP]`.
const FOLD_TOP: f32 = 0.40;
/// The page under everything: what an HTML document is drawn on.
pub const CANVAS: Rgba = Rgba {
    r: 255,
    g: 255,
    b: 255,
    a: 255,
};

/// Remap `layout`'s colours for a dark reader (see the module docs).
pub fn darken(layout: &Layout, palette: &Palette) -> Darkened {
    let mut mapper = Mapper::new(palette);
    let index = Backdrops::new(layout);
    if is_dark_with(layout, &index) {
        return Darkened {
            layout: layout.clone(),
            page: palette.surface,
            already_dark: true,
        };
    }
    let mut items = Vec::with_capacity(layout.items.len());
    for (at, item) in layout.items.iter().enumerate() {
        let mapped = match item {
            Item::Fill { color, .. } => {
                let mut item = item.clone();
                if let Item::Fill { color: c, .. } = &mut item {
                    *c = mapper.background(*color);
                }
                item
            }
            Item::Gradient { from, to, .. } => {
                let mut item = item.clone();
                if let Item::Gradient { from: f, to: t, .. } = &mut item {
                    f.0 = mapper.background(from.0);
                    t.0 = mapper.background(to.0);
                }
                item
            }
            Item::Text { rect, color, .. } => {
                let under = index.under(at, centre(rect, item.clip()));
                let mut item = item.clone();
                if let Item::Text { color: c, .. } = &mut item {
                    *c = mapper.text(*color, under);
                }
                item
            }
            Item::Marker { rect, color, .. } => {
                let under = index.under(at, centre(rect, item.clip()));
                let mut item = item.clone();
                if let Item::Marker { color: c, .. } = &mut item {
                    *c = mapper.text(*color, under);
                }
                item
            }
            Item::Border { rect, sides, .. } => {
                let under = index.under(at, centre(rect, item.clip()));
                let mut item = item.clone();
                if let Item::Border { sides: s, .. } = &mut item {
                    *s = sides.map(|side| Side {
                        color: if side.width > 0. {
                            mapper.border(side.color, under)
                        } else {
                            side.color
                        },
                        ..side
                    });
                }
                item
            }
            Item::Image { .. } => item.clone(),
        };
        items.push(mapped);
    }
    Darkened {
        layout: Layout {
            items,
            ..layout.clone()
        },
        page: mapper.background(CANVAS),
        already_dark: false,
    }
}

/// Whether `layout` is already a dark page: most of its area (sampled on
/// a grid) is dark, and most of its text (by characters) is light.
pub fn is_dark(layout: &Layout) -> bool {
    is_dark_with(layout, &Backdrops::new(layout))
}

fn is_dark_with(layout: &Layout, index: &Backdrops) -> bool {
    let scale = if layout.scale > 0. { layout.scale } else { 1. };
    let (width, height) = (layout.width / scale, layout.height / scale);
    if width <= 1. || height <= 1. {
        return false;
    }
    const COLUMNS: usize = 16;
    let step = width / COLUMNS as f32;
    let rows = ((height / step).ceil() as usize).clamp(1, 64);
    let (mut dark, mut seen) = (0usize, 0usize);
    for row in 0..rows {
        for column in 0..COLUMNS {
            let x = (column as f32 + 0.5) * step;
            let y = (row as f32 + 0.5) * height / rows as f32;
            if let Under::Color(color) = index.under(layout.items.len(), (x, y)) {
                seen += 1;
                if luminance(color) < 0.2 {
                    dark += 1;
                }
            }
        }
    }
    if seen == 0 || (dark as f32) < 0.6 * seen as f32 {
        return false;
    }
    let (mut light, mut chars) = (0usize, 0usize);
    for item in &layout.items {
        if let Item::Text { text, color, .. } = item {
            let n = text.chars().filter(|c| !c.is_whitespace()).count();
            chars += n;
            if luminance(*color) > 0.3 {
                light += n;
            }
        }
    }
    chars == 0 || light * 2 >= chars
}

/// Whether an image (straight-alpha BGRA, `width` × `height`) is dark
/// marks on transparency (a black logo), which would vanish on a dark
/// page: a fifth or more of it is transparent and most of the rest dark.
/// Samples at most about 4,096 pixels.
pub fn wants_plate(bgra: &[u8], width: u32, height: u32) -> bool {
    let pixels = (width as usize) * (height as usize);
    if pixels == 0 || bgra.len() < pixels * 4 {
        return false;
    }
    let stride = (pixels / 4096).max(1);
    let (mut samples, mut clear, mut solid, mut dark) = (0usize, 0usize, 0usize, 0usize);
    let mut at = 0;
    while at < pixels {
        let p = &bgra[at * 4..at * 4 + 4];
        samples += 1;
        match p[3] {
            0..=39 => clear += 1,
            161..=255 => {
                solid += 1;
                let color = Rgba {
                    r: p[2],
                    g: p[1],
                    b: p[0],
                    a: 255,
                };
                if luminance(color) < 0.18 {
                    dark += 1;
                }
            }
            _ => {}
        }
        at += stride;
    }
    clear * 5 >= samples && solid * 100 >= samples && dark * 10 >= solid * 6
}

/// Whether an image (straight-alpha BGRA) has no transparency at all.
pub fn is_opaque(bgra: &[u8]) -> bool {
    bgra.as_chunks::<4>().0.iter().all(|p| p[3] == 255)
}

// ---------------------------------------------------------------------------
// What is under a point
// ---------------------------------------------------------------------------

fn centre(rect: &Rect, clip: Option<Rect>) -> (f32, f32) {
    let rect = match clip {
        Some(clip) if !rect.intersect(&clip).is_empty() => rect.intersect(&clip),
        _ => *rect,
    };
    (rect.x + rect.width / 2., rect.y + rect.height / 2.)
}

/// What a point of the page shows below an item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Under {
    /// An opaque colour (translucent layers composited).
    Color(Rgba),
    /// An image (its colours are unknown here).
    Image,
}

/// Height of a band of the spatial index, in document pixels.
const BAND: f32 = 256.;

/// The layout's backgrounds (fills, gradients, images), indexed by
/// horizontal band, in paint order.
pub(crate) struct Backdrops<'a> {
    items: &'a [Item],
    /// Per band: indices into `items`, in paint order.
    bands: Vec<Vec<u32>>,
}

impl<'a> Backdrops<'a> {
    pub(crate) fn new(layout: &'a Layout) -> Self {
        let mut bands: Vec<Vec<u32>> = Vec::new();
        for (at, item) in layout.items.iter().enumerate() {
            if !matches!(
                item,
                Item::Fill { .. } | Item::Gradient { .. } | Item::Image { .. }
            ) {
                continue;
            }
            let area = area(item);
            if area.is_empty() {
                continue;
            }
            let first = (area.y.max(0.) / BAND) as usize;
            let last = (area.bottom().max(0.) / BAND) as usize;
            if bands.len() <= last {
                bands.resize_with(last + 1, Vec::new);
            }
            for band in &mut bands[first..=last] {
                band.push(at as u32);
            }
        }
        Self {
            items: &layout.items,
            bands,
        }
    }

    /// What is under `point` below item `before` (the page's canvas where
    /// nothing is).
    pub(crate) fn under(&self, before: usize, (x, y): (f32, f32)) -> Under {
        let band = (y.max(0.) / BAND) as usize;
        let Some(list) = self.bands.get(band) else {
            return Under::Color(CANVAS);
        };
        let end = list.partition_point(|&at| (at as usize) < before);
        self.compose(&list[..end], x, y)
    }

    fn compose(&self, list: &[u32], x: f32, y: f32) -> Under {
        for (n, &at) in list.iter().enumerate().rev() {
            let item = &self.items[at as usize];
            if !area(item).contains(x, y) {
                continue;
            }
            let color = match item {
                Item::Fill { color, .. } => *color,
                Item::Gradient { from, to, .. } => mix(from.0, to.0),
                _ => return Under::Image,
            };
            if color.a >= 250 {
                return Under::Color(Rgba { a: 255, ..color });
            }
            return match self.compose(&list[..n], x, y) {
                Under::Color(below) => Under::Color(over(color, below)),
                Under::Image => Under::Image,
            };
        }
        Under::Color(CANVAS)
    }
}

/// The part of the page a background item covers.
fn area(item: &Item) -> Rect {
    let bounds = item.bounds();
    match item.clip() {
        Some(clip) => bounds.intersect(&clip),
        None => bounds,
    }
}

fn mix(a: Rgba, b: Rgba) -> Rgba {
    let m = |x: u8, y: u8| ((u16::from(x) + u16::from(y)) / 2) as u8;
    Rgba {
        r: m(a.r, b.r),
        g: m(a.g, b.g),
        b: m(a.b, b.b),
        a: m(a.a, b.a),
    }
}

/// `top` over the opaque `bottom`.
fn over(top: Rgba, bottom: Rgba) -> Rgba {
    let alpha = f32::from(top.a) / 255.;
    let m = |t: u8, b: u8| (f32::from(t) * alpha + f32::from(b) * (1. - alpha)).round() as u8;
    Rgba {
        r: m(top.r, bottom.r),
        g: m(top.g, bottom.g),
        b: m(top.b, bottom.b),
        a: 255,
    }
}

// ---------------------------------------------------------------------------
// Colour maths
// ---------------------------------------------------------------------------

/// WCAG relative luminance (alpha ignored).
pub fn luminance(color: Rgba) -> f32 {
    let linear = |c: u8| {
        let c = f32::from(c) / 255.;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * linear(color.r) + 0.7152 * linear(color.g) + 0.0722 * linear(color.b)
}

/// WCAG contrast ratio of two colours (alpha ignored), 1 to 21.
pub fn contrast(a: Rgba, b: Rgba) -> f32 {
    contrast_of(luminance(a), luminance(b))
}

fn contrast_of(a: f32, b: f32) -> f32 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Hue in degrees, saturation and lightness in `0..=1`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hsl {
    pub h: f32,
    pub s: f32,
    pub l: f32,
}

impl Hsl {
    pub fn of(color: Rgba) -> Hsl {
        let (r, g, b) = (
            f32::from(color.r) / 255.,
            f32::from(color.g) / 255.,
            f32::from(color.b) / 255.,
        );
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let l = (max + min) / 2.;
        let d = max - min;
        if d <= f32::EPSILON {
            return Hsl { h: 0., s: 0., l };
        }
        let s = d / (1. - (2. * l - 1.).abs());
        let h = if max == r {
            60. * ((g - b) / d).rem_euclid(6.)
        } else if max == g {
            60. * ((b - r) / d + 2.)
        } else {
            60. * ((r - g) / d + 4.)
        };
        Hsl {
            h,
            s: s.clamp(0., 1.),
            l,
        }
    }

    pub fn rgba(self, a: u8) -> Rgba {
        let (h, s, l) = (
            self.h.rem_euclid(360.),
            self.s.clamp(0., 1.),
            self.l.clamp(0., 1.),
        );
        let c = (1. - (2. * l - 1.).abs()) * s;
        let x = c * (1. - ((h / 60.).rem_euclid(2.) - 1.).abs());
        let m = l - c / 2.;
        let (r, g, b) = match (h / 60.) as u32 {
            0 => (c, x, 0.),
            1 => (x, c, 0.),
            2 => (0., c, x),
            3 => (0., x, c),
            4 => (x, 0., c),
            _ => (c, 0., x),
        };
        let byte = |v: f32| ((v + m).clamp(0., 1.) * 255.).round() as u8;
        Rgba {
            r: byte(r),
            g: byte(g),
            b: byte(b),
            a,
        }
    }

    /// How colourful it is (HSL chroma, `0..=1`).
    fn chroma(self) -> f32 {
        self.s * (1. - (2. * self.l - 1.).abs())
    }
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0., 1.);
    t * t * (3. - 2. * t)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Grey enough to take the palette's own tint.
fn is_neutral(hsl: Hsl) -> bool {
    hsl.s < 0.12 || hsl.chroma() < 0.04
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Role {
    Text,
    Border,
}

/// Maps colours for one page, remembering each answer.
struct Mapper {
    surface: Hsl,
    text: Hsl,
    /// The palette's text-on-surface contrast: the most text gets.
    max_contrast: f32,
    backgrounds: HashMap<Rgba, Rgba>,
    foregrounds: HashMap<(Rgba, Rgba, Role), Rgba>,
}

impl Mapper {
    fn new(palette: &Palette) -> Self {
        Self {
            surface: Hsl::of(palette.surface),
            text: Hsl::of(palette.text),
            max_contrast: contrast(palette.text, palette.surface).max(MIN_TEXT_CONTRAST),
            backgrounds: HashMap::new(),
            foregrounds: HashMap::new(),
        }
    }

    fn background(&mut self, color: Rgba) -> Rgba {
        if let Some(done) = self.backgrounds.get(&color) {
            return *done;
        }
        let mapped = map_background(color, self.surface);
        self.backgrounds.insert(color, mapped);
        mapped
    }

    fn text(&mut self, color: Rgba, under: Under) -> Rgba {
        self.foreground(color, under, Role::Text)
    }

    fn border(&mut self, color: Rgba, under: Under) -> Rgba {
        self.foreground(color, under, Role::Border)
    }

    fn foreground(&mut self, color: Rgba, under: Under, role: Role) -> Rgba {
        let behind = match under {
            Under::Color(behind) => behind,
            // Over a picture the sender's colour is the only safe one.
            Under::Image => return color,
        };
        let key = (color, behind, role);
        if let Some(done) = self.foregrounds.get(&key) {
            return *done;
        }
        let mapped = self.map_foreground(color, behind, role);
        self.foregrounds.insert(key, mapped);
        mapped
    }

    fn map_foreground(&mut self, color: Rgba, behind: Rgba, role: Role) -> Rgba {
        let opaque = Rgba { a: 255, ..color };
        let sender = contrast(opaque, behind);
        // Meant to blend in (a preheader, a border the colour of its box).
        if sender < 1.2 {
            return Rgba {
                a: color.a,
                ..self.background(opaque)
            };
        }
        let new_behind = self.background(behind);
        let hsl = Hsl::of(opaque);
        let neutral = is_neutral(hsl);
        let (h, s) = if neutral {
            (self.text.h, self.text.s)
        } else {
            (hsl.h, hsl.s)
        };
        let target = match role {
            Role::Text => sender.clamp(MIN_TEXT_CONTRAST, self.max_contrast),
            Role::Border => sender.min(if neutral {
                MAX_BORDER_CONTRAST
            } else {
                MIN_TEXT_CONTRAST
            }),
        };
        // Light on dark already (white on a brand button, on a dark
        // header): kept, with neutral whites softened to the palette's.
        if luminance(opaque) > luminance(behind) {
            let softened = Hsl {
                h,
                s,
                l: hsl.l.min(self.text.l),
            }
            .rgba(255);
            // Softened when that still reads, else as the sender had it.
            let kept = if neutral && contrast(softened, new_behind) >= target {
                softened
            } else {
                opaque
            };
            if contrast(kept, new_behind) >= target.min(sender) - 0.01 {
                return Rgba { a: color.a, ..kept };
            }
        }
        Rgba {
            a: color.a,
            ..solve(h, s, new_behind, target)
        }
    }
}

/// The background mapping (see the module docs).
fn map_background(color: Rgba, surface: Hsl) -> Rgba {
    let hsl = Hsl::of(color);
    let neutral = is_neutral(hsl);
    if hsl.l >= 0.97 && hsl.chroma() < 0.03 {
        return Rgba {
            a: color.a,
            ..surface.rgba(255)
        };
    }
    let folded = if hsl.l <= 0.5 {
        hsl.l
    } else {
        surface.l + (1. - hsl.l) * (FOLD_TOP - surface.l) / 0.5
    };
    let brand = if neutral || hsl.l <= 0.35 {
        0.
    } else {
        smoothstep(0.25, 0.5, hsl.s) * (1. - smoothstep(0.62, 0.85, hsl.l))
    };
    let l = lerp(folded, hsl.l * BRAND_DARKEN, brand);
    let (h, s) = if neutral {
        (surface.h, surface.s)
    } else {
        (hsl.h, hsl.s * lerp(1., 0.3, smoothstep(0.7, 1., hsl.l)))
    };
    Hsl { h, s, l }.rgba(color.a)
}

/// The colour of hue `h` and saturation `s` nearest in lightness to the
/// background `behind`'s far side that has `target` contrast with it: on
/// the light side when light text reads better there, else the dark side.
/// When `target` cannot be reached, the most contrast there is.
fn solve(h: f32, s: f32, behind: Rgba, target: f32) -> Rgba {
    let back = luminance(behind);
    let light_side = contrast_of(1., back) >= contrast_of(0., back);
    let wanted = if light_side {
        target * (back + 0.05) - 0.05
    } else {
        (back + 0.05) / target - 0.05
    };
    let at = |l: f32| Hsl { h, s, l }.rgba(255);
    // Luminance grows with lightness at a fixed hue and saturation.
    let (mut low, mut high) = (0f32, 1f32);
    for _ in 0..24 {
        let mid = (low + high) / 2.;
        let y = luminance(at(mid));
        if (light_side && y >= wanted) || (!light_side && y > wanted) {
            high = mid;
        } else {
            low = mid;
        }
    }
    let mut l = if light_side { high } else { low };
    // Rounding to bytes can lose a little: step until it holds.
    for _ in 0..40 {
        if contrast(at(l), behind) >= target - 0.005 {
            break;
        }
        l = if light_side {
            (l + 0.005).min(1.)
        } else {
            (l - 0.005).max(0.)
        };
    }
    at(l)
}
