//! Brand imagery: the app icon, the logo mark and wordmark, and the
//! illustration set (`assets/BRAND.md`, `assets/README.md`).
//!
//! ```text
//! // an illustration at its designed size, right variant for the theme and display
//! Illustration::EmptyInboxZero.element(theme.dark, window)
//!
//! // or style it yourself
//! img(Illustration::CalloutAi.image(theme.dark, window.scale_factor())).size(px(64.))
//!
//! img(brand::mark(theme.dark)).size(px(20.))             // colour mark, vector
//! img(brand::mark_mono(theme.dark)).size(px(16.))        // one-colour mark, vector
//! img(brand::app_icon(theme.dark, 64., window.scale_factor())).size(px(64.))
//! brand::wordmark_element(theme.dark, window)            // mark + "RumoMail"
//! ```
//!
//! How it works, and why views may call this from `render`:
//!
//! * Every file is **embedded** in the binary (`include_bytes!` from the
//!   repository's `assets/` directory, about 0.7 MB in all). Nothing is read
//!   from disk and nothing is ever fetched: an asset cannot be missing at
//!   run time.
//! * An accessor returns an `Arc<gpui::Image>` holding the *encoded* bytes.
//!   It is built once per asset and cached for the life of the process, so a
//!   call is a map lookup. No decoding happens here.
//! * Decoding is GPUI's: `img(Arc<Image>)` goes through its asset cache,
//!   which decodes **on the background executor**, once per image, and
//!   repaints the view when the pixels are ready. Until then the element
//!   paints nothing (it keeps its size), which is the right placeholder for
//!   decorative art.
//! * Raster art is lossy WebP with a full-quality alpha plane, exported at
//!   1x and 2x; the accessor picks by the window's scale factor. The marks
//!   are SVG and are rasterised by GPUI at the size they are painted.
//!
//! Rules for views (see `assets/BRAND.md`): pick the variant with
//! `theme.dark`; never tint or recolour an illustration; the amber in the
//! artwork is not a UI colour (use `theme.accent` for anything interactive).
//! Illustrations are decorative: give the surrounding text the meaning and
//! leave the picture out of the accessibility tree.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use gpui::{Image, ImageFormat, Img, ObjectFit, Pixels, Size, Window, img, prelude::*, px, size};
use parking_lot::Mutex;

/// Embeds `assets/<path>` (relative to the repository root).
macro_rules! asset {
    ($($part:expr),+) => {
        include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/", $($part),+)).as_slice()
    };
}

/// One picture in its four exports.
struct Art {
    light: &'static [u8],
    light_2x: &'static [u8],
    dark: &'static [u8],
    dark_2x: &'static [u8],
}

impl Art {
    fn pick(&self, dark: bool, scale_factor: f32) -> &'static [u8] {
        // Anything above 1x gets the 2x file: downscaling is crisper than
        // upscaling, and fractional scale factors exist on external displays.
        match (dark, scale_factor > 1.0) {
            (false, false) => self.light,
            (false, true) => self.light_2x,
            (true, false) => self.dark,
            (true, true) => self.dark_2x,
        }
    }
}

macro_rules! art {
    ($dir:literal, $stem:literal) => {
        Art {
            light: asset!($dir, "/", $stem, ".webp"),
            light_2x: asset!($dir, "/", $stem, "@2x.webp"),
            dark: asset!($dir, "/", $stem, "-dark.webp"),
            dark_2x: asset!($dir, "/", $stem, "-dark@2x.webp"),
        }
    };
}

/// Where an illustration is meant to sit, which fixes its designed size.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Slot {
    /// Onboarding steps and the add-account sheet: 320 x 240 pt.
    Hero,
    /// Empty states in the list, reader and search: 200 x 160 pt.
    EmptyState,
    /// Feature callouts, settings headers, the widget: 96 x 96 pt.
    Callout,
}

impl Slot {
    /// The designed display size in points.
    pub fn size(self) -> Size<Pixels> {
        match self {
            Slot::Hero => size(px(320.), px(240.)),
            Slot::EmptyState => size(px(200.), px(160.)),
            Slot::Callout => size(px(96.), px(96.)),
        }
    }
}

/// The illustration set. Stems match the file names in `assets/illustrations`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Illustration {
    /// First-run step 1: the letter with its seal.
    OnboardingWelcome,
    /// First-run step 2: connect with an email address and an app password.
    OnboardingConnect,
    /// First-run step 3: the app is keyboard-first.
    OnboardingKeyboard,
    /// The add-account sheet.
    AddAccount,
    /// Nothing left in the inbox.
    EmptyInboxZero,
    /// A search that matched nothing.
    EmptyNoResults,
    /// No account connected yet.
    EmptyNoAccount,
    /// No network.
    EmptyOffline,
    /// Feature callout: AI.
    CalloutAi,
    /// Feature callout: the MCP server for agents.
    CalloutMcp,
    /// Feature callout: 2FA codes.
    CalloutCodes,
    /// Feature callout: shared labels.
    CalloutSharedLabels,
    /// The widget before it has data (also exported as PNG in `assets/widget`).
    WidgetPlaceholder,
}

impl Illustration {
    pub const ALL: [Illustration; 13] = [
        Illustration::OnboardingWelcome,
        Illustration::OnboardingConnect,
        Illustration::OnboardingKeyboard,
        Illustration::AddAccount,
        Illustration::EmptyInboxZero,
        Illustration::EmptyNoResults,
        Illustration::EmptyNoAccount,
        Illustration::EmptyOffline,
        Illustration::CalloutAi,
        Illustration::CalloutMcp,
        Illustration::CalloutCodes,
        Illustration::CalloutSharedLabels,
        Illustration::WidgetPlaceholder,
    ];

    /// The file stem, as listed in `assets/README.md`.
    pub const fn stem(self) -> &'static str {
        match self {
            Illustration::OnboardingWelcome => "onboarding-welcome",
            Illustration::OnboardingConnect => "onboarding-connect",
            Illustration::OnboardingKeyboard => "onboarding-keyboard",
            Illustration::AddAccount => "add-account",
            Illustration::EmptyInboxZero => "empty-inbox-zero",
            Illustration::EmptyNoResults => "empty-no-results",
            Illustration::EmptyNoAccount => "empty-no-account",
            Illustration::EmptyOffline => "empty-offline",
            Illustration::CalloutAi => "callout-ai",
            Illustration::CalloutMcp => "callout-mcp",
            Illustration::CalloutCodes => "callout-codes",
            Illustration::CalloutSharedLabels => "callout-shared-labels",
            Illustration::WidgetPlaceholder => "widget-placeholder",
        }
    }

    /// Looks an illustration up by file stem. Unknown names are `None`, which
    /// callers treat as "no image", never as an error.
    pub fn from_stem(stem: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|it| it.stem() == stem)
    }

    pub const fn slot(self) -> Slot {
        match self {
            Illustration::OnboardingWelcome
            | Illustration::OnboardingConnect
            | Illustration::OnboardingKeyboard
            | Illustration::AddAccount => Slot::Hero,
            Illustration::EmptyInboxZero
            | Illustration::EmptyNoResults
            | Illustration::EmptyNoAccount
            | Illustration::EmptyOffline => Slot::EmptyState,
            Illustration::CalloutAi
            | Illustration::CalloutMcp
            | Illustration::CalloutCodes
            | Illustration::CalloutSharedLabels
            | Illustration::WidgetPlaceholder => Slot::Callout,
        }
    }

    /// The designed display size in points (the 1x export's pixel size).
    pub fn size(self) -> Size<Pixels> {
        self.slot().size()
    }

    fn art(self) -> &'static Art {
        static ART: [Art; 13] = [
            art!("illustrations", "onboarding-welcome"),
            art!("illustrations", "onboarding-connect"),
            art!("illustrations", "onboarding-keyboard"),
            art!("illustrations", "add-account"),
            art!("illustrations", "empty-inbox-zero"),
            art!("illustrations", "empty-no-results"),
            art!("illustrations", "empty-no-account"),
            art!("illustrations", "empty-offline"),
            art!("illustrations", "callout-ai"),
            art!("illustrations", "callout-mcp"),
            art!("illustrations", "callout-codes"),
            art!("illustrations", "callout-shared-labels"),
            art!("illustrations", "widget-placeholder"),
        ];
        // `ALL` and `ART` are in the same order (checked by a test).
        &ART[self as usize]
    }

    /// The encoded image for this appearance and display scale. Cheap: the
    /// `Arc` is cached, and GPUI decodes it in the background on first paint.
    pub fn image(self, dark: bool, scale_factor: f32) -> Arc<Image> {
        shared(self.art().pick(dark, scale_factor), ImageFormat::WEBP)
    }

    /// The illustration at its designed size.
    pub fn element(self, dark: bool, window: &Window) -> Img {
        let size = self.size();
        img(self.image(dark, window.scale_factor()))
            .w(size.width)
            .h(size.height)
            .flex_none()
            .object_fit(ObjectFit::Contain)
    }
}

// ---------------------------------------------------------------- the mark --

/// The one-colour mark as SVG text, black on transparent. Register it under
/// [`MARK_ASSET_PATH`] in the app's `AssetSource` (see [`asset`]) to tint it
/// with any theme colour through `svg().path(..).text_color(..)`.
pub const MARK_MONO_SVG: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../assets/brand/logo-mark-mono.svg"
));

/// The asset path [`asset`] answers for the one-colour mark.
pub const MARK_ASSET_PATH: &str = "brand/mark.svg";

/// For the app's `AssetSource::load`: the brand files that views address by
/// path. `None` for anything else, so the caller falls through to its own
/// assets.
pub fn asset(path: &str) -> Option<&'static [u8]> {
    if path == MARK_ASSET_PATH {
        return Some(MARK_MONO_SVG.as_bytes());
    }
    Provider::ALL
        .into_iter()
        .find(|provider| provider.path() == path)
        .map(Provider::svg)
}

// -------------------------------------------------------- other companies --

/// The mark of an AI provider, for the card or button that connects it and
/// nothing else (`assets/providers/README.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    Claude,
    OpenAi,
    Gemini,
    Grok,
    OpenRouter,
}

impl Provider {
    pub const ALL: [Provider; 5] = [
        Provider::Claude,
        Provider::OpenAi,
        Provider::Gemini,
        Provider::Grok,
        Provider::OpenRouter,
    ];

    /// The mark for a provider id of `rumomail_ai::connect`.
    pub fn of(id: &str) -> Option<Provider> {
        Some(match id {
            "anthropic" | "claude-code" => Provider::Claude,
            "openai" | "codex" => Provider::OpenAi,
            "gemini" => Provider::Gemini,
            "xai" | "supergrok" => Provider::Grok,
            "openrouter" => Provider::OpenRouter,
            _ => return None,
        })
    }

    fn path(self) -> &'static str {
        match self {
            Provider::Claude => "providers/claude.svg",
            Provider::OpenAi => "providers/openai.svg",
            Provider::Gemini => "providers/gemini.svg",
            Provider::Grok => "providers/grok.svg",
            Provider::OpenRouter => "providers/openrouter.svg",
        }
    }

    fn svg(self) -> &'static [u8] {
        match self {
            Provider::Claude => asset!("providers/claude.svg"),
            Provider::OpenAi => asset!("providers/openai.svg"),
            Provider::Gemini => asset!("providers/gemini.svg"),
            Provider::Grok => asset!("providers/grok.svg"),
            Provider::OpenRouter => asset!("providers/openrouter.svg"),
        }
    }

    /// The mark in its own colour; those that are black or white follow the
    /// text.
    pub fn mark(self, size: Pixels, theme: &crate::theme::Theme) -> gpui::Svg {
        let color = match self {
            Provider::Claude => gpui::rgb(0xd97757).into(),
            Provider::Gemini => gpui::rgb(0x3186ff).into(),
            Provider::OpenRouter => gpui::rgb(0x6566f1).into(),
            Provider::OpenAi | Provider::Grok => theme.text,
        };
        gpui::svg()
            .path(self.path())
            .flex_none()
            .size(size)
            .text_color(color)
    }
}

/// The colour mark (the closed orange envelope), vector, for 14 pt and up.
pub fn mark(dark: bool) -> Arc<Image> {
    let bytes = if dark {
        asset!("brand/logo-mark-dark.svg")
    } else {
        asset!("brand/logo-mark.svg")
    };
    shared(bytes, ImageFormat::SVG)
}

/// The one-colour mark in the brand ink for the given appearance (near-black
/// on light, near-white on dark). For any other colour use `svg()` with
/// [`MARK_ASSET_PATH`].
pub fn mark_mono(dark: bool) -> Arc<Image> {
    static LIGHT_INK: OnceLock<Arc<Image>> = OnceLock::new();
    static DARK_INK: OnceLock<Arc<Image>> = OnceLock::new();
    let (cell, ink) = if dark {
        (&DARK_INK, "#F5F5F7")
    } else {
        (&LIGHT_INK, "#1D1D1F")
    };
    cell.get_or_init(|| {
        let svg = MARK_MONO_SVG.replace("#000000", ink);
        Arc::new(Image::from_bytes(ImageFormat::SVG, svg.into_bytes()))
    })
    .clone()
}

/// Designed size of the wordmark image (mark plus the name) in points.
pub fn wordmark_size() -> Size<Pixels> {
    size(px(WORDMARK_WIDTH), px(WORDMARK_HEIGHT))
}

const WORDMARK_WIDTH: f32 = 139.;
const WORDMARK_HEIGHT: f32 = 32.;

/// The mark with the name "RumoMail" beside it, as one image. Where live text
/// is possible prefer `img(brand::mark(..))` next to a text element.
pub fn wordmark(dark: bool, scale_factor: f32) -> Arc<Image> {
    static ART: Art = art!("brand", "wordmark");
    shared(ART.pick(dark, scale_factor), ImageFormat::WEBP)
}

/// The wordmark at its designed size.
pub fn wordmark_element(dark: bool, window: &Window) -> Img {
    let size = wordmark_size();
    img(wordmark(dark, window.scale_factor()))
        .w(size.width)
        .h(size.height)
        .flex_none()
        .object_fit(ObjectFit::Contain)
}

// ---------------------------------------------------------------- app icon --

/// The app icon for in-app use (About, onboarding header, notch popup).
/// `points` is the size it will be shown at; exports exist at 128 and 256 px,
/// so it stays sharp up to 128 pt on a 2x display.
pub fn app_icon(dark: bool, points: f32, scale_factor: f32) -> Arc<Image> {
    let large = points * scale_factor > 128.;
    let bytes = match (dark, large) {
        (false, false) => asset!("app-icon/app-icon-128.webp"),
        (false, true) => asset!("app-icon/app-icon-256.webp"),
        (true, false) => asset!("app-icon/app-icon-dark-128.webp"),
        (true, true) => asset!("app-icon/app-icon-dark-256.webp"),
    };
    shared(bytes, ImageFormat::WEBP)
}

// ---------------------------------------------------- the paper envelope --

/// The app icon's envelope in layers, for the first run: cut from the same
/// paper (`assets/scripts/onboarding-envelope.sh`). The same in both modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Envelope {
    /// The inside, behind the letter.
    Back,
    /// The front, below the V.
    Pocket,
    /// The flap while it is shut.
    Flap,
    /// The flap's inner side, while it is open.
    Lining,
    /// What the shut flap throws on the pocket.
    Shadow,
}

impl Envelope {
    pub const ALL: [Envelope; 5] = [
        Envelope::Back,
        Envelope::Pocket,
        Envelope::Flap,
        Envelope::Lining,
        Envelope::Shadow,
    ];

    pub fn image(self) -> Arc<Image> {
        let bytes = match self {
            Envelope::Back => asset!("onboarding/back.webp"),
            Envelope::Pocket => asset!("onboarding/pocket.webp"),
            Envelope::Flap => asset!("onboarding/flap.webp"),
            Envelope::Lining => asset!("onboarding/lining.webp"),
            Envelope::Shadow => asset!("onboarding/shadow.webp"),
        };
        shared(bytes, ImageFormat::WEBP)
    }
}

// ------------------------------------------------------------------- cache --

/// One `Arc<Image>` per embedded file, built on first use. `Image::from_bytes`
/// hashes the bytes to make the id GPUI's asset cache is keyed by; doing that
/// once (a few tens of kilobytes) keeps later calls to a map lookup.
fn shared(bytes: &'static [u8], format: ImageFormat) -> Arc<Image> {
    static CACHE: OnceLock<Mutex<HashMap<usize, Arc<Image>>>> = OnceLock::new();
    let key = bytes.as_ptr() as usize;
    CACHE
        .get_or_init(Default::default)
        .lock()
        .entry(key)
        .or_insert_with(|| Arc::new(Image::from_bytes(format, bytes.to_vec())))
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{DefaultImageDecoder, ImageDecodeLimits, ImageDecoder};

    /// Decodes with the decoder the app uses and returns the pixel size.
    fn decoded_size(image: &Image) -> (i32, i32) {
        let decoded = DefaultImageDecoder
            .decode(
                image.bytes(),
                Some(&image.format()),
                ImageDecodeLimits::default(),
            )
            .expect("the embedded image decodes")
            .expect("the format is one GPUI recognises");
        let size = decoded.size(0);
        (size.width.0, size.height.0)
    }

    fn has_transparent_and_opaque_pixels(image: &Image) -> bool {
        let decoded = DefaultImageDecoder
            .decode(
                image.bytes(),
                Some(&image.format()),
                ImageDecodeLimits::default(),
            )
            .unwrap()
            .unwrap();
        let bgra = decoded.as_bytes(0).unwrap();
        let alpha = bgra.as_chunks::<4>().0.iter().map(|px| px[3]);
        alpha.clone().any(|a| a == 0) && alpha.clone().any(|a| a > 200)
    }

    #[test]
    fn every_illustration_decodes_at_its_slot_size_in_all_four_exports() {
        for it in Illustration::ALL {
            let size = it.size();
            let (w, h) = (f32::from(size.width) as i32, f32::from(size.height) as i32);
            for dark in [false, true] {
                assert_eq!(
                    decoded_size(&it.image(dark, 1.0)),
                    (w, h),
                    "{} 1x",
                    it.stem()
                );
                assert_eq!(
                    decoded_size(&it.image(dark, 2.0)),
                    (w * 2, h * 2),
                    "{} 2x",
                    it.stem()
                );
                assert!(
                    has_transparent_and_opaque_pixels(&it.image(dark, 2.0)),
                    "{} (dark: {dark}) is art on a transparent ground",
                    it.stem()
                );
            }
        }
    }

    #[test]
    fn every_key_provider_has_its_own_mark() {
        for provider in &rumomail_ai::connect::KEY_PROVIDERS {
            let mark = Provider::of(provider.id).expect(provider.id);
            let svg = std::str::from_utf8(asset(mark.path()).unwrap()).unwrap();
            assert!(svg.starts_with("<svg"), "{mark:?}");
        }
        assert_eq!(Provider::of("someone-else"), None);
    }

    #[test]
    fn every_layer_of_the_envelope_is_cut_out() {
        for layer in Envelope::ALL {
            let image = layer.image();
            let (w, h) = decoded_size(&image);
            assert!(w > h && w >= 280, "{layer:?}: {w} x {h}");
            if layer != Envelope::Shadow {
                assert!(has_transparent_and_opaque_pixels(&image), "{layer:?}");
            }
        }
    }

    #[test]
    fn light_and_dark_and_the_two_scales_are_different_files() {
        for it in Illustration::ALL {
            let ids = [
                it.image(false, 1.0).id(),
                it.image(false, 2.0).id(),
                it.image(true, 1.0).id(),
                it.image(true, 2.0).id(),
            ];
            for (i, a) in ids.iter().enumerate() {
                for b in &ids[i + 1..] {
                    assert_ne!(a, b, "{}", it.stem());
                }
            }
        }
    }

    #[test]
    fn fractional_scale_factors_take_the_2x_export() {
        let it = Illustration::EmptyInboxZero;
        assert_eq!(it.image(false, 1.5).id(), it.image(false, 2.0).id());
        assert_eq!(it.image(false, 0.9).id(), it.image(false, 1.0).id());
    }

    #[test]
    fn accessors_are_cached() {
        let it = Illustration::CalloutMcp;
        assert!(Arc::ptr_eq(&it.image(true, 2.0), &it.image(true, 2.0)));
        assert!(Arc::ptr_eq(&mark(false), &mark(false)));
        assert!(Arc::ptr_eq(&mark_mono(true), &mark_mono(true)));
        assert!(Arc::ptr_eq(
            &app_icon(false, 64., 2.0),
            &app_icon(false, 64., 2.0)
        ));
    }

    #[test]
    fn stems_are_unique_round_trip_and_follow_the_table_order() {
        for (index, it) in Illustration::ALL.into_iter().enumerate() {
            assert_eq!(it as usize, index, "ALL is in declaration order");
            assert_eq!(Illustration::from_stem(it.stem()), Some(it));
        }
        assert_eq!(Illustration::from_stem("no-such-picture"), None);
        // `art()` indexes by discriminant: two different pictures must not
        // share bytes, which a misordered table would cause.
        assert_ne!(
            Illustration::OnboardingWelcome.image(false, 1.0).id(),
            Illustration::WidgetPlaceholder.image(false, 1.0).id()
        );
    }

    #[test]
    fn app_icon_picks_the_export_by_pixel_size() {
        for dark in [false, true] {
            assert_eq!(decoded_size(&app_icon(dark, 64., 1.0)), (128, 128));
            assert_eq!(decoded_size(&app_icon(dark, 64., 2.0)), (128, 128));
            assert_eq!(decoded_size(&app_icon(dark, 128., 2.0)), (256, 256));
        }
        assert_ne!(
            app_icon(false, 64., 1.0).id(),
            app_icon(true, 64., 1.0).id()
        );
    }

    #[test]
    fn wordmark_exports_match_the_declared_size() {
        let size = wordmark_size();
        let (w, h) = (f32::from(size.width) as i32, f32::from(size.height) as i32);
        for dark in [false, true] {
            assert_eq!(decoded_size(&wordmark(dark, 1.0)), (w, h));
            assert_eq!(decoded_size(&wordmark(dark, 2.0)), (w * 2, h * 2));
        }
    }

    #[test]
    fn marks_are_self_contained_svg() {
        for image in [mark(false), mark(true), mark_mono(false), mark_mono(true)] {
            assert_eq!(image.format(), ImageFormat::SVG);
            let text = std::str::from_utf8(image.bytes()).unwrap();
            assert!(text.contains("<svg"));
            // Nothing in a brand file may point outside itself.
            assert!(!text.contains("href"), "no external references");
            assert!(!text.contains("<image"), "no embedded or linked rasters");
            assert!(!text.contains("<text"), "no text baked into the mark");
        }
        let light = String::from_utf8(mark_mono(false).bytes().to_vec()).unwrap();
        let dark = String::from_utf8(mark_mono(true).bytes().to_vec()).unwrap();
        assert!(light.contains("#1D1D1F") && !light.contains("#000000"));
        assert!(dark.contains("#F5F5F7") && !dark.contains("#000000"));
    }

    #[gpui::test]
    fn marks_rasterise_with_the_apps_svg_renderer(cx: &mut gpui::TestAppContext) {
        let renderer = cx.read(|cx| cx.svg_renderer());
        // GPUI may supersample; compare pixel counts per 64 x 64 unit square.
        let per_unit = |count: usize, side: i32| count * 64 * 64 / (side * side) as usize;
        for (name, image) in [
            ("mark", mark(false)),
            ("mark dark", mark(true)),
            ("mono", mark_mono(false)),
            ("mono dark", mark_mono(true)),
        ] {
            let rendered = image
                .to_image_data(renderer.clone())
                .unwrap_or_else(|err| panic!("{name} does not render: {err}"));
            let size = rendered.size(0);
            assert_eq!(size.width, size.height, "{name} is square");
            assert!(size.width.0 >= 64, "{name}: {size:?}");
            let bgra = rendered.as_bytes(0).unwrap();
            let opaque = bgra
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] > 200)
                .count();
            let clear = bgra
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] == 0)
                .count();
            // A drawn shape on a transparent ground, not an empty or filled square.
            assert!(
                per_unit(opaque, size.width.0) > 300,
                "{name}: {opaque} opaque pixels"
            );
            assert!(
                per_unit(clear, size.width.0) > 1000,
                "{name}: {clear} transparent pixels"
            );
        }
        // Orange paper fills most of the mark, including the flap.
        let rendered = mark(false).to_image_data(renderer).unwrap();
        let side = rendered.size(0).width.0;
        let orange = rendered
            .as_bytes(0)
            .unwrap()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 200 && px[2] > 200 && px[1] > 50 && px[1] < 180 && px[0] < 90)
            .count();
        let orange = per_unit(orange, side);
        assert!(
            (2200..3000).contains(&orange),
            "{orange} orange pixels per unit square"
        );
    }

    #[test]
    fn the_asset_hook_serves_only_the_mono_mark() {
        assert_eq!(asset(MARK_ASSET_PATH), Some(MARK_MONO_SVG.as_bytes()));
        assert_eq!(asset("icons/inbox.svg"), None);
        assert_eq!(asset(""), None);
    }

    #[test]
    fn the_embedded_imagery_stays_small() {
        let mut total = MARK_MONO_SVG.len();
        for it in Illustration::ALL {
            for dark in [false, true] {
                for scale in [1.0, 2.0] {
                    total += it.image(dark, scale).bytes().len();
                }
            }
        }
        for dark in [false, true] {
            total += mark(dark).bytes().len();
            total += wordmark(dark, 1.0).bytes().len() + wordmark(dark, 2.0).bytes().len();
            total +=
                app_icon(dark, 64., 1.0).bytes().len() + app_icon(dark, 128., 2.0).bytes().len();
        }
        assert!(total < 1_500_000, "embedded brand imagery is {total} bytes");
    }
}
