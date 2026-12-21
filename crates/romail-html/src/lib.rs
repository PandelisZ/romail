//! Full-HTML mail ("Show emails as designed"): mail HTML laid out by
//! [litehtml](https://github.com/litehtml/litehtml) into a display list
//! that the app paints with its own renderer.
//!
//! No GPUI and no network here. The pipeline:
//!
//! 1. [`prepare`]: litehtml's email preprocessing (charset decoding, the
//!    sanitiser that drops scripts, frames, forms, plugins, stylesheet
//!    links and `on*` handlers, legacy presentational attributes turned into
//!    CSS), then every `<a href>` whose target passes [`link_target`] is
//!    tagged so its boxes can be found after layout.
//! 2. [`layout`]: builds a litehtml document with a container that measures
//!    text through the app's [`Measure`] (so glyph metrics match what the
//!    app draws), knows image sizes from the app, never imports a
//!    stylesheet and never loads anything; lays it out at a width (shrinking
//!    wide fixed-width mail to fit, down to [`MIN_SCALE`]); and records the
//!    draw calls as [`Item`]s plus the link areas and the images the
//!    document wants.
//!
//! 3. [`dark`] (optional): the display list's colours remapped for a dark
//!    reader, without laying out again.
//!
//! litehtml is single-threaded C++ with no `Send` documents: a document is
//! built, laid out, drawn and dropped inside one [`layout`] call, and calls
//! are serialised by a lock, so it can run on any background thread.

mod cells;
mod container;
pub mod dark;
mod prepare;
mod sanitize;

pub use container::{FontKey, FontSpec, Measure, Metrics};
pub use dark::{Darkened, Palette as DarkPalette, darken};
pub use prepare::{LINK_ATTRIBUTE, Prepared, link_target, prepare};

/// Decode a `data:` URI (base64 or percent-encoded) to its bytes.
pub use litehtml::html::decode_data_uri;

use std::cell::RefCell;
use std::sync::{LazyLock, Mutex};

/// Wide mail is shrunk to fit the column, but never below this scale; past
/// it, the rest is clipped (the reader draws the left part).
pub const MIN_SCALE: f32 = 0.5;
/// Links whose boxes are looked up after layout (each is a selector match
/// over the document); later ones are plain text.
pub const MAX_LINKS: usize = 2_000;

/// The user-agent stylesheet: litehtml's defaults, its email stylesheet
/// ([`litehtml::email::EMAIL_MASTER_CSS`]), then Romail's mail defaults.
pub static MASTER_CSS: LazyLock<String> = LazyLock::new(|| {
    [
        include_str!("master.css"),
        litehtml::email::EMAIL_MASTER_CSS,
        include_str!("mail.css"),
        &cellpadding_css(),
    ]
    .join("\n")
});

/// Largest `cellpadding` given its own rule; bigger values get this much.
const MAX_CELLPADDING: u32 = 40;

/// `<table cellpadding="N">`: litehtml-rs turns the attribute into
/// `data-cellpadding="N"` but nothing applies it, so the table's own cells
/// get their padding here (a user-agent rule, so the mail's CSS still wins,
/// as it does over the attribute in a browser). Nested tables keep theirs:
/// only the table's own rows are matched.
fn cellpadding_css() -> String {
    let mut css = String::new();
    for n in 0..=MAX_CELLPADDING {
        let table = format!("table[data-cellpadding=\"{n}\"]");
        css.push_str(&format!(
            "{table} > tbody > tr > td, {table} > tbody > tr > th, \
             {table} > thead > tr > td, {table} > thead > tr > th, \
             {table} > tfoot > tr > td, {table} > tfoot > tr > th, \
             {table} > tr > td, {table} > tr > th {{ padding: {n}px; }}\n"
        ));
    }
    css
}

/// A rectangle in document pixels (CSS px).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn right(&self) -> f32 {
        self.x + self.width
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x < self.right() && y >= self.y && y < self.bottom()
    }
    pub fn is_empty(&self) -> bool {
        self.width <= 0. || self.height <= 0.
    }
    /// The overlap of two rectangles (empty when they do not meet).
    pub fn intersect(&self, other: &Rect) -> Rect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        Rect {
            x,
            y,
            width: (right - x).max(0.),
            height: (bottom - y).max(0.),
        }
    }
}

/// An sRGB colour with straight alpha.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

/// Corner radii (horizontal radius of each corner).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Radii {
    pub top_left: f32,
    pub top_right: f32,
    pub bottom_right: f32,
    pub bottom_left: f32,
}

impl Radii {
    pub fn is_zero(&self) -> bool {
        self.top_left <= 0.
            && self.top_right <= 0.
            && self.bottom_right <= 0.
            && self.bottom_left <= 0.
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineStyle {
    Solid,
    Dashed,
    Dotted,
}

/// One side of a border.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Side {
    pub width: f32,
    pub color: Rgba,
    pub style: LineStyle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repeat {
    None,
    X,
    Y,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MarkerShape {
    Disc,
    Circle,
    Square,
}

/// One recorded draw call, in paint order. Every item carries the clip in
/// force when it was drawn (`None`: the whole document).
#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Fill {
        rect: Rect,
        color: Rgba,
        radii: Radii,
        clip: Option<Rect>,
    },
    /// A linear gradient reduced to its first and last stops.
    Gradient {
        rect: Rect,
        /// CSS angle in degrees (0: to top, 90: to right).
        angle: f32,
        from: (Rgba, f32),
        to: (Rgba, f32),
        radii: Radii,
        clip: Option<Rect>,
    },
    /// Sides in CSS order: top, right, bottom, left.
    Border {
        rect: Rect,
        sides: [Side; 4],
        radii: Radii,
        clip: Option<Rect>,
    },
    Text {
        /// The box litehtml gave the run.
        rect: Rect,
        /// Baseline, in document pixels.
        baseline: f32,
        text: String,
        font: FontKey,
        color: Rgba,
        /// The link it is part of (index into [`Prepared::links`]).
        link: Option<u32>,
        clip: Option<Rect>,
    },
    Image {
        /// The image's own `src` as written (also the key the app loaded
        /// it under).
        src: String,
        /// Where one copy of the image goes (its drawn size).
        rect: Rect,
        /// The area it may cover (tiling stops there).
        area: Rect,
        repeat: Repeat,
        radii: Radii,
        /// The link it is part of (index into [`Prepared::links`]).
        link: Option<u32>,
        clip: Option<Rect>,
    },
    Marker {
        rect: Rect,
        shape: MarkerShape,
        color: Rgba,
        clip: Option<Rect>,
    },
}

impl Item {
    /// The area the item may paint (before clipping).
    pub fn bounds(&self) -> Rect {
        match self {
            Item::Fill { rect, .. }
            | Item::Gradient { rect, .. }
            | Item::Border { rect, .. }
            | Item::Text { rect, .. }
            | Item::Marker { rect, .. } => *rect,
            Item::Image { area, .. } => *area,
        }
    }

    pub fn clip(&self) -> Option<Rect> {
        match self {
            Item::Fill { clip, .. }
            | Item::Gradient { clip, .. }
            | Item::Border { clip, .. }
            | Item::Text { clip, .. }
            | Item::Image { clip, .. }
            | Item::Marker { clip, .. } => *clip,
        }
    }
}

/// A clickable link: its target (already through [`link_target`]) and the
/// boxes of its text and images, one per line.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkArea {
    pub href: String,
    pub rects: Vec<Rect>,
}

/// A laid-out document, in document pixels; the painter multiplies by
/// [`Layout::scale`] to fit the width it was laid out for.
#[derive(Clone, Debug, Default)]
pub struct Layout {
    /// The width asked for (in app pixels).
    pub width: f32,
    /// Document pixels to app pixels: 1, or less for mail wider than the
    /// column (never below [`MIN_SCALE`]).
    pub scale: f32,
    /// Height in app pixels (document height times scale).
    pub height: f32,
    pub items: Vec<Item>,
    pub links: Vec<LinkArea>,
    /// Every image the document asked for, in first-use order (`src` as
    /// written; resolve with the app's own rules).
    pub images: Vec<String>,
}

#[derive(Debug)]
pub enum Error {
    /// The HTML has an interior NUL, or litehtml could not build a document.
    Document(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Document(message) => write!(f, "the HTML could not be laid out: {message}"),
        }
    }
}

impl std::error::Error for Error {}

/// litehtml keeps some process-wide state; one document at a time.
static ENGINE: Mutex<()> = Mutex::new(());

/// Lay out `prepared` for a column `width` app pixels wide. `image_size`
/// gives the natural size of an image the app has (by `src` as written);
/// unknown images are laid out from their `width`/`height` attributes or
/// as empty. Blocking: call it on a background thread.
pub fn layout(
    prepared: &Prepared,
    width: f32,
    measure: &dyn Measure,
    image_size: &dyn Fn(&str) -> Option<(f32, f32)>,
) -> Result<Layout, Error> {
    let width = width.max(1.);
    let _engine = ENGINE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // What the container records, readable while the document (which
    // borrows the container) is still alive.
    let recorded = RefCell::new(container::Recorded::default());
    let mut container = container::Recorder::new(
        measure,
        image_size,
        width,
        &prepared.image_marker,
        &recorded,
    );
    let mut document =
        litehtml::Document::from_html(&prepared.html, &mut container, Some(&MASTER_CSS), None)
            .map_err(|error| Error::Document(error.to_string()))?;
    let _ = document.render(width);
    // Fixed-width mail (a 600 px table in a narrower column): lay it out at
    // its own width and shrink it to fit, within reason.
    let content = document.width();
    let mut scale = 1.;
    if content > width + 0.5 {
        scale = (width / content).max(MIN_SCALE);
        let _ = document.render(width / scale);
    }
    let height = document.height();
    document.draw(litehtml::DrawContext::default(), 0., 0., None);
    let container::Recorded { items, images, .. } = recorded.take();
    let links = link_areas(&document, prepared, &items);
    drop(document);
    Ok(Layout {
        width,
        scale,
        height: (height * scale).ceil(),
        items,
        links,
        images,
    })
}

/// Links looked up by selector when no draw call was marked with them (a
/// link around a CSS background, say): each lookup walks the document.
const MAX_LOOKED_UP_LINKS: usize = 64;

/// The boxes of every tagged link (see [`prepare`]): the text and images
/// drawn inside it (marked through [`prepare`]), else, for a few, the
/// link element's own boxes.
fn link_areas(
    document: &litehtml::Document<'_>,
    prepared: &Prepared,
    items: &[Item],
) -> Vec<LinkArea> {
    let mut rects: Vec<Vec<Rect>> = vec![Vec::new(); prepared.links.len()];
    for item in items {
        let (rect, link) = match item {
            Item::Text { rect, link, .. } | Item::Image { rect, link, .. } => (*rect, *link),
            _ => continue,
        };
        let Some(list) = link.and_then(|link| rects.get_mut(link as usize)) else {
            continue;
        };
        let rect = match item.clip() {
            Some(clip) => rect.intersect(&clip),
            None => rect,
        };
        if rect.is_empty() {
            continue;
        }
        // Runs of one line join into one box.
        match list.last_mut() {
            Some(last)
                if (last.y - rect.y).abs() < 0.5
                    && (last.height - rect.height).abs() < 0.5
                    && rect.x >= last.x
                    && rect.x <= last.right() + 0.5 =>
            {
                last.width = last.width.max(rect.right() - last.x);
            }
            _ => list.push(rect),
        }
    }
    let root = document.root();
    let mut looked_up = 0;
    prepared
        .links
        .iter()
        .zip(rects)
        .enumerate()
        .filter_map(|(index, (href, mut rects))| {
            if rects.is_empty()
                && looked_up < MAX_LOOKED_UP_LINKS
                && let Some(root) = &root
            {
                looked_up += 1;
                let element =
                    root.select_one(&format!("[{}=\"{index}\"]", prepared.link_attribute))?;
                rects = element
                    .inline_boxes()
                    .into_iter()
                    .map(container::rect)
                    .filter(|rect| !rect.is_empty())
                    .collect();
                if rects.is_empty() {
                    rects.push(container::rect(element.placement()));
                }
                rects.retain(|rect| !rect.is_empty());
            }
            (!rects.is_empty()).then(|| LinkArea {
                href: href.clone(),
                rects,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
