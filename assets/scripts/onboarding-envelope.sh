#!/bin/bash
# Cuts the onboarding envelope (assets/onboarding/*.webp) from the app icon's
# paper. Needs ImageMagick and cwebp.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
PAPER="$ROOT/assets/app-icon/RumoMail.icon/Assets/paper.png"
OUT="$ROOT/assets/onboarding"
WORK="$(mktemp -d)"; cd "$WORK"
mask() { magick -size "$1" xc:none -fill white -draw "path '$2'" "$3"; }
cut() { magick "$1" "$2" -alpha off -compose CopyOpacity -composite "$3"; }
edge() { magick "$1" \( -size "$2" xc:none -fill none -stroke "rgba(255,196,140,0.8)" -strokewidth 5 -draw "path '$3'" \) -composite "$4"; }
# Clean paper: the sheet below the fold's shadow, mirrored to fill a page.
magick "$PAPER" -crop 1024x200+0+824 +repage \( +clone -flip \) -append \( +clone -flip \) -append \( +clone -flip \) -append -crop 1024x1024+0+0 +repage clean.png
magick clean.png -crop 1024x760+0+0 +repage body.png
magick clean.png -crop 1024x600+0+0 +repage sheet.png
# Back: the lining, darker towards the bottom.
mask 1024x760 "M 0,30 Q 0,0 30,0 L 994,0 Q 1024,0 1024,30 L 1024,670 Q 1024,760 934,760 L 90,760 Q 0,760 0,670 Z" back-mask.png
magick body.png -modulate 62,92 \( -size 1024x760 gradient:"rgba(40,8,0,0.10)"-"rgba(40,8,0,0.55)" \) -composite back0.png
cut back0.png back-mask.png back.png
# Pocket: the front, below a V with a lit cut edge.
mask 1024x760 "M 0,34 L 440,452 Q 512,518 584,452 L 1024,34 L 1024,670 Q 1024,760 934,760 L 90,760 Q 0,760 0,670 Z" pocket-mask.png
cut body.png pocket-mask.png pocket0.png
edge pocket0.png 1024x760 "M 0,37 L 440,455 Q 512,521 584,455 L 1024,37" pocket.png
# Flap: closed (outside), and its lining when open (pointing up).
F="M 0,30 Q 0,0 30,0 L 994,0 Q 1024,0 1024,30 L 1024,84 L 584,532 Q 512,598 440,532 L 0,84 Z"
mask 1024x600 "$F" flap-mask.png
magick sheet.png -modulate 104,100 flapsheet.png
cut flapsheet.png flap-mask.png flap0.png
edge flap0.png 1024x600 "M 0,82 L 440,529 Q 512,595 584,529 L 1024,82" flap.png
mask 1024x600 "M 0,0 L 1024,0 L 1024,84 L 584,532 Q 512,598 440,532 L 0,84 Z" lining-mask.png
magick sheet.png -modulate 78,95 lining0.png
cut lining0.png lining-mask.png lining1.png; magick lining1.png -flip lining.png
# The shadow the flap throws on the pocket: the flap plus 60 px all round.
magick flap-mask.png -alpha extract extract.png
magick \( -size 1024x600 xc:"rgb(70,14,0)" \) extract.png -alpha off -compose CopyOpacity -composite -bordercolor none -border 60 -blur 0x18 -channel A -evaluate multiply 0.6 +channel shadow.png
mkdir -p "$OUT"
for f in back pocket flap lining; do magick $f.png -resize 60% s.png; cwebp -quiet -q 88 -alpha_q 100 s.png -o "$OUT/$f.webp"; done
magick shadow.png -resize 25% s.png; cwebp -quiet -q 70 -alpha_q 90 s.png -o "$OUT/shadow.webp"
if [[ -n "${KEEP:-}" ]]; then cp ./*.png "$KEEP"; fi
