//! The GPUI element that paints a laid-out mail ([`rumomail_html::Layout`])
//! and makes it interactive: link clicks (opened through the reader's link
//! path), the hand cursor over links, and text selection by dragging.
//!
//! Only what is on screen is painted: the element's visible part is found
//! from the content mask and items outside it are skipped. Text is shaped
//! by the window's text system at the laid-out size (times the layout's
//! scale), so glyphs are the app's own and sharp at any resolution.

use super::images::ImageState;
use super::measure::{FontRegistry, HtmlFont};
use gpui::{
    App, Background, BorderStyle, Bounds, Corners, CursorStyle, Edges, Element, ElementId,
    GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ShapedLine, SharedString,
    StrikethroughStyle, Style, TextAlign, TextRun, UnderlineStyle, Window, fill, linear_color_stop,
    linear_gradient, point, px, quad, size,
};
use rumomail_html::{Item, Layout, LineStyle, MarkerShape, Radii, Rect, Repeat, Rgba};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

/// A drag shorter than this (window pixels) is a click.
const CLICK_SLOP: f32 = 3.;
/// Copies of a repeated background image drawn at most.
const MAX_TILES: usize = 400;

/// A place in the text: a text item and a byte offset into its text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Caret {
    pub item: usize,
    pub offset: usize,
}

/// Per-message interaction state, kept by the reader across frames.
#[derive(Default)]
pub struct ViewState {
    /// `(anchor, head)` of the selection.
    pub selection: Option<(Caret, Caret)>,
    /// Where the left button went down (window coordinates) and the caret
    /// there.
    pressed: Option<(Point<Pixels>, Option<Caret>)>,
    dragging: bool,
    /// The link under the mouse and the rectangle it is in (document
    /// coordinates), for the tooltip.
    pub hovered: Option<(usize, Rect)>,
}

impl ViewState {
    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    /// The selected text, lines separated by `\n`.
    pub fn selected_text(&self, layout: &Layout) -> Option<String> {
        let (anchor, head) = self.selection?;
        let (start, end) = if anchor <= head {
            (anchor, head)
        } else {
            (head, anchor)
        };
        if start == end {
            return None;
        }
        let mut out = String::new();
        let mut last_line: Option<Rect> = None;
        // A long word cut to wrap: its pieces join without a line break.
        let mut within_word = false;
        for index in start.item..=end.item.min(layout.items.len().saturating_sub(1)) {
            let Some(Item::Text {
                text,
                rect,
                continues,
                ..
            }) = layout.items.get(index)
            else {
                continue;
            };
            let from = if index == start.item { start.offset } else { 0 };
            let to = if index == end.item {
                end.offset
            } else {
                text.len()
            };
            let Some(part) = text.get(from.min(text.len())..to.min(text.len())) else {
                continue;
            };
            if let Some(last) = last_line
                && rect.y >= last.bottom() - 1.
                && !within_word
            {
                out.push('\n');
            }
            last_line = Some(*rect);
            within_word = *continues;
            out.push_str(part);
        }
        let out = out
            .lines()
            .map(str::trim_end)
            .collect::<Vec<_>>()
            .join("\n");
        (!out.trim().is_empty()).then_some(out)
    }
}

/// What the element draws with besides the layout.
#[derive(Clone)]
pub struct Paint {
    /// Images by `src` as litehtml names them.
    pub images: Rc<HashMap<String, ImageState>>,
    pub fonts: Arc<FontRegistry>,
    /// Behind images that are loading, blocked or broken.
    pub missing_image: Hsla,
    pub selection: Hsla,
    /// No colour (the inside of a border).
    pub clear: Hsla,
    /// The page is darkened (`rumomail_html::dark`): photos are dimmed a
    /// little and dark logos on transparency get a light plate. Images are
    /// never inverted.
    pub dark: bool,
    /// Over a photo on a darkened page ([`crate::theme::Theme::mail_page_dark_veil`]).
    pub veil: Hsla,
    /// Under a dark logo on a darkened page ([`crate::theme::Theme::mail_page_dark_plate`]).
    pub plate: Hsla,
}

/// Room around a logo on its plate (document pixels).
const PLATE_MARGIN: f32 = 4.;

/// The element. `layout` is `None` until the first layout is ready: the
/// element then only takes `placeholder_height` and reports its width.
pub struct DesignedBody {
    id: ElementId,
    layout: Option<Arc<Layout>>,
    placeholder_height: f32,
    paint: Paint,
    view: Rc<RefCell<ViewState>>,
    on_width: OnWidth,
    on_link: OnLink,
}

/// Called with the width the element is drawn at.
pub type OnWidth = Rc<dyn Fn(f32, &mut Window, &mut App)>;
/// Called with the `href` of a clicked link.
pub type OnLink = Rc<dyn Fn(&str, &mut Window, &mut App)>;

impl DesignedBody {
    pub fn new(
        id: impl Into<ElementId>,
        layout: Option<Arc<Layout>>,
        placeholder_height: f32,
        paint: Paint,
        view: Rc<RefCell<ViewState>>,
        on_width: OnWidth,
        on_link: OnLink,
    ) -> Self {
        Self {
            id: id.into(),
            layout,
            placeholder_height,
            paint,
            view,
            on_width,
            on_link,
        }
    }
}

pub fn color(rgba: Rgba) -> Hsla {
    gpui::Rgba {
        r: f32::from(rgba.r) / 255.,
        g: f32::from(rgba.g) / 255.,
        b: f32::from(rgba.b) / 255.,
        a: f32::from(rgba.a) / 255.,
    }
    .into()
}

/// Document geometry to window geometry.
#[derive(Clone, Copy)]
struct Placement {
    origin: Point<Pixels>,
    scale: f32,
}

impl Placement {
    fn bounds(&self, rect: Rect) -> Bounds<Pixels> {
        Bounds::new(
            point(
                self.origin.x + px(rect.x * self.scale),
                self.origin.y + px(rect.y * self.scale),
            ),
            size(px(rect.width * self.scale), px(rect.height * self.scale)),
        )
    }

    fn radii(&self, radii: Radii) -> Corners<Pixels> {
        Corners {
            top_left: px(radii.top_left * self.scale),
            top_right: px(radii.top_right * self.scale),
            bottom_right: px(radii.bottom_right * self.scale),
            bottom_left: px(radii.bottom_left * self.scale),
        }
    }

    /// A window point in document coordinates.
    fn to_document(self, position: Point<Pixels>) -> (f32, f32) {
        (
            f32::from(position.x - self.origin.x) / self.scale,
            f32::from(position.y - self.origin.y) / self.scale,
        )
    }
}

/// The link under a document point: its index and the rectangle hit.
fn link_at(layout: &Layout, x: f32, y: f32) -> Option<(usize, Rect)> {
    layout.links.iter().enumerate().find_map(|(index, link)| {
        link.rects
            .iter()
            .find(|rect| rect.contains(x, y))
            .map(|rect| (index, *rect))
    })
}

/// Shape one text item at its drawn size.
fn shape(
    text: &str,
    font: &HtmlFont,
    color: Hsla,
    scale: f32,
    window: &Window,
) -> (ShapedLine, Pixels) {
    let size = px((font.size * scale).max(1.));
    let decoration = font.decoration_color.map_or(color, self::color);
    let thickness = px((font.size * scale / 14.).clamp(1., 3.));
    let run = TextRun {
        len: text.len(),
        font: font.font.clone(),
        color,
        background_color: None,
        underline: font.underline.then_some(UnderlineStyle {
            thickness,
            color: Some(decoration),
            wavy: false,
        }),
        strikethrough: font.line_through.then_some(StrikethroughStyle {
            thickness,
            color: Some(decoration),
        }),
    };
    let text: SharedString = if text.contains(['\n', '\r']) {
        text.replace(['\n', '\r'], " ").into()
    } else {
        SharedString::from(text.to_owned())
    };
    let line = window.text_system().shape_line(text, size, &[run], None);
    (line, size)
}

/// The caret nearest a document point: in the text item under it, else
/// the nearest item on that line, else the nearest line.
fn caret_at(
    layout: &Layout,
    fonts: &FontRegistry,
    x: f32,
    y: f32,
    scale: f32,
    window: &Window,
) -> Option<Caret> {
    let mut best: Option<(f32, f32, usize)> = None;
    for (index, item) in layout.items.iter().enumerate() {
        let Item::Text { rect, .. } = item else {
            continue;
        };
        let dy = if y < rect.y {
            rect.y - y
        } else if y >= rect.bottom() {
            y - rect.bottom()
        } else {
            0.
        };
        let dx = if x < rect.x {
            rect.x - x
        } else if x >= rect.right() {
            x - rect.right()
        } else {
            0.
        };
        if best.is_none_or(|(by, bx, _)| (dy, dx) < (by, bx)) {
            best = Some((dy, dx, index));
        }
    }
    let (_, _, index) = best?;
    let Item::Text {
        rect, text, font, ..
    } = &layout.items[index]
    else {
        return None;
    };
    let offset = if x <= rect.x {
        0
    } else if x >= rect.right() {
        text.len()
    } else {
        let font = fonts.get(*font)?;
        let (line, _) = shape(text, &font, Hsla::default(), scale, window);
        line.closest_index_for_x(px((x - rect.x) * scale))
            .min(text.len())
    };
    Some(Caret {
        item: index,
        offset,
    })
}

pub struct Prepainted {
    hitbox: Hitbox,
}

impl Element for DesignedBody {
    type RequestLayoutState = ();
    type PrepaintState = Option<Prepainted>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let height = self
            .layout
            .as_ref()
            .map_or(self.placeholder_height, |layout| layout.height.max(1.));
        let mut style = Style::default();
        style.size.width = gpui::relative(1.).into();
        style.size.height = px(height).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Prepainted> {
        let width = f32::from(bounds.size.width);
        if width > 1.
            && self
                .layout
                .as_ref()
                .is_none_or(|layout| (layout.width - width).abs() > 0.5)
        {
            // Laid out for another width (or not yet): ask for this one.
            // Not now: the reader is being drawn.
            let on_width = self.on_width.clone();
            window.defer(cx, move |window, cx| on_width(width, window, cx));
        }
        self.layout.as_ref()?;
        Some(Prepainted {
            hitbox: window.insert_hitbox(bounds, HitboxBehavior::Normal),
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        prepainted: &mut Option<Prepainted>,
        window: &mut Window,
        cx: &mut App,
    ) {
        let (Some(layout), Some(prepainted)) = (self.layout.clone(), prepainted.take()) else {
            return;
        };
        let placement = Placement {
            origin: bounds.origin,
            scale: layout.scale,
        };
        let hitbox = prepainted.hitbox;
        let view_id = window.current_view();

        // Cursor: a hand over links, an I-beam elsewhere.
        if hitbox.is_hovered(window) {
            let (x, y) = placement.to_document(window.mouse_position());
            let style = if link_at(&layout, x, y).is_some() {
                CursorStyle::PointingHand
            } else {
                CursorStyle::IBeam
            };
            window.set_cursor_style(style, &hitbox);
        }

        let visible = window.content_mask().bounds.intersect(&bounds);
        if visible.size.height > px(0.) && visible.size.width > px(0.) {
            window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
                paint_items(
                    &layout,
                    &self.paint,
                    &self.view.borrow(),
                    placement,
                    visible,
                    window,
                    cx,
                );
            });
        }

        // Mouse: select by dragging, open a link on a click.
        let view = self.view.clone();
        let fonts = self.paint.fonts.clone();
        let down_layout = layout.clone();
        let down_hitbox = hitbox.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if !phase.bubble() || event.button != MouseButton::Left {
                return;
            }
            if !down_hitbox.is_hovered(window) {
                return;
            }
            let (x, y) = placement.to_document(event.position);
            let caret = caret_at(&down_layout, &fonts, x, y, placement.scale, window);
            let mut view = view.borrow_mut();
            view.pressed = Some((event.position, caret));
            view.dragging = false;
            if view.selection.take().is_some() {
                cx.notify(view_id);
            }
        });

        let view = self.view.clone();
        let fonts = self.paint.fonts.clone();
        let move_layout = layout.clone();
        let move_hitbox = hitbox.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if !phase.bubble() {
                return;
            }
            let mut state = view.borrow_mut();
            let Some((start, anchor)) = state.pressed else {
                // Hovering: which link (if any) is under the mouse.
                let hovered = move_hitbox
                    .is_hovered(window)
                    .then(|| {
                        let (x, y) = placement.to_document(event.position);
                        link_at(&move_layout, x, y)
                    })
                    .flatten();
                if hovered.map(|(link, _)| link) != state.hovered.map(|(link, _)| link) {
                    state.hovered = hovered;
                    cx.notify(view_id);
                }
                return;
            };
            if event.pressed_button != Some(MouseButton::Left) {
                state.pressed = None;
                return;
            }
            let moved = (f32::from(event.position.x - start.x))
                .hypot(f32::from(event.position.y - start.y));
            if !state.dragging && moved < CLICK_SLOP {
                return;
            }
            state.dragging = true;
            let (x, y) = placement.to_document(event.position);
            if let (Some(anchor), Some(head)) = (
                anchor,
                caret_at(&move_layout, &fonts, x, y, placement.scale, window),
            ) {
                state.selection = Some((anchor, head));
                cx.notify(view_id);
            }
        });

        let view = self.view.clone();
        let on_link = self.on_link.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if !phase.bubble() || event.button != MouseButton::Left {
                return;
            }
            let pressed = {
                let mut state = view.borrow_mut();
                let pressed = state.pressed.take();
                let dragging = std::mem::take(&mut state.dragging);
                pressed.filter(|_| !dragging)
            };
            if pressed.is_none() || !hitbox.is_hovered(window) {
                return;
            }
            let (x, y) = placement.to_document(event.position);
            if let Some((link, _)) = link_at(&layout, x, y)
                && let Some(link) = layout.links.get(link)
            {
                let href = link.href.clone();
                on_link(&href, window, cx);
            }
        });
    }
}

fn paint_items(
    layout: &Layout,
    paint: &Paint,
    view: &ViewState,
    placement: Placement,
    visible: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    // The visible band in document coordinates (with a margin for glyphs
    // that reach outside their boxes).
    let top = f32::from(visible.top() - placement.origin.y) / placement.scale - 8.;
    let bottom = f32::from(visible.bottom() - placement.origin.y) / placement.scale + 8.;
    let selection = view
        .selection
        .map(|(a, b)| if a <= b { (a, b) } else { (b, a) });
    let mut fonts: HashMap<u32, Option<HtmlFont>> = HashMap::new();
    for (index, item) in layout.items.iter().enumerate() {
        let extent = item.bounds();
        if extent.bottom() < top || extent.y > bottom {
            continue;
        }
        let clip = item.clip().map(|clip| gpui::ContentMask {
            bounds: placement.bounds(clip),
        });
        window.with_content_mask(clip, |window| match item {
            Item::Fill {
                rect,
                color: c,
                radii,
                ..
            } => {
                window.paint_quad(
                    fill(placement.bounds(*rect), color(*c)).corner_radii(placement.radii(*radii)),
                );
            }
            Item::Gradient {
                rect,
                angle,
                from,
                to,
                radii,
                ..
            } => {
                let background: Background = linear_gradient(
                    *angle,
                    linear_color_stop(color(from.0), from.1),
                    linear_color_stop(color(to.0), to.1),
                );
                window.paint_quad(
                    fill(placement.bounds(*rect), background).corner_radii(placement.radii(*radii)),
                );
            }
            Item::Border {
                rect, sides, radii, ..
            } => paint_border(placement, *rect, sides, *radii, paint.clear, window),
            Item::Marker {
                rect,
                shape,
                color: c,
                ..
            } => {
                let bounds = placement.bounds(*rect);
                let round = bounds.size.width.min(bounds.size.height) / 2.;
                let paint_quad = match shape {
                    MarkerShape::Disc => fill(bounds, color(*c)).corner_radii(round),
                    MarkerShape::Square => fill(bounds, color(*c)),
                    MarkerShape::Circle => quad(
                        bounds,
                        round,
                        paint.clear,
                        px(1.),
                        color(*c),
                        BorderStyle::Solid,
                    ),
                };
                window.paint_quad(paint_quad);
            }
            Item::Image {
                src,
                rect,
                area,
                repeat,
                radii,
                ..
            } => paint_image(paint, placement, src, *rect, *area, *repeat, *radii, window),
            Item::Text {
                rect,
                baseline,
                text,
                font,
                color: c,
                ..
            } => {
                let Some(font) = fonts
                    .entry(font.0)
                    .or_insert_with(|| paint.fonts.get(*font))
                    .clone()
                else {
                    return;
                };
                let (line, _) = shape(text, &font, color(*c), placement.scale, window);
                let x = placement.origin.x + px(rect.x * placement.scale);
                let baseline = placement.origin.y + px(baseline * placement.scale);
                let line_top = baseline - line.ascent;
                if let Some((start, end)) = selection
                    && start.item <= index
                    && index <= end.item
                {
                    let from = if index == start.item { start.offset } else { 0 };
                    let to = if index == end.item {
                        end.offset
                    } else {
                        text.len()
                    };
                    if from < to {
                        let left = x + line.x_for_index(from);
                        let right = x + line.x_for_index(to);
                        let band = placement.bounds(*rect);
                        window.paint_quad(fill(
                            Bounds::new(
                                point(left, band.top()),
                                size(right - left, band.size.height),
                            ),
                            paint.selection,
                        ));
                    }
                }
                let height = line.ascent + line.descent;
                line.paint(
                    point(x, line_top),
                    height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                )
                .ok();
                if font.overline {
                    let thickness = px((font.size * placement.scale / 14.).clamp(1., 3.));
                    window.paint_quad(fill(
                        Bounds::new(point(x, line_top), size(line.width, thickness)),
                        font.decoration_color.map_or(color(*c), color),
                    ));
                }
            }
        });
    }
}

fn paint_border(
    placement: Placement,
    rect: Rect,
    sides: &[rumomail_html::Side; 4],
    radii: Radii,
    clear: Hsla,
    window: &mut Window,
) {
    let bounds = placement.bounds(rect);
    let corners = placement.radii(radii);
    let style = |line: LineStyle| match line {
        LineStyle::Solid => BorderStyle::Solid,
        LineStyle::Dashed | LineStyle::Dotted => BorderStyle::Dashed,
    };
    let width = |side: &rumomail_html::Side| px((side.width * placement.scale).max(0.5));
    let first = sides[0];
    let uniform = sides.iter().all(|side| {
        side.width == first.width && side.color == first.color && side.style == first.style
    });
    if uniform && first.width > 0. {
        let w = width(&first);
        window.paint_quad(quad(
            bounds,
            corners,
            clear,
            Edges {
                top: w,
                right: w,
                bottom: w,
                left: w,
            },
            color(first.color),
            style(first.style),
        ));
        return;
    }
    // Sides that differ: each on its own.
    for (index, side) in sides.iter().enumerate() {
        if side.width <= 0. {
            continue;
        }
        let w = width(side);
        let zero = px(0.);
        let edges = match index {
            0 => Edges {
                top: w,
                right: zero,
                bottom: zero,
                left: zero,
            },
            1 => Edges {
                top: zero,
                right: w,
                bottom: zero,
                left: zero,
            },
            2 => Edges {
                top: zero,
                right: zero,
                bottom: w,
                left: zero,
            },
            _ => Edges {
                top: zero,
                right: zero,
                bottom: zero,
                left: w,
            },
        };
        window.paint_quad(quad(
            bounds,
            corners,
            clear,
            edges,
            color(side.color),
            style(side.style),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_image(
    paint: &Paint,
    placement: Placement,
    src: &str,
    rect: Rect,
    area: Rect,
    repeat: Repeat,
    radii: Radii,
    window: &mut Window,
) {
    let area_bounds = placement.bounds(area);
    let one = placement.bounds(rect);
    match paint.images.get(src) {
        Some(ImageState::Ready(picture)) => {
            if one.size.width <= px(0.) || one.size.height <= px(0.) {
                return;
            }
            let corners = placement.radii(radii);
            // Over a photo on a darkened page: a veil that dims it a little.
            let veil = (paint.dark && picture.opaque).then_some(paint.veil);
            if repeat == Repeat::None {
                if paint.dark && picture.plate {
                    let margin = px(PLATE_MARGIN * placement.scale);
                    window.paint_quad(fill(one.dilate(margin), paint.plate).corner_radii(margin));
                }
                window
                    .paint_image(one, one, corners, picture.image.clone(), 0, false)
                    .ok();
                if let Some(veil) = veil {
                    window.paint_quad(fill(one, veil).corner_radii(corners));
                }
                return;
            }
            // Tiles from the image's position outwards, over the area.
            let (tile_w, tile_h) = (one.size.width, one.size.height);
            let start_x = if matches!(repeat, Repeat::X | Repeat::Both) {
                let back = ((one.left() - area_bounds.left()) / tile_w).ceil();
                one.left() - tile_w * back
            } else {
                one.left()
            };
            let start_y = if matches!(repeat, Repeat::Y | Repeat::Both) {
                let back = ((one.top() - area_bounds.top()) / tile_h).ceil();
                one.top() - tile_h * back
            } else {
                one.top()
            };
            let mut drawn = 0;
            let mut y = start_y;
            while y < area_bounds.bottom() && drawn < MAX_TILES {
                let mut x = start_x;
                while x < area_bounds.right() && drawn < MAX_TILES {
                    let tile = Bounds::new(point(x, y), size(tile_w, tile_h));
                    window
                        .paint_image(
                            area_bounds,
                            tile,
                            Corners::default(),
                            picture.image.clone(),
                            0,
                            false,
                        )
                        .ok();
                    drawn += 1;
                    if !matches!(repeat, Repeat::X | Repeat::Both) {
                        break;
                    }
                    x += tile_w;
                }
                if !matches!(repeat, Repeat::Y | Repeat::Both) {
                    break;
                }
                y += tile_h;
            }
            if let Some(veil) = veil {
                window.paint_quad(fill(area_bounds, veil));
            }
        }
        // Loading, blocked, broken: a quiet box where an `<img>` would be
        // (backgrounds stay empty, as in a browser without the image).
        _ if repeat == Repeat::None
            && area == rect
            && one.size.width > px(2.)
            && one.size.height > px(2.) =>
        {
            window.paint_quad(fill(one, paint.missing_image).corner_radii(placement.radii(radii)));
        }
        _ => {}
    }
}
