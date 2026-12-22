//! Full-HTML mail ("Show emails as designed"): mail HTML laid out by
//! [litehtml](https://github.com/litehtml/litehtml) into a display list
//! that the app paints with its own renderer.
//!
//! No GPUI and no network here. The pipeline:
//!
//! 1. [`prepare`]: litehtml's email preprocessing (charset decoding, the
//!    sanitiser that drops scripts, frames, forms, plugins, stylesheet
//!    links and `on*` handlers, legacy presentational attributes turned into
//!    CSS), places to wrap very long words, then every `<a href>` whose target passes [`link_target`] is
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
//!
//! Every layout has a [`Budget`]: litehtml's table layout is exponential
//! in the nesting depth (each table lays its cells out for their minimum,
//! maximum and final widths, at every level: about 3x per level), so one
//! mail of deeply nested tables could hold the lock for hours and every
//! other mail would queue behind it. Mail nested deeper than
//! [`MAX_TABLE_DEPTH`] tables is not tried at all ([`table_depth`]); the
//! rest stops at the budget's deadline (RumoMail's patch of litehtml-sys, a
//! per-thread deadline checked in litehtml's render paths, see
//! `vendor/litehtml-sys/README.rumomail.md`), and waiting for the lock is
//! bounded too.

mod cells;
mod container;
pub mod dark;
mod prepare;
mod sanitize;
mod words;

pub use container::{FontKey, FontSpec, Measure, Metrics};
pub use dark::{Darkened, Palette as DarkPalette, darken};
pub use prepare::{LINK_ATTRIBUTE, Prepared, link_target, prepare};

/// Decode a `data:` URI (base64 or percent-encoded) to its bytes.
pub use litehtml::html::decode_data_uri;

use std::cell::RefCell;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

/// Wide mail is shrunk to fit the column, but never below this scale; past
/// it, the rest is clipped (the reader draws the left part).
pub const MIN_SCALE: f32 = 0.5;
/// Links whose boxes are looked up after layout (each is a selector match
/// over the document); later ones are plain text.
pub const MAX_LINKS: usize = 2_000;

/// The user-agent stylesheet: litehtml's defaults, its email stylesheet
/// ([`litehtml::email::EMAIL_MASTER_CSS`]), then RumoMail's mail defaults.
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
        /// The next text item is the rest of the same word (a very long
        /// word is cut so it can wrap).
        continues: bool,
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
    /// The layout ran past [`Budget::run`] and was stopped: this mail is
    /// too slow to lay out (with this budget).
    TimedOut(Duration),
    /// Another layout held the engine past [`Budget::wait`]: nothing is
    /// known about this mail; try again later.
    Busy,
    /// The mail nests tables deeper than [`Budget::max_depth`]: not tried
    /// (it would run past any budget).
    TooDeep(usize),
    /// A layout that yields ([`Budget::yields`]) gave way to one that does
    /// not, which was waiting for the engine: nothing is known about this
    /// mail.
    GaveWay,
}

impl Error {
    /// The mail itself is too slow to lay out (not a broken document, not
    /// a busy engine).
    pub fn is_too_slow(&self) -> bool {
        matches!(self, Error::TimedOut(_) | Error::TooDeep(_))
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Document(message) => write!(f, "the HTML could not be laid out: {message}"),
            Error::TimedOut(after) => write!(f, "the layout was stopped after {after:?}"),
            Error::Busy => write!(f, "another layout held the engine too long"),
            Error::GaveWay => write!(f, "the layout gave way to another"),
            Error::TooDeep(depth) => write!(f, "tables nested {depth} deep were not laid out"),
        }
    }
}

impl std::error::Error for Error {}

/// Deepest table nesting laid out by default ([`Budget::max_depth`]).
///
/// Measured (Apple silicon, optimised litehtml, a 600 px column) on
/// tables nested in each other's only cell: about 3x per level, so 10
/// deep is 40 ms, 12 is 0.34 s, 13 is 1 s and 14 is 3 s; with
/// `width="100%"` on every table it is 2x per level (17 deep: 40 ms, 20:
/// 0.3 s, 22: 1.25 s); a float or inline content in each cell is 3x to
/// 3.6x. Nested `<div>`s, floating or not, stay linear (40 deep: 1 ms), so
/// only tables count. Real newsletters nest 6 to 12 tables. Past 20 every
/// shape measured runs well past [`Budget::DEFAULT`]'s two seconds (the
/// 3x shapes for hours), so it is not worth trying; between 13 and 20 the
/// deadline decides.
pub const MAX_TABLE_DEPTH: usize = 20;

/// How long a [`layout`] may take.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Budget {
    /// Longest wait for the engine while another layout holds it
    /// ([`Error::Busy`] past it).
    pub wait: Duration,
    /// Longest the layout may run once it has the engine (both passes,
    /// when wide mail is shrunk to fit; [`Error::TimedOut`] past it).
    pub run: Duration,
    /// Mail nesting tables deeper than this is not tried
    /// ([`Error::TooDeep`]); `None`: any depth.
    pub max_depth: Option<usize>,
    /// Waiting and running together end here at the latest (a budget
    /// shared by several layouts); `None`: no such end.
    pub until: Option<Instant>,
    /// A layout ahead of time, in the background: it does not start while
    /// a layout that does not yield is waiting for the engine, and stops
    /// ([`Error::GaveWay`]) as soon as one starts waiting, so the layout
    /// the user waits for never queues behind it.
    pub yields: bool,
}

impl Budget {
    /// A layout on demand: a mail being opened or resized.
    pub const DEFAULT: Budget = Budget {
        wait: Duration::from_secs(3),
        run: Duration::from_secs(2),
        max_depth: Some(MAX_TABLE_DEPTH),
        until: None,
        yields: false,
    };

    /// Waiting and running together end at `until`.
    pub fn until(until: Instant) -> Budget {
        let left = until.saturating_duration_since(Instant::now());
        Budget {
            wait: left,
            run: left,
            until: Some(until),
            ..Budget::DEFAULT
        }
    }
}

impl Default for Budget {
    fn default() -> Self {
        Budget::DEFAULT
    }
}

/// How deeply `html` nests `<table>`s: a byte scan of its tags (no
/// parsing), so it costs next to nothing next to a layout.
pub fn table_depth(html: &str) -> usize {
    let bytes = html.as_bytes();
    let (mut depth, mut deepest) = (0usize, 0usize);
    let mut at = 0;
    while let Some(offset) = bytes[at..].iter().position(|&b| b == b'<') {
        at += offset + 1;
        let closing = bytes.get(at) == Some(&b'/');
        let name = at + usize::from(closing);
        let is_table = bytes
            .get(name..name + 5)
            .is_some_and(|tag| tag.eq_ignore_ascii_case(b"table"))
            && bytes
                .get(name + 5)
                .is_none_or(|&b| b == b'>' || b == b'/' || b.is_ascii_whitespace());
        if !is_table {
            continue;
        }
        if closing {
            depth = depth.saturating_sub(1);
        } else {
            depth += 1;
            deepest = deepest.max(depth);
        }
    }
    deepest
}

/// litehtml keeps process-wide state that is not safe to share between
/// threads (its interned-string table hands out references into a vector
/// that other documents grow, and a static map of property keywords is
/// filled in on use), so one document at a time.
static ENGINE: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

/// The layout deadline of this thread (litehtml-sys, RumoMail's patch):
/// armed while alive, cleared when dropped (also on a panic).
struct Deadline;

impl Deadline {
    fn arm(run: Duration) -> Deadline {
        // SAFETY: sets a thread-local in litehtml; no pointers.
        unsafe { litehtml_sys::lh_render_deadline_set(run.as_secs_f64()) };
        Deadline
    }

    fn expired(&self) -> bool {
        // SAFETY: reads a thread-local in litehtml.
        unsafe { litehtml_sys::lh_render_deadline_expired() != 0 }
    }

    /// This layout gives way to one that does not ([`Waiting`]).
    fn yielding(&self) {
        // SAFETY: sets a thread-local in litehtml.
        unsafe { litehtml_sys::lh_render_deadline_yielding(1) };
    }

    /// It stopped to give way, not because its time ran out.
    fn yielded(&self) -> bool {
        // SAFETY: reads a thread-local in litehtml.
        unsafe { litehtml_sys::lh_render_deadline_yielded() != 0 }
    }
}

/// A layout that does not yield, waiting for the engine (litehtml-sys,
/// RumoMail's patch: a process-wide count that stops yielding layouts).
struct Waiting;

impl Waiting {
    fn start() -> Waiting {
        // SAFETY: an atomic add in litehtml.
        unsafe { litehtml_sys::lh_render_waiting_add(1) };
        Waiting
    }

    /// Whether any is waiting.
    fn any() -> bool {
        // SAFETY: an atomic load in litehtml.
        unsafe { litehtml_sys::lh_render_waiting() > 0 }
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        // SAFETY: an atomic add in litehtml.
        unsafe { litehtml_sys::lh_render_waiting_add(-1) };
    }
}

impl Drop for Deadline {
    fn drop(&mut self) {
        // SAFETY: clears a thread-local in litehtml.
        unsafe { litehtml_sys::lh_render_deadline_clear() };
    }
}

/// Lay out `prepared` for a column `width` app pixels wide, within
/// `budget`. `image_size` gives the natural size of an image the app has
/// (by `src` as written); unknown images are laid out from their
/// `width`/`height` attributes or as empty. Blocking: call it on a
/// background thread.
pub fn layout(
    prepared: &Prepared,
    width: f32,
    measure: &dyn Measure,
    image_size: &dyn Fn(&str) -> Option<(f32, f32)>,
    budget: Budget,
) -> Result<Layout, Error> {
    let width = width.max(1.);
    if let Some(max) = budget.max_depth {
        let depth = table_depth(&prepared.html);
        if depth > max {
            return Err(Error::TooDeep(depth));
        }
    }
    let mut wait = budget.wait;
    if let Some(until) = budget.until {
        wait = wait.min(until.saturating_duration_since(Instant::now()));
    }
    let _engine = if budget.yields {
        if Waiting::any() {
            return Err(Error::GaveWay);
        }
        let engine = ENGINE.try_lock_for(wait).ok_or(Error::Busy)?;
        if Waiting::any() {
            return Err(Error::GaveWay);
        }
        engine
    } else {
        match ENGINE.try_lock() {
            Some(engine) => engine,
            None => {
                // A yielding layout holding the engine stops for this one.
                let _waiting = Waiting::start();
                ENGINE.try_lock_for(wait).ok_or(Error::Busy)?
            }
        }
    };
    let started = Instant::now();
    let mut run = budget.run;
    if let Some(until) = budget.until {
        run = run.min(until.saturating_duration_since(started));
    }
    let deadline = Deadline::arm(run);
    if budget.yields {
        deadline.yielding();
    }
    let timed_out = || {
        if deadline.yielded() {
            Error::GaveWay
        } else {
            Error::TimedOut(started.elapsed())
        }
    };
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
    if deadline.expired() {
        // Half laid out: dropped, never drawn.
        return Err(timed_out());
    }
    // Fixed-width mail (a 600 px table in a narrower column): lay it out at
    // its own width and shrink it to fit, within reason.
    let content = document.width();
    let mut scale = 1.;
    if content > width + 0.5 {
        scale = (width / content).max(MIN_SCALE);
        let _ = document.render(width / scale);
        if deadline.expired() {
            return Err(timed_out());
        }
    }
    drop(deadline);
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
