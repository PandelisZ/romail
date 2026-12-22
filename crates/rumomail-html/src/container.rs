//! The litehtml container: text measured by the app, draw calls recorded.

use crate::words::CONTINUES;
use crate::{Item, LineStyle, MarkerShape, Radii, Rect, Repeat, Rgba, Side};
use litehtml::{
    BackgroundLayer, BackgroundRepeat, BorderRadiuses, BorderStyle, Borders, Color, ConicGradient,
    DocumentContainer, DrawContext, FontDescription, FontHandle, FontMetrics, FontStyle,
    LinearGradient, ListMarker, ListStyleType, MediaFeatures, MediaType, Position, RadialGradient,
    Size, TextDecorationLine, TextTransform,
};
use std::cell::RefCell;
use std::collections::HashSet;

/// A font the app made for a [`FontSpec`]; opaque here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct FontKey(pub u32);

/// A font as CSS describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct FontSpec {
    /// The `font-family` list, unquoted, in order (generic names such as
    /// `sans-serif` included as written).
    pub families: Vec<String>,
    /// Size in CSS pixels.
    pub size: f32,
    /// CSS weight (100 to 900).
    pub weight: u16,
    pub italic: bool,
    pub underline: bool,
    pub overline: bool,
    pub line_through: bool,
    /// The decoration colour when CSS sets one (else the text's colour).
    pub decoration_color: Option<Rgba>,
}

/// Vertical metrics of a font, in CSS pixels (descent positive, below the
/// baseline).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Metrics {
    pub ascent: f32,
    pub descent: f32,
    pub x_height: f32,
    /// Width of "0" (the CSS `ch` unit).
    pub ch_width: f32,
}

/// Text measurement, provided by the app (the same text system that draws
/// the result, so widths match).
pub trait Measure {
    /// Make (or find) the font for `spec`.
    fn font(&self, spec: &FontSpec) -> (FontKey, Metrics);
    /// Advance width of `text` in `font`, in CSS pixels.
    fn text_width(&self, text: &str, font: FontKey) -> f32;
}

pub(crate) fn rect(position: Position) -> Rect {
    Rect {
        x: position.x,
        y: position.y,
        width: position.width,
        height: position.height,
    }
}

fn rgba(color: Color) -> Rgba {
    Rgba {
        r: color.r,
        g: color.g,
        b: color.b,
        a: color.a,
    }
}

fn radii(radii: BorderRadiuses) -> Radii {
    Radii {
        top_left: radii.top_left_x.max(0.),
        top_right: radii.top_right_x.max(0.),
        bottom_right: radii.bottom_right_x.max(0.),
        bottom_left: radii.bottom_left_x.max(0.),
    }
}

/// What a [`Recorder`] collected.
#[derive(Default)]
pub(crate) struct Recorded {
    pub(crate) items: Vec<Item>,
    /// Every image asked for, in first-use order.
    pub(crate) images: Vec<String>,
    seen_images: HashSet<String>,
}

/// A font litehtml asked for.
#[derive(Clone, Copy)]
struct MadeFont {
    key: FontKey,
    metrics: Metrics,
    /// The link whose text uses it (from its `text-emphasis-color`).
    link: Option<u32>,
}

/// Records what litehtml draws.
pub(crate) struct Recorder<'a> {
    measure: &'a dyn Measure,
    image_size: &'a dyn Fn(&str) -> Option<(f32, f32)>,
    width: f32,
    image_marker: &'a str,
    /// Font handle `n + 1` is `fonts[n]`.
    fonts: Vec<MadeFont>,
    clips: Vec<Rect>,
    out: &'a RefCell<Recorded>,
}

impl<'a> Recorder<'a> {
    pub(crate) fn new(
        measure: &'a dyn Measure,
        image_size: &'a dyn Fn(&str) -> Option<(f32, f32)>,
        width: f32,
        image_marker: &'a str,
        out: &'a RefCell<Recorded>,
    ) -> Self {
        Self {
            measure,
            image_size,
            width,
            image_marker,
            fonts: Vec::new(),
            clips: Vec::new(),
            out,
        }
    }

    fn font(&self, handle: FontHandle) -> Option<MadeFont> {
        handle
            .0
            .checked_sub(1)
            .and_then(|index| self.fonts.get(index))
            .copied()
    }

    fn clip(&self) -> Option<Rect> {
        self.clips.last().copied()
    }

    fn push(&self, item: Item) {
        self.out.borrow_mut().items.push(item);
    }

    /// An image `src` without the link marker [`crate::prepare`] added, and
    /// the link it marks.
    fn image_src<'s>(&self, src: &'s str) -> (&'s str, Option<u32>) {
        if let Some(at) = src.rfind(self.image_marker)
            && let Ok(link) = src[at + self.image_marker.len()..].parse::<u32>()
        {
            return (&src[..at], Some(link));
        }
        (src, None)
    }

    fn want_image(&self, src: &str) {
        let mut out = self.out.borrow_mut();
        if !src.is_empty() && out.seen_images.insert(src.to_owned()) {
            out.images.push(src.to_owned());
        }
    }
}

fn families(list: &str) -> Vec<String> {
    list.split(',')
        .map(|name| name.trim().trim_matches(['"', '\'']).trim().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

fn line_style(style: BorderStyle) -> Option<LineStyle> {
    match style {
        BorderStyle::None | BorderStyle::Hidden => None,
        BorderStyle::Dotted => Some(LineStyle::Dotted),
        BorderStyle::Dashed => Some(LineStyle::Dashed),
        _ => Some(LineStyle::Solid),
    }
}

/// CSS angle (0: to top, clockwise) of the line from `start` to `end`.
fn css_angle(start: litehtml::Point, end: litehtml::Point) -> f32 {
    let (dx, dy) = (end.x - start.x, end.y - start.y);
    if dx == 0. && dy == 0. {
        return 180.;
    }
    dx.atan2(-dy).to_degrees().rem_euclid(360.)
}

impl DocumentContainer for Recorder<'_> {
    fn create_font(&mut self, descr: &FontDescription) -> (FontHandle, FontMetrics) {
        let decoration = descr.decoration_line();
        let decoration_color = descr.decoration_color();
        let spec = FontSpec {
            families: families(descr.family()),
            size: descr.size().max(1.),
            weight: descr.weight().clamp(1, 1000) as u16,
            italic: !matches!(descr.style(), FontStyle::Normal),
            underline: decoration.contains(TextDecorationLine::UNDERLINE),
            overline: decoration.contains(TextDecorationLine::OVERLINE),
            line_through: decoration.contains(TextDecorationLine::LINE_THROUGH),
            decoration_color: (decoration_color.a > 0).then(|| rgba(decoration_color)),
        };
        let (key, metrics) = self.measure.font(&spec);
        let emphasis = descr.emphasis_color();
        let link = crate::prepare::link_of_color(emphasis.r, emphasis.g, emphasis.b, emphasis.a)
            .map(|link| link as u32);
        self.fonts.push(MadeFont { key, metrics, link });
        let size = spec.size;
        (
            FontHandle(self.fonts.len()),
            FontMetrics {
                font_size: size,
                height: (metrics.ascent + metrics.descent).ceil(),
                ascent: metrics.ascent,
                descent: metrics.descent,
                x_height: metrics.x_height,
                ch_width: metrics.ch_width,
                draw_spaces: true,
                sub_shift: size * 0.3,
                super_shift: size * 0.4,
            },
        )
    }

    fn delete_font(&mut self, _font: FontHandle) {}

    fn text_width(&self, text: &str, font: FontHandle) -> f32 {
        let text = text.strip_suffix(CONTINUES).unwrap_or(text);
        match self.font(font) {
            Some(made) => self.measure.text_width(text, made.key),
            None => 0.,
        }
    }

    fn draw_text(
        &mut self,
        _hdc: DrawContext,
        text: &str,
        font: FontHandle,
        color: Color,
        pos: Position,
    ) {
        let Some(made) = self.font(font) else {
            return;
        };
        let (text, continues) = match text.strip_suffix(CONTINUES) {
            Some(text) => (text, true),
            None => (text, false),
        };
        if text.is_empty() || color.a == 0 {
            return;
        }
        let rect = rect(pos);
        self.push(Item::Text {
            rect,
            baseline: rect.bottom() - made.metrics.descent,
            text: text.to_owned(),
            font: made.key,
            color: rgba(color),
            link: made.link,
            continues,
            clip: self.clip(),
        });
    }

    fn default_font_size(&self) -> f32 {
        16.
    }

    fn default_font_name(&self) -> &str {
        "sans-serif"
    }

    fn draw_list_marker(&mut self, _hdc: DrawContext, marker: &ListMarker) {
        let rect = rect(marker.pos());
        let (image, _) = self.image_src(marker.image());
        if !image.is_empty() {
            self.want_image(image);
            self.push(Item::Image {
                src: image.to_owned(),
                rect,
                area: rect,
                repeat: Repeat::None,
                radii: Radii::default(),
                link: None,
                clip: self.clip(),
            });
            return;
        }
        let shape = match marker.marker_type() {
            ListStyleType::Disc => MarkerShape::Disc,
            ListStyleType::Circle => MarkerShape::Circle,
            ListStyleType::Square => MarkerShape::Square,
            _ => return,
        };
        self.push(Item::Marker {
            rect,
            shape,
            color: rgba(marker.color()),
            clip: self.clip(),
        });
    }

    fn load_image(&mut self, src: &str, _baseurl: &str, _redraw_on_ready: bool) {
        self.want_image(self.image_src(src).0);
    }

    fn get_image_size(&self, src: &str, _baseurl: &str) -> Size {
        match (self.image_size)(self.image_src(src).0) {
            Some((width, height)) => Size { width, height },
            None => Size::default(),
        }
    }

    fn draw_image(&mut self, _hdc: DrawContext, layer: &BackgroundLayer, url: &str, _base: &str) {
        let (url, link) = self.image_src(url);
        if url.is_empty() {
            return;
        }
        self.want_image(url);
        let repeat = match layer.repeat() {
            BackgroundRepeat::NoRepeat => Repeat::None,
            BackgroundRepeat::RepeatX => Repeat::X,
            BackgroundRepeat::RepeatY => Repeat::Y,
            _ => Repeat::Both,
        };
        self.push(Item::Image {
            src: url.to_owned(),
            rect: rect(layer.origin_box()),
            area: rect(layer.clip_box()),
            repeat,
            radii: radii(layer.border_radius()),
            link,
            clip: self.clip(),
        });
    }

    fn draw_solid_fill(&mut self, _hdc: DrawContext, layer: &BackgroundLayer, color: Color) {
        if color.a == 0 {
            return;
        }
        self.push(Item::Fill {
            rect: rect(layer.clip_box()),
            color: rgba(color),
            radii: radii(layer.border_radius()),
            clip: self.clip(),
        });
    }

    fn draw_linear_gradient(
        &mut self,
        _hdc: DrawContext,
        layer: &BackgroundLayer,
        gradient: &LinearGradient,
    ) {
        let points = gradient.color_points();
        let (Some(first), Some(last)) = (points.first(), points.last()) else {
            return;
        };
        self.push(Item::Gradient {
            rect: rect(layer.clip_box()),
            angle: css_angle(gradient.start(), gradient.end()),
            from: (rgba(first.color), first.offset.clamp(0., 1.)),
            to: (rgba(last.color), last.offset.clamp(0., 1.)),
            radii: radii(layer.border_radius()),
            clip: self.clip(),
        });
    }

    fn draw_radial_gradient(
        &mut self,
        _hdc: DrawContext,
        layer: &BackgroundLayer,
        gradient: &RadialGradient,
    ) {
        // Drawn as its outer colour: rare in mail, and never the content.
        if let Some(point) = gradient.color_points().last() {
            self.draw_solid_fill(DrawContext::default(), layer, point.color);
        }
    }

    fn draw_conic_gradient(
        &mut self,
        _hdc: DrawContext,
        layer: &BackgroundLayer,
        gradient: &ConicGradient,
    ) {
        if let Some(point) = gradient.color_points().first() {
            self.draw_solid_fill(DrawContext::default(), layer, point.color);
        }
    }

    fn draw_borders(
        &mut self,
        _hdc: DrawContext,
        borders: &Borders,
        draw_pos: Position,
        _root: bool,
    ) {
        let side = |border: litehtml::Border| match line_style(border.style) {
            Some(style) if border.width > 0. && border.color.a > 0 => Side {
                width: border.width,
                color: rgba(border.color),
                style,
            },
            _ => Side {
                width: 0.,
                color: Rgba::default(),
                style: LineStyle::Solid,
            },
        };
        let sides = [
            side(borders.top),
            side(borders.right),
            side(borders.bottom),
            side(borders.left),
        ];
        if sides.iter().all(|side| side.width <= 0.) {
            return;
        }
        self.push(Item::Border {
            rect: rect(draw_pos),
            sides,
            radii: radii(borders.radius),
            clip: self.clip(),
        });
    }

    fn transform_text(&self, text: &str, tt: TextTransform) -> String {
        match tt {
            TextTransform::Uppercase => text.to_uppercase(),
            TextTransform::Lowercase => text.to_lowercase(),
            TextTransform::Capitalize => {
                let mut chars = text.chars();
                match chars.next() {
                    Some(first) => first.to_uppercase().chain(chars).collect(),
                    None => String::new(),
                }
            }
            _ => text.to_owned(),
        }
    }

    /// Never: a mail's `@import` and stylesheet links load nothing.
    fn import_css(&self, _url: &str, _baseurl: &str) -> (String, Option<String>) {
        (String::new(), None)
    }

    fn set_clip(&mut self, pos: Position, _radius: BorderRadiuses) {
        let clip = rect(pos);
        let clip = match self.clip() {
            Some(outer) => outer.intersect(&clip),
            None => clip,
        };
        self.clips.push(clip);
    }

    fn del_clip(&mut self) {
        self.clips.pop();
    }

    fn get_viewport(&self) -> Position {
        Position {
            x: 0.,
            y: 0.,
            width: self.width,
            height: self.width * 1.5,
        }
    }

    fn get_media_features(&self) -> MediaFeatures {
        MediaFeatures {
            media_type: MediaType::Screen,
            width: self.width,
            height: self.width * 1.5,
            device_width: self.width,
            device_height: self.width * 1.5,
            color: 8,
            color_index: 0,
            monochrome: 0,
            resolution: 96.,
        }
    }
}
