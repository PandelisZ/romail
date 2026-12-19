# Romail brand brief

Short on purpose. It exists so that every picture in the app looks like it
came from the same hand, and so the next person adding one knows what to ask
for.

## Concept: the fold and the seal

Romail is a calm, fast mail client. Its identity is one idea drawn two ways:

* **The fold**: an envelope reduced to a rounded sheet with a single wide V
  crease. Two layers of frosted glass, one resting on the other.
* **The seal**: one small amber bead where the fold closes. It is the wax
  seal on a letter and, in the app, the dot that says "one thing wants your
  attention". There is never more than one in a picture.

Everything else is neutral glass.

## Shapes

* Rounded rectangles and continuous-corner squircles; radii generous and
  consistent (about 22 % of the short side for tiles, 12 to 16 % for sheets).
* Thick, softly frosted glass with a bright hairline rim, a faint inner
  highlight and a soft contact shadow. Matte, never mirror-like.
* Few objects (one to four), a lot of air, front-on or slightly from above.
* The mark is the fold and the seal alone: a rounded sheet, one V, one dot.
  It must survive 16 px, so nothing in it is thinner than 1/12 of its width.

## Palette (tied to the theme tokens, ARCHITECTURE.md section 19)

| Role | Value | Where it comes from / goes |
|------|-------|----------------------------|
| Glass, light | `#FFFFFF` to `#E9EAEC` | sits on `surface_content` (light) |
| Glass, dark | `#5A5C61` to `#2A2B2E`, rim `#FFFFFF` at 35 % | sits on `surface_content` (dark) |
| Tile, light icon | `#D9DADD` top to `#6E7076` bottom | icon only |
| Tile, dark icon | `#4A4B4F` top to `#1B1B1D` bottom | icon only |
| Ink (flat mark) | `#1D1D1F` on light, `#F5F5F7` on dark | in the UI use `theme.text` via `brand::mark_svg()` |
| **Seal amber** | `#F59E0B` (highlight `#FFC65C`, shade `#C96A00`) | artwork only |

Rules that follow from the theme:

* Surfaces are **neutral grey**, no blue tint anywhere.
* **Seal amber is not a UI colour.** Selection, focus and primary actions use
  the system accent (`theme.accent`). Amber appears only inside brand artwork
  (icon, mark, illustrations) and always small: under 3 % of the picture.
* Illustrations are transparent and come in a light and a dark variant; pick
  with `theme.dark`. Never put a light variant on a dark surface.
* With Reduce Transparency or Increase Contrast nothing changes in the art:
  the files are opaque-enough objects on a transparent ground, not overlays.

## Do

* Use the flat mark (`brand::mark_svg`) at 14 to 32 px, the glass mark above
  that, the app icon only where the OS shows app icons (Dock, About, notch,
  notifications, widget header).
* Set the name "Romail" in the system font next to the mark (semibold,
  tracking -1 %), or use the prepared wordmark image.
* Keep clear space of half the mark's height around it.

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
