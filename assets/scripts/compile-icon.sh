#!/bin/bash
# Compiles the layered Icon Composer source (app-icon/RumoMail.icon) with Xcode's
# actool into an asset catalog the system can render itself, with its own
# default, dark and tinted appearances.
#
#   assets/scripts/compile-icon.sh <out-dir> [icon-name]
#
# Writes <out-dir>/Assets.car, <out-dir>/<icon-name>.icns (a flat fallback
# actool renders from the layers) and <out-dir>/partial.plist with the two
# Info.plist keys to merge (CFBundleIconFile, CFBundleIconName).
#
# To use it in the bundle: copy Assets.car into Contents/Resources and set
# CFBundleIconName to <icon-name>. Keep assets/app-icon/AppIcon.icns as
# CFBundleIconFile: it is the generated artwork and is what older systems and
# tools that do not read Assets.car show.
set -euo pipefail

A="$(cd "$(dirname "$0")/.." && pwd)"
out="$1"; name="${2:-RumoMail}"
mkdir -p "$out"
work="$(mktemp -d "${TMPDIR:-/tmp}/rumomail-icon.XXXXXX")"
# actool names the icon after the .icon bundle.
cp -R "$A/app-icon/RumoMail.icon" "$work/$name.icon"
xcrun actool "$work/$name.icon" --compile "$out" --app-icon "$name" \
    --platform macosx --minimum-deployment-target 13.0 \
    --output-partial-info-plist "$out/partial.plist" \
    --output-format human-readable-text
