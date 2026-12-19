#!/bin/bash
# Rebuilds every exported asset from the masters in */source and brand/*.svg.
#
#   assets/scripts/build.sh            everything
#   assets/scripts/build.sh icon       only the app icon (and .icns)
#   assets/scripts/build.sh brand      only the mark and wordmark
#   assets/scripts/build.sh art        only the illustrations and widget art
#   assets/scripts/build.sh sheet      only the contact sheet
#
# Needs ImageMagick 7 (`magick`, with WebP), `rsvg-convert`, `iconutil`,
# `python3` and (for the wordmark only) `swift`. Nothing is downloaded; the
# script never talks to the network. Outputs are deterministic for a given
# set of masters and tool versions.
set -euo pipefail

A="$(cd "$(dirname "$0")/.." && pwd)"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/romail-assets.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT
what="${1:-all}"

# Lossy WebP with a full-quality alpha plane: 10 to 20 times smaller than PNG
# for this kind of soft-gradient art, and GPUI decodes it natively.
WEBP=(-quality 90 -define webp:alpha-quality=100 -define webp:method=6 -define webp:use-sharp-yuv=true)

# ---------------------------------------------------------------- app icon --
# macOS icon grid: 1024 px canvas, 824 px tile centred, continuous corners,
# drop shadow of 10 px blur / 10 px down / 30 % black (Apple's template).
ICON_CANVAS=1024
ICON_TILE=824

tile_mask_svg() { # <out.svg> <fill|stroke>
    python3 - "$1" "$2" <<'PY'
import math, sys
out, mode = sys.argv[1], sys.argv[2]
c, a, n = 512.0, 412.0, 5.0          # centre, half-size, superellipse exponent
pts = []
for i in range(720):
    t = 2 * math.pi * i / 720
    ct, st = math.cos(t), math.sin(t)
    x = c + a * math.copysign(abs(ct) ** (2 / n), ct)
    y = c + a * math.copysign(abs(st) ** (2 / n), st)
    pts.append(f"{x:.2f},{y:.2f}")
if mode == "fill":
    style = 'fill="#fff"'
else:
    style = 'fill="none" stroke="#fff" stroke-width="5"'
open(out, "w").write(
    f'<svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024">'
    f'<polygon points="{" ".join(pts)}" {style}/></svg>')
PY
}

build_icon_variant() { # <master.webp> <out-1024.png> <rim-opacity %>
    local src="$1" out="$2" rim="$3" geom over
    # The generated tile: its solid extent, scaled to overfill our tile by 8 %
    # so the generator's own (inexact) corners fall outside the mask.
    geom="$(magick "$src" -alpha extract -threshold 50% -format '%@' info:)"
    over=$(( ICON_TILE * 108 / 100 ))
    magick "$src" -crop "$geom" +repage -resize "${over}x${over}!" "$WORK/tile.png"
    # Underlay for any sliver the overfill leaves in the corners: the tile's
    # own edge gradient (a strip left of the glyph, clear of the corners).
    magick "$WORK/tile.png" -crop "8x76%+50+$(( over * 12 / 100 ))" +repage \
        -alpha off -resize "${ICON_CANVAS}x${ICON_CANVAS}!" -blur 0x12 "$WORK/under.png"
    magick "$WORK/under.png" "$WORK/tile.png" -gravity center -composite \
        "$WORK/mask.png" -alpha off -compose CopyOpacity -composite "$WORK/shaped.png"
    # Hairline rim, brighter at the top: the stroke, kept inside the tile.
    magick "$WORK/rim.png" "$WORK/mask.png" -compose Multiply -composite \
        \( -size "${ICON_CANVAS}x${ICON_CANVAS}" gradient:"gray(${rim}%)"-"gray($(( rim / 4 ))%)" \) \
        -compose Multiply -composite "$WORK/rim-alpha.png"
    magick -size "${ICON_CANVAS}x${ICON_CANVAS}" xc:white "$WORK/rim-alpha.png" \
        -alpha off -compose CopyOpacity -composite "$WORK/rim-layer.png"
    magick "$WORK/shaped.png" "$WORK/rim-layer.png" -compose Over -composite "$WORK/rimmed.png"
    # Drop shadow under the tile, then back onto the exact canvas.
    magick "$WORK/rimmed.png" \( +clone -background black -shadow 30x10+0+10 \) +swap \
        -background none -layers merge +repage \
        -gravity center -extent "${ICON_CANVAS}x${ICON_CANVAS}" \
        -define png:compression-level=9 -strip "$out"
}

build_icns() { # <1024.png> <out.icns>
    local set="$WORK/$(basename "$2" .icns).iconset" size double
    mkdir -p "$set"
    for size in 16 32 128 256 512; do
        double=$(( size * 2 ))
        magick "$1" -filter Lanczos -resize "${size}x${size}" -unsharp 0x0.6+0.5+0 -strip "$set/icon_${size}x${size}.png"
        magick "$1" -filter Lanczos -resize "${double}x${double}" -strip "$set/icon_${size}x${size}@2x.png"
    done
    iconutil -c icns "$set" -o "$2"
}

build_icon() {
    tile_mask_svg "$WORK/mask.svg" fill
    tile_mask_svg "$WORK/rim.svg" stroke
    rsvg-convert "$WORK/mask.svg" -o "$WORK/mask-a.png"
    rsvg-convert "$WORK/rim.svg" -o "$WORK/rim-a.png"
    magick "$WORK/mask-a.png" -alpha extract "$WORK/mask.png"
    magick "$WORK/rim-a.png" -alpha extract "$WORK/rim.png"

    build_icon_variant "$A/app-icon/source/AppIcon-light-generated.webp" "$A/app-icon/AppIcon-1024.png" 60
    build_icon_variant "$A/app-icon/source/AppIcon-dark-generated.webp" "$A/app-icon/AppIcon-dark-1024.png" 32
    # Tinted mode wants a greyscale picture the system colours itself.
    magick "$A/app-icon/AppIcon-dark-1024.png" -colorspace Gray -level 4%,82% -colorspace sRGB \
        -define png:compression-level=9 -strip "$A/app-icon/AppIcon-tinted-1024.png"

    build_icns "$A/app-icon/AppIcon-1024.png" "$A/app-icon/AppIcon.icns"
    build_icns "$A/app-icon/AppIcon-dark-1024.png" "$A/app-icon/AppIcon-dark.icns"

    # In-app copies (About, onboarding, notch): 64 pt and 128 pt at 2x.
    local px
    for px in 128 256; do
        magick "$A/app-icon/AppIcon-1024.png" -resize "${px}x${px}" "${WEBP[@]}" "$A/app-icon/app-icon-${px}.webp"
        magick "$A/app-icon/AppIcon-dark-1024.png" -resize "${px}x${px}" "${WEBP[@]}" "$A/app-icon/app-icon-dark-${px}.webp"
    done
}

# ------------------------------------------------------------------- brand --
build_brand() {
    local variant ink scale suffix h
    for variant in light dark; do
        if [ "$variant" = light ]; then ink=1D1D1F; svg="$A/brand/logo-mark.svg"; stem=""; else ink=F5F5F7; svg="$A/brand/logo-mark-dark.svg"; stem="-dark"; fi
        for scale in 1 2; do
            if [ "$scale" = 1 ]; then suffix=""; else suffix="@2x"; fi
            # Mark alone, 64 pt.
            rsvg-convert -w $(( 64 * scale )) -h $(( 64 * scale )) "$svg" -o "$WORK/mark.png"
            magick "$WORK/mark.png" -define webp:lossless=true -define webp:method=6 "$A/brand/logo-mark${stem}${suffix}.webp"
            # Wordmark: mark (32 pt) + "Romail" (22 pt semibold), 32 pt tall.
            h=$(( 32 * scale ))
            rsvg-convert -w "$h" -h "$h" "$svg" -o "$WORK/wm-mark.png"
            swift "$A/scripts/wordmark.swift" "$WORK/wm-text.png" 22 "$scale" "$ink"
            magick "$WORK/wm-mark.png" \( -size "$(( 7 * scale ))x${h}" xc:none \) \
                \( "$WORK/wm-text.png" -background none -gravity center -extent "x${h}" \) \
                -background none -gravity center +append +repage \
                -define webp:lossless=true -define webp:method=6 "$A/brand/wordmark${stem}${suffix}.webp"
        done
    done
}

# ----------------------------------------------------------- illustrations --
# fit <master> <width px> <height px> <out>: trim the transparent margin, fit
# inside the slot with a 3 % margin, centre on a transparent canvas.
fit() {
    local src="$1" w="$2" h="$3" out="$4" geom iw ih
    geom="$(magick "$src" -alpha extract -threshold 4% -format '%@' info:)"
    iw=$(( w * 94 / 100 )); ih=$(( h * 94 / 100 ))
    magick "$src" -crop "$geom" +repage -filter Lanczos -resize "${iw}x${ih}" \
        -background none -gravity center -extent "${w}x${h}" -strip "${@:5}" "$out"
}

build_art() {
    local name w h variant
    while read -r name w h; do
        for variant in "" "-dark"; do
            fit "$A/illustrations/source/${name}${variant}.webp" "$w" "$h" \
                "$A/illustrations/${name}${variant}.webp" "${WEBP[@]}"
            fit "$A/illustrations/source/${name}${variant}.webp" $(( w * 2 )) $(( h * 2 )) \
                "$A/illustrations/${name}${variant}@2x.webp" "${WEBP[@]}"
        done
    done <<'SLOTS'
onboarding-welcome 320 240
onboarding-connect 320 240
onboarding-keyboard 320 240
add-account 320 240
empty-inbox-zero 200 160
empty-no-results 200 160
empty-no-account 200 160
empty-offline 200 160
callout-ai 96 96
callout-mcp 96 96
callout-codes 96 96
callout-shared-labels 96 96
widget-placeholder 96 96
SLOTS
    # The widget extension is Swift and reads PNGs from its asset catalog.
    for variant in "" "-dark"; do
        fit "$A/illustrations/source/widget-placeholder${variant}.webp" 120 120 \
            "$A/widget/widget-placeholder${variant}.png" -define png:compression-level=9
        fit "$A/illustrations/source/widget-placeholder${variant}.webp" 240 240 \
            "$A/widget/widget-placeholder${variant}@2x.png" -define png:compression-level=9
    done
}

# ----------------------------------------------------------- contact sheet --
build_sheet() {
    local light=() dark=() name
    for name in onboarding-welcome onboarding-connect onboarding-keyboard add-account \
        empty-inbox-zero empty-no-results empty-no-account empty-offline \
        callout-ai callout-mcp callout-codes callout-shared-labels widget-placeholder; do
        light+=("$A/illustrations/${name}@2x.webp")
        dark+=("$A/illustrations/${name}-dark@2x.webp")
    done
    magick montage "$A/app-icon/AppIcon-1024.png" "$A/app-icon/AppIcon-dark-1024.png" "$A/app-icon/AppIcon-tinted-1024.png" \
        "$A/brand/logo-mark@2x.webp" "$A/brand/wordmark@2x.webp" \
        -background '#F5F5F7' -geometry 220x220+14+14 -tile 5x1 "$WORK/s-top-l.png"
    magick montage "$A/app-icon/AppIcon-1024.png" "$A/app-icon/AppIcon-dark-1024.png" "$A/app-icon/AppIcon-tinted-1024.png" \
        "$A/brand/logo-mark-dark@2x.webp" "$A/brand/wordmark-dark@2x.webp" \
        -background '#1C1C1E' -geometry 220x220+14+14 -tile 5x1 "$WORK/s-top-d.png"
    magick montage "${light[@]}" -background '#F5F5F7' -geometry 220x170+14+10 -tile 5x "$WORK/s-art-l.png"
    magick montage "${dark[@]}" -background '#1C1C1E' -geometry 220x170+14+10 -tile 5x "$WORK/s-art-d.png"
    # The icon at the sizes the Dock and Finder really use.
    local sizes=() s
    for s in 16 32 64 128; do
        magick "$A/app-icon/AppIcon-1024.png" -resize "${s}x${s}" "$WORK/sz-$s.png"; sizes+=("$WORK/sz-$s.png")
    done
    magick "${sizes[@]}" -background '#F5F5F7' -gravity center -extent 155x155 +append "$WORK/s-sz-l.png"
    magick "${sizes[@]}" -background '#1C1C1E' -gravity center -extent 155x155 +append "$WORK/s-sz-d.png"
    magick "$WORK/s-sz-l.png" "$WORK/s-sz-d.png" +append -background '#F5F5F7' -gravity west -extent 1240x155 "$WORK/s-sz.png"
    magick "$WORK/s-top-l.png" "$WORK/s-art-l.png" "$WORK/s-sz.png" "$WORK/s-top-d.png" "$WORK/s-art-d.png" \
        -background '#F5F5F7' -append -strip -quality 86 "$A/contact-sheet.jpg"
}

case "$what" in
    icon) build_icon ;;
    brand) build_brand ;;
    art) build_art ;;
    sheet) build_sheet ;;
    all) build_icon; build_brand; build_art; build_sheet ;;
    *) echo "unknown target: $what" >&2; exit 2 ;;
esac
echo "assets: built $what"
