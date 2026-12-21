//! Small charts painted with GPUI paths: sparklines for stat tiles, bar and
//! line charts. Geometry is pure ([`scale`], [`bar_layout`], [`line_points`])
//! and tested; painting is a `canvas` element (no layout of its own beyond
//! the size it is given, nothing animated, nothing cached across frames).

use gpui::{
    AnyElement, Bounds, Hsla, PathBuilder, Pixels, Point, Window, canvas, fill, point, prelude::*,
    px, size,
};

/// Map `values` into `0.0..=1.0` (all equal → the middle; empty → empty).
/// Non-finite values count as zero (validation already refuses them).
pub fn scale(values: &[f32]) -> Vec<f32> {
    let clean: Vec<f32> = values
        .iter()
        .map(|v| if v.is_finite() { *v } else { 0. })
        .collect();
    let (min, max) = clean
        .iter()
        .fold((f32::INFINITY, f32::NEG_INFINITY), |(lo, hi), v| {
            (lo.min(*v), hi.max(*v))
        });
    if clean.is_empty() {
        return Vec::new();
    }
    if (max - min).abs() < f32::EPSILON {
        return vec![0.5; clean.len()];
    }
    clean.iter().map(|v| (v - min) / (max - min)).collect()
}

/// Points of a line through `values` inside `bounds` (top = largest).
pub fn line_points(values: &[f32], bounds: Bounds<Pixels>) -> Vec<Point<Pixels>> {
    let scaled = scale(values);
    let n = scaled.len();
    if n == 0 {
        return Vec::new();
    }
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    scaled
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let x = if n == 1 {
                w / 2.
            } else {
                w * i as f32 / (n - 1) as f32
            };
            point(bounds.left() + px(x), bounds.top() + px(h - v * h))
        })
        .collect()
}

/// `(x, width)` of each bar in a group of `series` bars per slot, `gap`
/// between groups, bars no wider than `max_bar`; a narrower group is
/// centred in its slot (so wide charts keep slim, evenly spaced bars).
pub fn bar_layout(
    slots: usize,
    series: usize,
    width: f32,
    gap: f32,
    max_bar: f32,
) -> Vec<Vec<(f32, f32)>> {
    if slots == 0 || series == 0 {
        return Vec::new();
    }
    let slot = width / slots as f32;
    let inner = (slot - gap).max(1.);
    let bar = (inner / series as f32).clamp(1., max_bar.max(1.));
    let lead = (slot - bar * series as f32) / 2.;
    (0..slots)
        .map(|s| {
            (0..series)
                .map(|k| (s as f32 * slot + lead + k as f32 * bar, bar))
                .collect()
        })
        .collect()
}

/// Corner radius of a bar's top: round, but never more than half its width.
fn bar_radius(width: f32) -> f32 {
    (width / 2.).clamp(1., 5.)
}

fn paint_line(window: &mut Window, points: &[Point<Pixels>], color: Hsla, width: f32) {
    if points.len() < 2 {
        return;
    }
    let mut builder = PathBuilder::stroke(px(width));
    builder.move_to(points[0]);
    for p in &points[1..] {
        builder.line_to(*p);
    }
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn paint_area(window: &mut Window, points: &[Point<Pixels>], bottom: Pixels, color: Hsla) {
    if points.len() < 2 {
        return;
    }
    let mut builder = PathBuilder::fill();
    builder.move_to(point(points[0].x, bottom));
    for p in points {
        builder.line_to(*p);
    }
    builder.line_to(point(points[points.len() - 1].x, bottom));
    builder.close();
    if let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

/// A sparkline: a soft area under a 1.5 px line, a dot on the last point.
pub fn sparkline(values: Vec<f32>, color: Hsla, width: Pixels, height: Pixels) -> AnyElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let inner = Bounds::new(
                point(bounds.left(), bounds.top() + px(2.)),
                size(bounds.size.width - px(3.), bounds.size.height - px(4.)),
            );
            let points = line_points(&values, inner);
            paint_area(window, &points, bounds.bottom(), color.opacity(0.14));
            paint_line(window, &points, color, 1.5);
            if let Some(last) = points.last() {
                let dot = Bounds::new(
                    point(last.x - px(2.5), last.y - px(2.5)),
                    size(px(5.), px(5.)),
                );
                window.paint_quad(fill(dot, color).corner_radii(px(2.5)));
            }
        },
    )
    .w(width)
    .h(height)
    .into_any_element()
}

/// A bar or line chart of up to four series. `grid` is the colour of the
/// baseline and guides.
pub fn chart(line: bool, series: Vec<(Vec<f32>, Hsla)>, grid: Hsla, height: Pixels) -> AnyElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let h = f32::from(bounds.size.height);
            let w = f32::from(bounds.size.width);
            // Guides at a third and two thirds, the baseline at the bottom.
            for frac in [0.0f32, 1. / 3., 2. / 3.] {
                let y = bounds.top() + px(h * frac);
                window.paint_quad(fill(
                    Bounds::new(point(bounds.left(), y), size(bounds.size.width, px(1.))),
                    grid.opacity(0.5),
                ));
            }
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.left(), bounds.bottom() - px(1.)),
                    size(bounds.size.width, px(1.)),
                ),
                grid,
            ));
            if line {
                // One shared scale across series so they compare.
                let all: Vec<f32> = series.iter().flat_map(|(v, _)| v.iter().copied()).collect();
                let (lo, hi) = all
                    .iter()
                    .fold((f32::INFINITY, f32::NEG_INFINITY), |(a, b), v| {
                        (a.min(*v), b.max(*v))
                    });
                for (values, color) in &series {
                    let n = values.len();
                    if n < 2 {
                        continue;
                    }
                    let points: Vec<Point<Pixels>> = values
                        .iter()
                        .enumerate()
                        .map(|(i, v)| {
                            let t = if (hi - lo).abs() < f32::EPSILON {
                                0.5
                            } else {
                                (v - lo) / (hi - lo)
                            };
                            point(
                                bounds.left() + px(w * i as f32 / (n - 1) as f32),
                                bounds.top() + px(4. + (h - 8.) * (1. - t)),
                            )
                        })
                        .collect();
                    paint_area(window, &points, bounds.bottom(), color.opacity(0.10));
                    paint_line(window, &points, *color, 2.);
                }
            } else {
                let slots = series.iter().map(|(v, _)| v.len()).max().unwrap_or(0);
                let max = series
                    .iter()
                    .flat_map(|(v, _)| v.iter().copied())
                    .fold(0f32, f32::max);
                let rects = bar_layout(
                    slots,
                    series.len(),
                    w,
                    (w / slots.max(1) as f32) * 0.36,
                    26.,
                );
                for (s, (values, color)) in series.iter().enumerate() {
                    for (i, v) in values.iter().enumerate() {
                        let frac = if max > 0. {
                            (v / max).clamp(0., 1.)
                        } else {
                            0.
                        };
                        let (x, bw) = rects[i][s];
                        let bh = (h - 2.) * frac;
                        if bh <= 0. {
                            continue;
                        }
                        // A 2 px gutter between the bars of a group.
                        let bw = (bw - 2.).max(1.);
                        let r = px(bar_radius(bw).min(bh));
                        let rect = Bounds::new(
                            point(
                                bounds.left() + px(x + 1.),
                                bounds.bottom() - px(bh) - px(1.),
                            ),
                            size(px(bw), px(bh)),
                        );
                        // Lit from above: full colour at the top, a little
                        // lighter towards the baseline (the glass look).
                        let fill_color = gpui::linear_gradient(
                            180.,
                            gpui::linear_color_stop(*color, 0.),
                            gpui::linear_color_stop(color.opacity(color.a * 0.72), 1.),
                        );
                        window.paint_quad(fill(rect, fill_color).corner_radii(gpui::Corners {
                            top_left: r,
                            top_right: r,
                            bottom_left: px(0.),
                            bottom_right: px(0.),
                        }));
                    }
                }
            }
        },
    )
    .w_full()
    .h(height)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling_handles_flat_empty_and_odd_input() {
        assert_eq!(scale(&[]), Vec::<f32>::new());
        assert_eq!(scale(&[3., 3.]), vec![0.5, 0.5]);
        assert_eq!(scale(&[0., 5., 10.]), vec![0., 0.5, 1.]);
        assert_eq!(scale(&[f32::NAN, 2.]), vec![0., 1.]);
    }

    #[test]
    fn line_points_span_the_bounds() {
        let bounds = Bounds::new(point(px(10.), px(20.)), size(px(100.), px(50.)));
        let points = line_points(&[0., 10.], bounds);
        assert_eq!(points[0], point(px(10.), px(70.)), "smallest at the bottom");
        assert_eq!(points[1], point(px(110.), px(20.)), "largest at the top");
        assert_eq!(line_points(&[4.], bounds)[0].x, px(60.));
    }

    #[test]
    fn bars_fill_their_slots_without_overlap() {
        let rects = bar_layout(4, 2, 200., 10., f32::INFINITY);
        assert_eq!(rects.len(), 4);
        for slot in &rects {
            assert_eq!(slot.len(), 2);
            assert!(slot[0].0 + slot[0].1 <= slot[1].0 + 0.001);
        }
        let last = rects[3][1];
        assert!(last.0 + last.1 <= 200.);
        assert!(bar_layout(0, 2, 100., 4., 20.).is_empty());
    }

    #[test]
    fn capped_bars_stay_slim_and_centred_in_their_slot() {
        let rects = bar_layout(2, 2, 400., 20., 24.);
        for (s, slot) in rects.iter().enumerate() {
            assert!(slot.iter().all(|(_, w)| *w <= 24.), "capped width");
            let left = slot[0].0;
            let right = slot[1].0 + slot[1].1;
            let mid = (left + right) / 2.;
            assert!((mid - (s as f32 * 200. + 100.)).abs() < 0.01, "centred");
        }
        assert_eq!(bar_radius(4.), 2.);
        assert_eq!(bar_radius(30.), 5.);
    }
}
