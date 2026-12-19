# Romail assets

Brand and imagery for the app (ARCHITECTURE.md section 19, item B1). The
brief is in [`BRAND.md`](BRAND.md): one idea, "the fold and the seal", drawn
as neutral frosted glass with a single amber bead.

![contact sheet](contact-sheet.jpg)

`contact-sheet.jpg`: the three icon variants, mark and wordmark, the 13
illustrations, and the icon at 16 / 32 / 64 / 128 px, all on the light and on
the dark content surface.

## For UI owners: how to place an asset

Everything is reached through `crates/romail-app/src/brand.rs`. Views never
build a path and never read a file.

```rust
use crate::brand::{self, Illustration};

// an illustration at its designed size, right variant for theme and display
Illustration::EmptyInboxZero.element(theme.dark, window)

// or size it yourself
img(Illustration::CalloutAi.image(theme.dark, window.scale_factor())).size(px(64.))

img(brand::mark(theme.dark)).size(px(20.))            // colour mark (SVG)
img(brand::mark_mono(theme.dark)).size(px(16.))       // one-colour mark (SVG)
img(brand::app_icon(theme.dark, 64., window.scale_factor())).size(px(64.))
brand::wordmark_element(theme.dark, window)           // mark + "Romail", 108 x 32 pt
```

* Calling an accessor from `render` is fine: it returns a cached
  `Arc<gpui::Image>` of *encoded* bytes (a map lookup). GPUI decodes it on
  the background executor on first paint, caches the pixels, and repaints.
* Always pass `theme.dark`. A light picture on a dark surface (or the
  reverse) is a bug.
* Do not tint, recolour or crop the pictures, and do not use their amber as a
  UI colour: interactive things use `theme.accent`.
* Illustrations are decorative. Put the meaning in the text next to them and
  keep the image out of the accessibility tree.
* Unknown stem → `Illustration::from_stem` returns `None` → draw no image.

### Every asset, its slot and its accessor

| File stem (`assets/…`) | Intended slot | Size (pt) | Accessor |
|---|---|---|---|
| `illustrations/onboarding-welcome` | First-run, step 1 (welcome) | 320 x 240 | `Illustration::OnboardingWelcome` |
| `illustrations/onboarding-connect` | First-run, step 2 (email + app password) | 320 x 240 | `Illustration::OnboardingConnect` |
| `illustrations/onboarding-keyboard` | First-run, step 3 (keyboard-first) | 320 x 240 | `Illustration::OnboardingKeyboard` |
| `illustrations/add-account` | Add-account sheet header | 320 x 240 | `Illustration::AddAccount` |
| `illustrations/empty-inbox-zero` | Thread list: inbox is empty | 200 x 160 | `Illustration::EmptyInboxZero` |
| `illustrations/empty-no-results` | Search overlay / list: no matches | 200 x 160 | `Illustration::EmptyNoResults` |
| `illustrations/empty-no-account` | Main window before any account exists | 200 x 160 | `Illustration::EmptyNoAccount` |
| `illustrations/empty-offline` | Offline banner / list when nothing is cached | 200 x 160 | `Illustration::EmptyOffline` |
| `illustrations/callout-ai` | AI panel intro, settings header, onboarding feature row | 96 x 96 | `Illustration::CalloutAi` |
| `illustrations/callout-mcp` | MCP settings header, feature row | 96 x 96 | `Illustration::CalloutMcp` |
| `illustrations/callout-codes` | 2FA-codes settings header, feature row | 96 x 96 | `Illustration::CalloutCodes` |
| `illustrations/callout-shared-labels` | Shared-labels settings header, feature row | 96 x 96 | `Illustration::CalloutSharedLabels` |
| `illustrations/widget-placeholder` | In-app widget preview / settings | 96 x 96 | `Illustration::WidgetPlaceholder` |
| `widget/widget-placeholder` (PNG) | The Swift widget's placeholder, in its asset catalog | 120 x 120 | none (Swift; see "To wire") |
| `brand/logo-mark.svg`, `-dark.svg` | Sidebar header, About, onboarding header; 14 pt and up | any | `brand::mark(dark)` |
| `brand/logo-mark-mono.svg` | Status bar, notch, menus; anywhere one colour is wanted | any | `brand::mark_mono(dark)`; any theme colour via `svg().path(brand::MARK_ASSET_PATH)` once wired |
| `brand/logo-mark.webp` (+`@2x`, `-dark`) | Outside the app (docs, README); 64 pt raster of the mark | 64 x 64 | none (use the SVG in the app) |
| `brand/wordmark` (+`@2x`, `-dark`) | About, onboarding header | 108 x 32 | `brand::wordmark(dark, scale)`, `brand::wordmark_element(dark, window)` |
| `app-icon/app-icon-128`, `-256` (+`-dark`) | About, onboarding, notch popup | up to 128 | `brand::app_icon(dark, points, scale)` |
| `app-icon/AppIcon.icns` | The bundle icon (`CFBundleIconFile`) | 16 to 1024 px | none (bundle script) |
| `app-icon/AppIcon-dark.icns` | Optional alternate / docs | 16 to 1024 px | none |
| `app-icon/AppIcon-1024.png`, `-dark-`, `-tinted-` | Masters of the three variants (asset catalog, docs, notifications) | 1024 px | none |
| `app-icon/Romail.icon` | Layered Icon Composer source (system-rendered glass, dark and tinted) | vector | none (see "To wire") |

Every illustration exists in four exports: `<stem>.webp`, `<stem>@2x.webp`,
`<stem>-dark.webp`, `<stem>-dark@2x.webp`. All are transparent.

## Layout

```
assets/
  BRAND.md                 the brief: concept, shapes, palette, do / don't
  README.md                this file
  contact-sheet.jpg        built by scripts/build.sh
  scripts/
    generate.sh            one master image through the Codex CLI
    build.sh               masters -> every export, the .icns, the contact sheet
    compile-icon.sh        Romail.icon -> Assets.car (Xcode's actool)
    wordmark.swift         sets "Romail" in the system font (used by build.sh)
  app-icon/
    source/                generated masters (lossless WebP) + candidates.jpg
    prompts/               the prompts of the two kept masters; rejected/ for the rest
    AppIcon-1024.png  AppIcon-dark-1024.png  AppIcon-tinted-1024.png
    AppIcon.icns  AppIcon-dark.icns           16, 32, 128, 256, 512 px and @2x
    app-icon-128.webp  app-icon-256.webp  (+ -dark)      in-app copies
    Romail.icon/           icon.json + Assets/{sheet,flap,seal}.svg
  brand/
    logo-mark.svg  logo-mark-dark.svg  logo-mark-mono.svg   hand-built vector
    logo-mark.webp  wordmark.webp  (+ @2x, -dark)           built from the SVGs
  illustrations/
    source/                26 generated masters (lossless WebP)
    prompts/               <stem>.txt, plus _style-light.txt and _style-dark.txt
    <stem>.webp  <stem>@2x.webp  <stem>-dark.webp  <stem>-dark@2x.webp
  widget/
    widget-placeholder.png  (+ @2x, -dark)                   for the Swift widget
```

The icon directory is `app-icon/`, not `icon/` as first sketched: a common
global gitignore rule for macOS `Icon` files matches a directory named
`icon` on a case-insensitive disk, and git then silently skips it.

Sizes: the 52 illustration exports are 0.6 MB together; everything
`brand.rs` embeds is about 0.7 MB (a test keeps it under 1.5 MB). The `.icns`
is 1.4 MB. `source/` (16 MB) and `prompts/` are not shipped.

## How the app loads them

`brand.rs` embeds the exports with `include_bytes!` straight from this
directory (`CARGO_MANIFEST_DIR/../../assets/...`), so:

* the bundle script does **not** need to copy `assets/` into the app, apart
  from the icon;
* nothing is read from disk or fetched at run time, and an asset cannot be
  missing;
* changing a picture means rebuilding the exports (`scripts/build.sh`) and
  then the app.

Raster art is lossy WebP (quality 90) with a full-quality alpha plane; GPUI
at the pinned revision decodes WebP natively (its `image` feature, which the
workspace enables). The marks are SVG and are rasterised by GPUI at the size
they are painted.

## How the images were made

**Route.** `codex exec` (codex-cli 0.179) produces image files: asked to use
its built-in image generation tool, the agent writes a PNG under
`~/.codex/generated_images/<session>/` and copies it into its working
directory. Output is RGBA with real transparency, 1254 x 1254 (square) or
1536 x 1024 (landscape); about 40 s per image, and five can run at once.
`scripts/generate.sh` wraps exactly this. The `codex:rescue` skill and the
`codex:codex-rescue` agent were not needed and were not tried: they wrap the
same CLI for code tasks. A few runs failed at the agent's copy step (at
least two of about forty) and succeeded when repeated; one icon candidate
(`rejected/candidate-h.txt`) failed that way and was not retried.

**What was sent.** Only the prompt text stored in `*/prompts/` and, for
style, a previously generated image. Each run's working directory was an
empty scratch folder. No prompt mentions the user, the machine or the
project's files.

**Process.**

1. Brief first (`BRAND.md`).
2. Icon: seven candidates in two rounds (`app-icon/source/candidates.jpg`, left
   to right a to g). a: light tile, too little contrast at 16 px. b: dark
   tile, good, became the basis of the dark variant. c: a bare chevron and
   bead, distinctive but reads as "download". d: stacked cards, muddy when
   small. e: clear liquid-glass envelope, too busy at the rim, double tile
   border. f and g (a refined prompt: matte glass, one bold crease, a larger
   bead, single rim) were kept as the light and dark icon.
3. Illustrations: 13 light pictures, each with the light icon attached as the
   style reference. Three were rejected and redone with a new prompt
   (`empty-no-results`: the generator had put the lens on an app-icon tile;
   `empty-offline`: two rods with a gap read as nothing; `callout-codes`: a
   3:1 strip that would have been tiny in a square slot). The prompts on disk
   are the ones that produced the kept images.
4. Dark variants: each accepted light picture redrawn "as its dark twin"
   with the light picture attached, so composition matches.
5. Every result was opened and looked at, at full size and at slot size, on
   both surfaces.

**Hand-built, not generated:** the three mark SVGs, the wordmark (the name is
set in the system font by `wordmark.swift`, never generated), and the layered
`Romail.icon` source.

**Post-processing** (`scripts/build.sh`, local tools only: ImageMagick,
librsvg, iconutil, Swift):

* Icon: the generated tile is cropped to its solid extent, scaled to overfill
  the macOS icon grid's 824 px tile by 8 %, and cut with our own
  continuous-corner mask (superellipse, n = 5) on a 1024 px canvas; a
  hairline rim and the template's drop shadow (10 px blur, 10 px down, 30 %)
  are added. The tinted variant is the dark one in greyscale. `iconutil`
  builds the `.icns` from Lanczos downscales (lightly sharpened at 1x).
* Illustrations: transparent margin trimmed (alpha under 4 % ignored), fitted
  into the slot with a 3 % margin, centred, exported at 1x and 2x.

## To wire (integrator)

These are outside the asset owner's paths:

1. `crates/romail-app/src/lib.rs`: add `pub mod brand;`.
2. `scripts/bundle.sh`: replace the placeholder icon step (`make-icon.py` +
   `sips` + `iconutil`) with
   `cp "$ROOT/assets/app-icon/AppIcon.icns" "$APP/Contents/Resources/Romail.icns"`.
   `scripts/make-icon.py` can then go.
3. Optional, for system-rendered default / dark / tinted icon appearances on
   current macOS: `assets/scripts/compile-icon.sh "$APP/Contents/Resources" Romail`
   and add `CFBundleIconName = Romail` to `Info.plist` (keep
   `CFBundleIconFile`). Note that compile-icon.sh also writes a flat
   `Romail.icns` rendered from the layers into the output directory: write to
   a scratch directory and copy only `Assets.car` if the generated-art
   `.icns` from step 2 should stay the fallback. With `Assets.car` present
   the Dock shows the system's rendering of the vector layers, which is the
   same design but flatter than the generated artwork; decide by looking at
   both.
4. Widget (`apple/RomailWidget`): add `assets/widget/widget-placeholder*.png`
   to the widget's asset catalog as an image set with light and dark
   appearances (1x and 2x), and use it for the placeholder / no-data state.
5. `ui/components/icon.rs` (`Assets::load`): fall through to
   `crate::brand::asset(path)` so `svg().path(brand::MARK_ASSET_PATH)` can
   tint the one-colour mark with any theme colour.
6. Notifications and the notch popup may use `app-icon/AppIcon-1024.png` or
   `brand::app_icon`.

## Not verified

* `brand.rs` inside `romail-app`: `lib.rs` does not declare the module yet,
  and `romail-imap` (a dependency of the app crate) did not compile while
  this was written. The file was compiled, linted (clippy) and its 11 tests
  run in a throw-away crate that includes it by path against the same pinned
  GPUI build; the tests decode all 52 illustration exports, the icons and the
  wordmark with GPUI's decoder and rasterise the marks with its SVG renderer.
  Run `cargo test -p romail-app brand::` once the module is declared.
* No view shows any of this yet, so nothing was seen inside the running app.
* The icon in the Dock, Finder and a notification: the bundle script is not
  wired yet, so the `.icns` was only inspected as files (all ten
  representations present and viewed at 16, 32 and 64 px).
* `Romail.icon` compiles with `actool` (Xcode 27.3) into an `Assets.car`
  holding default, dark and tintable appearances, and actool's own flat
  rendering of it was viewed. It was not opened in Icon Composer and not seen
  rendered by the Dock.
* The widget art was not placed in the widget.
