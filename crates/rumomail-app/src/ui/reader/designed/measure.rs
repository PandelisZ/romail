//! Text measurement for litehtml through GPUI's text system, so the widths
//! litehtml lays out with are the widths the reader draws.
//!
//! [`FontRegistry`] turns litehtml's font descriptions into GPUI fonts
//! (first family of the CSS list this Mac has, generic names mapped to
//! system fonts) and remembers each under a [`FontKey`], which the painter
//! uses to find the font again. [`GpuiMeasure`] is `Send`: layout runs on
//! the background executor.

use gpui::{App, Font, FontFeatures, FontId, FontStyle, FontWeight, Global, TextSystem, px};
use rumomail_html::{FontKey, FontSpec, Measure, Metrics, Rgba};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A font made for litehtml, as the painter needs it.
#[derive(Clone, Debug, PartialEq)]
pub struct HtmlFont {
    pub font: Font,
    pub id: FontId,
    /// CSS pixels.
    pub size: f32,
    pub underline: bool,
    pub overline: bool,
    pub line_through: bool,
    pub decoration_color: Option<Rgba>,
}

/// Every font litehtml asked for, shared by all mail (app-wide).
#[derive(Default)]
pub struct FontRegistry {
    inner: Mutex<Registry>,
}

#[derive(Default)]
struct Registry {
    by_spec: HashMap<SpecKey, (FontKey, Metrics)>,
    fonts: Vec<HtmlFont>,
    /// Advance widths by font and character.
    widths: HashMap<(u32, char), f32>,
    /// Installed families by lower-case name (filled on first use).
    families: Option<HashMap<String, String>>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct SpecKey {
    family: String,
    size: u32,
    weight: u16,
    italic: bool,
    underline: bool,
    overline: bool,
    line_through: bool,
    decoration_color: Option<Rgba>,
}

struct Fonts(Arc<FontRegistry>);

impl Global for Fonts {}

impl FontRegistry {
    /// The app's registry.
    pub fn global(cx: &mut App) -> Arc<FontRegistry> {
        if !cx.has_global::<Fonts>() {
            cx.set_global(Fonts(Arc::default()));
        }
        cx.global::<Fonts>().0.clone()
    }

    pub fn get(&self, key: FontKey) -> Option<HtmlFont> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.fonts.get(key.0 as usize).cloned()
    }

    /// The fonts made so far (tests).
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fonts
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// System families for CSS generic names (and common aliases).
fn generic_family(name: &str) -> Option<&'static str> {
    let mac = cfg!(target_os = "macos");
    Some(match name {
        "sans-serif" | "ui-sans-serif" | "arial" if !mac => "Arial",
        "sans-serif" | "ui-sans-serif" => "Helvetica",
        "system-ui" | "-apple-system" | "blinkmacsystemfont" | "ui-rounded" => ".SystemUIFont",
        "serif" | "ui-serif" => "Times New Roman",
        "monospace" | "ui-monospace" => {
            if mac {
                "Menlo"
            } else {
                "Consolas"
            }
        }
        "cursive" => {
            if mac {
                "Apple Chancery"
            } else {
                "Comic Sans MS"
            }
        }
        "fantasy" => {
            if mac {
                "Papyrus"
            } else {
                "Impact"
            }
        }
        _ => return None,
    })
}

/// [`Measure`] over GPUI's text system.
#[derive(Clone)]
pub struct GpuiMeasure {
    text_system: Arc<TextSystem>,
    registry: Arc<FontRegistry>,
}

impl GpuiMeasure {
    pub fn new(cx: &mut App) -> Self {
        Self {
            text_system: cx.text_system().clone(),
            registry: FontRegistry::global(cx),
        }
    }

    /// The family to use for a CSS `font-family` list.
    fn family(&self, inner: &mut Registry, families: &[String]) -> String {
        let installed = inner.families.get_or_insert_with(|| {
            self.text_system
                .all_font_names()
                .into_iter()
                .map(|name| (name.to_lowercase(), name))
                .collect()
        });
        for name in families {
            let lower = name.to_lowercase();
            if let Some(found) = installed.get(&lower) {
                return found.clone();
            }
            if let Some(generic) = generic_family(&lower) {
                return generic.to_owned();
            }
        }
        generic_family("sans-serif")
            .unwrap_or("Helvetica")
            .to_owned()
    }

    /// The width of `ch` as the platform shapes it (with the font's
    /// size-dependent tracking, which bare glyph advances leave out: San
    /// Francisco's would make shaped words overrun the spaces litehtml put
    /// after them), falling back to other fonts for missing glyphs.
    fn char_width(&self, id: FontId, size: f32, ch: char) -> f32 {
        self.text_system.layout_width(id, px(size), ch).into()
    }
}

impl Measure for GpuiMeasure {
    fn font(&self, spec: &FontSpec) -> (FontKey, Metrics) {
        let mut inner = self
            .registry
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let family = self.family(&mut inner, &spec.families);
        let key = SpecKey {
            family: family.clone(),
            size: (spec.size * 64.).round() as u32,
            weight: spec.weight,
            italic: spec.italic,
            underline: spec.underline,
            overline: spec.overline,
            line_through: spec.line_through,
            decoration_color: spec.decoration_color,
        };
        if let Some(found) = inner.by_spec.get(&key) {
            return *found;
        }
        let font = Font {
            family: family.into(),
            features: FontFeatures::default(),
            fallbacks: None,
            weight: FontWeight(f32::from(spec.weight)),
            style: if spec.italic {
                FontStyle::Italic
            } else {
                FontStyle::Normal
            },
        };
        let id = self.text_system.resolve_font(&font);
        let size = px(spec.size);
        let ascent: f32 = self.text_system.ascent(id, size).into();
        let descent: f32 = self.text_system.descent(id, size).into();
        let metrics = Metrics {
            ascent: ascent.abs(),
            // GPUI's descent is below the baseline as a negative number.
            descent: descent.abs(),
            x_height: f32::from(self.text_system.x_height(id, size)).abs(),
            ch_width: self.char_width(id, spec.size, '0'),
        };
        let font_key = FontKey(inner.fonts.len() as u32);
        inner.fonts.push(HtmlFont {
            font,
            id,
            size: spec.size,
            underline: spec.underline,
            overline: spec.overline,
            line_through: spec.line_through,
            decoration_color: spec.decoration_color,
        });
        inner.by_spec.insert(key, (font_key, metrics));
        (font_key, metrics)
    }

    fn text_width(&self, text: &str, font: FontKey) -> f32 {
        let mut inner = self
            .registry
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some((id, size)) = inner
            .fonts
            .get(font.0 as usize)
            .map(|font| (font.id, font.size))
        else {
            return 0.;
        };
        let mut width = 0.;
        for ch in text.chars() {
            width += match inner.widths.get(&(font.0, ch)) {
                Some(known) => *known,
                None => {
                    let measured = self.char_width(id, size, ch);
                    inner.widths.insert((font.0, ch), measured);
                    measured
                }
            };
        }
        width
    }
}
