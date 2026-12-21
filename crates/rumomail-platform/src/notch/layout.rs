//! Geometry of the notch popup: a pure function of screen metrics, so it is
//! unit-tested without a window server.
//!
//! Coordinates are AppKit screen coordinates: points, origin at the bottom
//! left of the primary display, y growing upwards.

/// A rectangle in AppKit screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub const fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
    pub fn max_x(&self) -> f64 {
        self.x + self.width
    }
    pub fn max_y(&self) -> f64 {
        self.y + self.height
    }
    pub fn mid_x(&self) -> f64 {
        self.x + self.width / 2.0
    }
    pub fn is_empty(&self) -> bool {
        self.width <= 0.0 || self.height <= 0.0
    }
    pub fn contains(&self, other: &Rect) -> bool {
        other.x >= self.x - 0.001
            && other.y >= self.y - 0.001
            && other.max_x() <= self.max_x() + 0.001
            && other.max_y() <= self.max_y() + 0.001
    }
}

/// What the layout needs to know about one screen (read from `NSScreen`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScreenMetrics {
    /// `NSScreen.frame`.
    pub frame: Rect,
    /// `NSScreen.visibleFrame` (excludes the menu bar and the Dock).
    pub visible_frame: Rect,
    /// `NSScreen.safeAreaInsets.top`; greater than zero on a display with a
    /// camera housing.
    pub safe_area_top: f64,
    /// `NSScreen.auxiliaryTopLeftArea`: the usable strip left of the notch
    /// (empty when there is no notch).
    pub auxiliary_top_left: Option<Rect>,
    /// `NSScreen.auxiliaryTopRightArea`.
    pub auxiliary_top_right: Option<Rect>,
    /// The built-in display.
    pub built_in: bool,
}

impl ScreenMetrics {
    /// A plain display without a notch, for tests and fallbacks.
    pub fn plain(frame: Rect, menu_bar_height: f64) -> Self {
        Self {
            frame,
            visible_frame: Rect::new(
                frame.x,
                frame.y,
                frame.width,
                frame.height - menu_bar_height,
            ),
            safe_area_top: 0.0,
            auxiliary_top_left: None,
            auxiliary_top_right: None,
            built_in: false,
        }
    }

    /// Height of the menu bar on this screen (0 when it is hidden).
    pub fn menu_bar_height(&self) -> f64 {
        (self.frame.max_y() - self.visible_frame.max_y()).max(0.0)
    }

    /// The camera housing, if this screen has one.
    ///
    /// The notch spans from the right edge of the top-left auxiliary area to
    /// the left edge of the top-right one and is `safe_area_top` tall. When
    /// the auxiliary areas are missing or implausible the width falls back
    /// to [`FALLBACK_NOTCH_WIDTH`], centred.
    pub fn notch(&self) -> Option<Rect> {
        if self.safe_area_top <= 0.0 {
            return None;
        }
        let height = self.safe_area_top;
        let y = self.frame.max_y() - height;
        let from_aux = match (self.auxiliary_top_left, self.auxiliary_top_right) {
            (Some(left), Some(right)) if !left.is_empty() && !right.is_empty() => {
                let (x0, x1) = (left.max_x(), right.x);
                let width = x1 - x0;
                // Sanity: a real notch is narrow and roughly centred.
                let centred = ((x0 + x1) / 2.0 - self.frame.mid_x()).abs() < self.frame.width * 0.1;
                (width >= MIN_NOTCH_WIDTH && width <= self.frame.width * 0.4 && centred)
                    .then(|| Rect::new(x0, y, width, height))
            }
            _ => None,
        };
        Some(from_aux.unwrap_or_else(|| {
            Rect::new(
                self.frame.mid_x() - FALLBACK_NOTCH_WIDTH / 2.0,
                y,
                FALLBACK_NOTCH_WIDTH,
                height,
            )
        }))
    }
}

/// Notch width assumed when the auxiliary areas cannot be used (14"/16"
/// MacBook Pro notches are about 185 pt wide).
pub const FALLBACK_NOTCH_WIDTH: f64 = 185.0;
const MIN_NOTCH_WIDTH: f64 = 60.0;
/// Gap between the menu bar and the pill on displays without a notch.
pub const PILL_GAP: f64 = 8.0;
/// Margin kept to the screen edges.
pub const EDGE_MARGIN: f64 = 8.0;
/// Radius of the concave corners where the notch shape meets the top edge.
pub const NOTCH_EAR_RADIUS: f64 = 8.0;
/// Radius of the popup's bottom corners when it hangs from the notch.
pub const NOTCH_CORNER_RADIUS: f64 = 22.0;
/// Corner radius of the free-floating pill.
pub const PILL_CORNER_RADIUS: f64 = 22.0;

/// Animation timings, milliseconds.
pub const OPEN_MS: u64 = 420;
pub const CLOSE_MS: u64 = 280;
/// Shortest and longest time a popup may stay up, whatever the request says.
pub const MIN_DURATION_MS: u64 = 1_500;
pub const MAX_DURATION_MS: u64 = 60_000;

/// Clamp a requested auto-dismiss delay.
pub fn clamp_duration_ms(requested: u64) -> u64 {
    requested.clamp(MIN_DURATION_MS, MAX_DURATION_MS)
}

/// Where the popup attaches.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Anchor {
    /// Grows out of the camera housing.
    Notch { notch: Rect },
    /// Floats at top centre under the menu bar.
    Pill,
}

/// Size of the popup's content (the part below the notch, or the whole pill).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContentSize {
    pub width: f64,
    pub height: f64,
}

/// The popup's frames.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub anchor: Anchor,
    /// Window frame at the start of the opening animation (and the end of
    /// the closing one): the notch itself, or a slightly smaller, raised
    /// pill.
    pub collapsed: Rect,
    /// Window frame when fully open.
    pub expanded: Rect,
    /// Height at the top of the expanded frame that is hidden behind the
    /// camera housing; content starts below it. Zero for the pill.
    pub top_inset: f64,
    /// Radius of the convex corners.
    pub corner_radius: f64,
}

impl Layout {
    pub fn is_notch(&self) -> bool {
        matches!(self.anchor, Anchor::Notch { .. })
    }
}

/// Index of the screen the popup should use: the built-in display with a
/// notch if there is one, otherwise the first (main) screen. `None` when
/// there are no screens (headless).
pub fn pick_screen(screens: &[ScreenMetrics]) -> Option<usize> {
    if screens.is_empty() {
        return None;
    }
    screens
        .iter()
        .position(|s| s.built_in && s.notch().is_some())
        .or_else(|| screens.iter().position(|s| s.notch().is_some()))
        .or(Some(0))
}

/// Compute the popup frames for `content` on `screen`.
pub fn layout(screen: &ScreenMetrics, content: ContentSize) -> Layout {
    let frame = screen.frame;
    let max_width = (frame.width - 2.0 * EDGE_MARGIN).max(1.0);
    match screen.notch() {
        Some(notch) => {
            // Wider than the notch on both sides (room for the ears), at
            // least as wide as the content, centred on the notch.
            let width = content
                .width
                .max(notch.width + 2.0 * NOTCH_EAR_RADIUS)
                .min(max_width);
            let height = notch.height + content.height;
            let x = clamp_x(notch.mid_x() - width / 2.0, width, &frame);
            let expanded = Rect::new(x, frame.max_y() - height, width, height);
            // Start exactly as the notch (plus ears), so the shape appears to
            // grow out of the hardware.
            let collapsed_width = (notch.width + 2.0 * NOTCH_EAR_RADIUS).min(width);
            let collapsed = Rect::new(
                notch.mid_x() - collapsed_width / 2.0,
                notch.y,
                collapsed_width,
                notch.height,
            );
            Layout {
                anchor: Anchor::Notch { notch },
                collapsed,
                expanded,
                top_inset: notch.height,
                corner_radius: NOTCH_CORNER_RADIUS.min(content.height / 2.0),
            }
        }
        None => {
            let width = content.width.min(max_width);
            let height = content.height;
            let x = clamp_x(frame.mid_x() - width / 2.0, width, &frame);
            let top = frame.max_y() - screen.menu_bar_height() - PILL_GAP;
            let expanded = Rect::new(x, top - height, width, height);
            // Drops in from just under the menu bar, slightly smaller.
            let (cw, ch) = (width * 0.92, height * 0.92);
            let collapsed = Rect::new(frame.mid_x() - cw / 2.0, top - ch + 10.0, cw, ch);
            Layout {
                anchor: Anchor::Pill,
                collapsed,
                expanded,
                top_inset: 0.0,
                corner_radius: PILL_CORNER_RADIUS.min(height / 2.0),
            }
        }
    }
}

fn clamp_x(x: f64, width: f64, frame: &Rect) -> f64 {
    let min = frame.x + EDGE_MARGIN;
    let max = (frame.max_x() - EDGE_MARGIN - width).max(min);
    x.clamp(min, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 14" MacBook Pro at the default scaled resolution.
    fn macbook() -> ScreenMetrics {
        let frame = Rect::new(0.0, 0.0, 1512.0, 982.0);
        ScreenMetrics {
            frame,
            visible_frame: Rect::new(0.0, 70.0, 1512.0, 874.0),
            safe_area_top: 38.0,
            auxiliary_top_left: Some(Rect::new(0.0, 944.0, 663.0, 38.0)),
            auxiliary_top_right: Some(Rect::new(849.0, 944.0, 663.0, 38.0)),
            built_in: true,
        }
    }

    fn external() -> ScreenMetrics {
        ScreenMetrics::plain(Rect::new(1512.0, 0.0, 2560.0, 1440.0), 25.0)
    }

    const CONTENT: ContentSize = ContentSize {
        width: 360.0,
        height: 84.0,
    };

    #[test]
    fn notch_rect_from_auxiliary_areas() {
        let notch = macbook().notch().unwrap();
        assert_eq!(notch, Rect::new(663.0, 944.0, 186.0, 38.0));
        assert_eq!(external().notch(), None);
        assert_eq!(external().menu_bar_height(), 25.0);
    }

    #[test]
    fn notch_falls_back_when_auxiliary_areas_are_unusable() {
        let mut screen = macbook();
        screen.auxiliary_top_left = None;
        let notch = screen.notch().unwrap();
        assert_eq!(notch.width, FALLBACK_NOTCH_WIDTH);
        assert!((notch.mid_x() - screen.frame.mid_x()).abs() < 0.001);
        // Implausible areas (overlapping, or far off centre) are ignored.
        let mut screen = macbook();
        screen.auxiliary_top_right = Some(Rect::new(600.0, 944.0, 912.0, 38.0));
        assert_eq!(screen.notch().unwrap().width, FALLBACK_NOTCH_WIDTH);
        let mut screen = macbook();
        screen.auxiliary_top_left = Some(Rect::new(0.0, 944.0, 100.0, 38.0));
        screen.auxiliary_top_right = Some(Rect::new(300.0, 944.0, 1212.0, 38.0));
        assert_eq!(screen.notch().unwrap().width, FALLBACK_NOTCH_WIDTH);
    }

    #[test]
    fn notch_layout_hangs_from_the_top_edge() {
        let screen = macbook();
        let l = layout(&screen, CONTENT);
        assert!(l.is_notch());
        // Flush with the top of the screen, centred on the notch.
        assert_eq!(l.expanded.max_y(), screen.frame.max_y());
        assert!((l.expanded.mid_x() - 756.0).abs() < 0.001);
        assert_eq!(l.expanded.width, 360.0);
        assert_eq!(l.expanded.height, 38.0 + 84.0);
        assert_eq!(l.top_inset, 38.0);
        // Starts as the notch itself (plus ears).
        assert_eq!(l.collapsed.height, 38.0);
        assert_eq!(l.collapsed.width, 186.0 + 2.0 * NOTCH_EAR_RADIUS);
        assert_eq!(l.collapsed.max_y(), screen.frame.max_y());
        assert!(l.expanded.contains(&l.collapsed));
        assert!(screen.frame.contains(&l.expanded));
    }

    #[test]
    fn narrow_content_is_still_wider_than_the_notch() {
        let l = layout(
            &macbook(),
            ContentSize {
                width: 100.0,
                height: 40.0,
            },
        );
        assert_eq!(l.expanded.width, 186.0 + 2.0 * NOTCH_EAR_RADIUS);
        assert_eq!(l.corner_radius, 20.0);
    }

    #[test]
    fn pill_sits_under_the_menu_bar_at_top_centre() {
        let screen = external();
        let l = layout(&screen, CONTENT);
        assert_eq!(l.anchor, Anchor::Pill);
        assert_eq!(l.top_inset, 0.0);
        assert_eq!(l.expanded.max_y(), screen.frame.max_y() - 25.0 - PILL_GAP);
        assert!((l.expanded.mid_x() - screen.frame.mid_x()).abs() < 0.001);
        assert_eq!((l.expanded.width, l.expanded.height), (360.0, 84.0));
        assert!(screen.visible_frame.contains(&l.expanded));
        // The collapsed frame is smaller and never pokes above the menu bar
        // line by more than the drop distance.
        assert!(l.collapsed.width < l.expanded.width);
        assert!((l.collapsed.mid_x() - l.expanded.mid_x()).abs() < 0.001);
    }

    #[test]
    fn hidden_menu_bar_and_tiny_screens() {
        // Full-screen: no menu bar, the pill hugs the top edge.
        let screen = ScreenMetrics::plain(Rect::new(0.0, 0.0, 1920.0, 1080.0), 0.0);
        let l = layout(&screen, CONTENT);
        assert_eq!(l.expanded.max_y(), 1080.0 - PILL_GAP);
        // Content wider than the screen is clamped inside it.
        let small = ScreenMetrics::plain(Rect::new(0.0, 0.0, 300.0, 200.0), 24.0);
        let l = layout(&small, CONTENT);
        assert_eq!(l.expanded.width, 300.0 - 2.0 * EDGE_MARGIN);
        assert!(small.frame.contains(&l.expanded));
    }

    #[test]
    fn screen_choice_prefers_the_built_in_notch() {
        assert_eq!(pick_screen(&[]), None);
        assert_eq!(pick_screen(&[external()]), Some(0));
        assert_eq!(pick_screen(&[external(), macbook()]), Some(1));
        assert_eq!(pick_screen(&[macbook(), external()]), Some(0));
        // Lid closed: only the external display.
        assert_eq!(pick_screen(&[external(), external()]), Some(0));
    }

    #[test]
    fn works_on_a_screen_with_a_negative_origin() {
        // An external display arranged to the left of the built-in one.
        let mut screen = macbook();
        screen.frame.x = -1512.0;
        screen.visible_frame.x = -1512.0;
        screen.auxiliary_top_left = Some(Rect::new(-1512.0, 944.0, 663.0, 38.0));
        screen.auxiliary_top_right = Some(Rect::new(-663.0, 944.0, 663.0, 38.0));
        let l = layout(&screen, CONTENT);
        assert!((l.expanded.mid_x() - (-756.0)).abs() < 0.001);
        assert!(screen.frame.contains(&l.expanded));
    }

    #[test]
    fn durations_are_clamped() {
        assert_eq!(clamp_duration_ms(0), MIN_DURATION_MS);
        assert_eq!(clamp_duration_ms(6000), 6000);
        assert_eq!(clamp_duration_ms(u64::MAX), MAX_DURATION_MS);
    }
}
