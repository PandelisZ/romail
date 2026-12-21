//! Reader-audit harness: parse each .eml with the production parser, convert
//! it with the production renderer, draw it with the production reader body
//! code (headless Metal, real CoreText shaping) and write PNGs plus a text
//! dump of the block model. Scratch tool; not part of the product.

use gpui::{
    AnyWindowHandle, AppContext as _, Context, HeadlessAppContext, IntoElement, ParentElement,
    Render, SharedString, Styled, Window, canvas, div, prelude::FluentBuilder as _, px, size,
};
use rumomail_app::theme::{Theme, radius, space, text};
use rumomail_app::ui::reader::body::{PreparedBody, ToggleQuotes, body_text_style, render_body_row};
use rumomail_core::{BodyBlock, RenderedBody, TextSpan};
use rumomail_gmail::mime::{html_to_blocks, parse_rfc822, render_body};
use std::cell::Cell;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

struct Shot {
    prepared: PreparedBody,
    show_quotes: bool,
    caption: SharedString,
    from: SharedString,
    subject: SharedString,
    end: Rc<Cell<f32>>,
}

impl Render for Shot {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::get(cx).clone();
        let on_toggle: Rc<ToggleQuotes> = Rc::new(|_, _, _| {});
        let blocked = self.prepared.blocked_remote_images;
        let top = div()
            .mx(space::S4)
            .px(space::S4)
            .pt(space::S4)
            .pb(space::S3)
            .rounded_t(radius::LG)
            .border_t_1()
            .border_l_1()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.surface)
            .flex()
            .flex_col()
            .gap(space::S3)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .text_size(text::BASE)
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(self.from.clone()),
                    )
                    .child(
                        div()
                            .text_size(text::SM)
                            .text_color(theme.text_muted)
                            .child(self.subject.clone()),
                    ),
            )
            .when(blocked > 0, |el| {
                el.child(
                    div()
                        .text_size(text::XS)
                        .text_color(theme.text_faint)
                        .child(format!(
                            "{blocked} remote image{} not loaded. RumoMail never loads remote content.",
                            if blocked == 1 { "" } else { "s" }
                        )),
                )
            });
        let rows = self.prepared.rows(self.show_quotes);
        let end = self.end.clone();
        let mut column = div()
            .flex()
            .flex_col()
            .w_full()
            .bg(theme.background)
            .font_family(theme.font_ui.clone())
            .text_color(theme.text)
            .pt(space::S3)
            .child(
                div()
                    .mx(space::S4)
                    .mb(space::S2)
                    .text_size(text::XS)
                    .text_color(theme.text_faint)
                    .child(self.caption.clone()),
            )
            .child(top);
        for row in rows {
            column = column.child(
                body_text_style(div(), &theme)
                    .mx(space::S4)
                    .px(space::S4)
                    .pb(space::S2)
                    .border_l_1()
                    .border_r_1()
                    .border_color(theme.border)
                    .bg(theme.surface)
                    .child(render_body_row(
                        &self.prepared,
                        row,
                        0,
                        self.show_quotes,
                        &on_toggle,
                        None,
                        cx,
                    )),
            );
        }
        column
            .child(
                div()
                    .mx(space::S4)
                    .mb(space::S2)
                    .px(space::S4)
                    .pb(space::S2)
                    .rounded_b(radius::LG)
                    .border_l_1()
                    .border_r_1()
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.surface),
            )
            .child(
                canvas(
                    move |bounds, _, _| end.set(f32::from(bounds.origin.y)),
                    |_, _, _, _| {},
                )
                .w_full()
                .h(px(1.)),
            )
    }
}

const SCALE: f32 = 2.0;
const MAX_HEIGHT: f32 = 7900.0;

#[allow(clippy::too_many_arguments)]
fn shot(
    cx: &mut HeadlessAppContext,
    theme: Theme,
    width: f32,
    rendered: &RenderedBody,
    show_quotes: bool,
    caption: String,
    from: String,
    subject: String,
    out: &Path,
) -> Result<f32, String> {
    cx.update(|cx| Theme::install(theme, cx));
    let end = Rc::new(Cell::new(0.0f32));
    let prepared = PreparedBody::new(rendered);
    let end2 = end.clone();
    let window = cx
        .open_window(size(px(width), px(MAX_HEIGHT)), move |_, cx| {
            cx.new(|_| Shot {
                prepared,
                show_quotes,
                caption: caption.into(),
                from: from.into(),
                subject: subject.into(),
                end: end2,
            })
        })
        .map_err(|e| e.to_string())?;
    let any: AnyWindowHandle = window.into();
    cx.simulate_window_scale_factor_change(any, SCALE);
    for _ in 0..2 {
        cx.update_window(any, |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
        .map_err(|e| e.to_string())?;
        cx.run_until_parked();
    }
    let image = cx.capture_screenshot(any).map_err(|e| e.to_string())?;
    let w = image.size().width.0 as u32;
    let h = image.size().height.0 as u32;
    let rgba = rumomail_app::app::bgra_to_rgba(&image.into_bytes());
    let full = image::RgbaImage::from_raw(w, h, rgba).ok_or("bad image")?;
    let content = end.get();
    let crop_h = (((content + 12.0) * SCALE) as u32).clamp(1, h);
    let cropped = image::imageops::crop_imm(&full, 0, 0, w, crop_h).to_image();
    cropped.save(out).map_err(|e| e.to_string())?;
    cx.update_window(any, |_, window, _| window.remove_window())
        .map_err(|e| e.to_string())?;
    cx.run_until_parked();
    Ok(content)
}

fn spans_to_string(spans: &[TextSpan]) -> String {
    let mut s = String::new();
    for span in spans {
        let mut t = span.text.replace('\n', "⏎\n      ");
        if span.code {
            t = format!("`{t}`");
        }
        if span.bold {
            t = format!("**{t}**");
        }
        if span.italic {
            t = format!("_{t}_");
        }
        if span.strikethrough {
            t = format!("~~{t}~~");
        }
        if span.underline {
            t = format!("<u>{t}</u>");
        }
        if let Some(link) = &span.link {
            t = format!("‹{t}›({link})");
        }
        s.push_str(&t);
    }
    s
}

fn dump_blocks(rendered: &RenderedBody, out: &mut String) {
    let _ = writeln!(
        out,
        "  blocks: {}  blocked_remote_images: {}",
        rendered.blocks.len(),
        rendered.blocked_remote_images
    );
    for (i, block) in rendered.blocks.iter().enumerate() {
        let line = match block {
            BodyBlock::Paragraph { spans } => format!("P   {}", spans_to_string(spans)),
            BodyBlock::Heading { level, spans } => format!("H{level}  {}", spans_to_string(spans)),
            BodyBlock::Quote { depth, spans } => format!("Q{depth}  {}", spans_to_string(spans)),
            BodyBlock::ListItem {
                depth,
                ordinal,
                spans,
            } => format!(
                "L{depth}{} {}",
                ordinal.map(|n| format!("#{n}")).unwrap_or_else(|| "•".into()),
                spans_to_string(spans)
            ),
            BodyBlock::Preformatted { text } => {
                format!("PRE {}", text.replace('\n', "⏎\n      "))
            }
            BodyBlock::Rule => "HR".into(),
            BodyBlock::ImagePlaceholder { alt } => format!("IMG alt={alt:?}"),
        };
        let _ = writeln!(out, "  {i:3} {line}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let corpus = PathBuf::from(&args[1]);
    let out_dir = PathBuf::from(&args[2]);
    let only: Option<String> = args.get(3).cloned();
    std::fs::create_dir_all(&out_dir).unwrap();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&corpus)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|e| e == "eml"))
        .collect();
    files.sort();
    let mut cx = HeadlessAppContext::with_platform(
        gpui_platform::current_text_system(),
        Arc::new(rumomail_app::ui::components::icon::Assets),
        gpui_platform::current_headless_renderer,
    );
    let mut summary = String::new();
    for path in files {
        let stem = path.file_stem().unwrap().to_string_lossy().to_string();
        if let Some(only) = &only
            && !stem.starts_with(only.as_str())
        {
            continue;
        }
        let raw = std::fs::read(&path).unwrap();
        let parsed = match parse_rfc822(&raw) {
            Ok(p) => p,
            Err(e) => {
                let _ = writeln!(summary, "{stem}: PARSE ERROR {e}");
                continue;
            }
        };
        let from = format!("{} <{}>", parsed.fields.from.name.clone().unwrap_or_default(), parsed.fields.from.email);
        let subject = parsed.fields.subject.clone();
        let body = parsed.body.clone();
        let production = render_body(&body);
        let html = body.html.as_deref().map(html_to_blocks);
        let mut dump = String::new();
        let _ = writeln!(dump, "file: {stem}\nfrom: {from}\nsubject: {subject}");
        let _ = writeln!(
            dump,
            "parts: plain={} ({} bytes) html={} ({} bytes)",
            body.plain.is_some(),
            body.plain.as_ref().map_or(0, |p| p.len()),
            body.html.is_some(),
            body.html.as_ref().map_or(0, |p| p.len())
        );
        for a in &parsed.attachments {
            let _ = writeln!(
                dump,
                "attachment: {:?} {} {} bytes inline={} cid={:?}",
                a.meta.filename, a.meta.mime_type, a.meta.size, a.meta.inline, a.meta.content_id
            );
        }
        let _ = writeln!(dump, "\n== PRODUCTION render_body (what the reader shows) ==");
        dump_blocks(&production, &mut dump);
        let prepared = PreparedBody::new(&production);
        let _ = writeln!(
            dump,
            "  prepared: {} blocks, {} folds {:?}, {} links",
            prepared.blocks.len(),
            prepared.folds.len(),
            prepared.folds,
            prepared.links.len()
        );
        let both = body.plain.as_ref().is_some_and(|p| !p.trim().is_empty()) && html.is_some();
        if both {
            let _ = writeln!(dump, "\n== HTML part through html_to_blocks (not shown today: plain wins) ==");
            dump_blocks(html.as_ref().unwrap(), &mut dump);
        }
        if let Some(plain) = &body.plain {
            let _ = writeln!(dump, "\n== raw text/plain as decoded ==\n{plain}");
        }
        std::fs::write(out_dir.join(format!("{stem}.txt")), &dump).unwrap();

        let mut variants: Vec<(&str, &RenderedBody)> = vec![("today", &production)];
        if both {
            variants.push(("html-part", html.as_ref().unwrap()));
        }
        for (variant, rendered) in variants {
            let extra = std::env::var("EXTRA").is_ok();
            let jobs: Vec<(&str, Theme, f32)> = if extra {
                if variant != "today" { continue; }
                vec![("light-440-quotes-open", Theme::light(), 440.0), ("dark-654-quotes-open", Theme::dark(), 654.0)]
            } else if variant == "today" {
                vec![
                    ("light-654", Theme::light(), 654.0),
                    ("dark-654", Theme::dark(), 654.0),
                    ("light-1100", Theme::light(), 1100.0),
                ]
            } else {
                vec![("light-654", Theme::light(), 654.0)]
            };
            for (tag, theme, width) in jobs {
                let name = format!("{stem}__{variant}__{tag}.png");
                let caption = format!("{stem} · {variant} · {tag} · quotes folded");
                match shot(
                    &mut cx,
                    theme,
                    width,
                    rendered,
                    extra,
                    caption,
                    from.clone(),
                    subject.clone(),
                    &out_dir.join(&name),
                ) {
                    Ok(h) => {
                        let _ = writeln!(summary, "{name}: content height {h:.0}{}", if h > MAX_HEIGHT - 20.0 { " (TRUNCATED)" } else { "" });
                    }
                    Err(e) => {
                        let _ = writeln!(summary, "{name}: ERROR {e}");
                    }
                }
            }
        }
    }
    std::fs::write(out_dir.join("SUMMARY.txt"), &summary).unwrap();
    print!("{summary}");
}
