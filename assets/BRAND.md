# RumoMail Express B

Use the [Express handbook and production files](express/README.md) for marketing. The approved B wordmark has ten short lines aligned to the R. Use Archivo 900 Italic for campaign headlines and upright DM Sans for reading. Reserve the speed lines for the supplied wordmark. Keep the native app icon as the closed orange envelope.

## Orange paper

The app icon is a closed envelope made from vivid orange paper. The tile
itself is the envelope. A broad V with a softly rounded tip ends about
70% down the tile. Keep the pocket uninterrupted, with no seal, clasp,
letter, lower seams or inset glyph. Fine grain, a bright cut edge and a
tight shadow give the fold depth.

Use `app-icon/RumoMail.icon/Assets/paper.png` as the full-bleed master.
The system supplies its corner mask. For small sizes use the simplified
orange SVG mark, or the one-colour outline for tinted controls. The
wordmark pairs it with RumoMail in system semibold. Keep keyboard focus
visible and use the system accent for native controls.

The website uses warm paper (#FFFAF2), ink (#100F0D) and orange (#FF530D).
The homepage opens the fold to reveal the inbox. The static brand stays
closed.

## Supporting illustrations

Existing in-app illustrations use the original glass and amber palette.
These rules apply only to those illustrations.

## Shapes

* Rounded rectangles and continuous-corner squircles; radii generous and
  consistent (about 22 % of the short side for tiles, 12 to 16 % for sheets).
* Thick, softly frosted glass with a bright hairline rim, a faint inner
  highlight and a soft contact shadow. Matte, never mirror-like.
* Few objects (one to four), a lot of air, front-on or slightly from above.
* Keep shapes simple at small sizes.

## Palette (tied to the theme tokens, ARCHITECTURE.md section 19)

| Role | Value | Where it comes from / goes |
|------|-------|----------------------------|
| Glass, light | `#FFFFFF` to `#E9EAEC` | sits on `surface_content` (light) |
| Glass, dark | `#5A5C61` to `#2A2B2E`, rim `#FFFFFF` at 35 % | sits on `surface_content` (dark) |
| Ink (flat mark) | `#1D1D1F` on light, `#F5F5F7` on dark | in the UI use `theme.text` via `brand::mark_mono()` |
| **Seal amber** | `#F59E0B` (highlight `#FFC65C`, shade `#C96A00`) | artwork only |

Rules that follow from the theme:

* Surfaces are **neutral grey**, no blue tint anywhere.
* **Seal amber is not a UI colour.** Selection, focus and primary actions use
  the system accent (`theme.accent`). Amber appears only inside brand artwork
  (supporting illustrations) and always small: under 3 % of the picture.
* Illustrations are transparent and come in a light and a dark variant; pick
  with `theme.dark`. Never put a light variant on a dark surface.
* With Reduce Transparency or Increase Contrast nothing changes in the art:
  the files are opaque-enough objects on a transparent ground, not overlays.

## Don't

* No text, letters, digits or "@" inside any picture.
* No second colour, no gradients of hue, no blue.
* No stock-art people, hands, paper planes, clouds-with-faces, confetti.
* Nothing that could be mistaken for another company's mark: no blue
  envelope tile, no multicolour M, no paper plane, no bitten or leaf shapes.
* Do not recolour the seal to the system accent; do not add a second bead.
* Do not stretch, rotate or put the mark on a busy photo.

## Asking for a new picture

Reuse the style paragraph at the top of `illustrations/prompts/_style-light.txt`
(or `_style-dark.txt`), describe one to four glass objects and where the
single amber bead sits, and attach `app-icon/source/AppIcon-light-generated.webp`
as the style reference (`scripts/generate.sh` does both). For the dark
variant, redraw the accepted light picture with `_style-dark.txt`. See
`README.md` for the commands and the post-processing script.
