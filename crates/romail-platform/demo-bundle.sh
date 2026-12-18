#!/bin/bash
# Wrap the platform_demo example in an ad-hoc signed .app bundle and run it.
#
# Notifications (UNUserNotificationCenter), the Dock badge and URL schemes
# only work for a process that runs from an app bundle with a bundle
# identifier and a code signature; this script is the smallest thing that
# provides one, so those parts can be checked without the full Romail.app.
#
#   crates/romail-platform/demo-bundle.sh [--with-widget] [--no-run] [-- demo options...]
#   crates/romail-platform/demo-bundle.sh --unregister
#
# --unregister removes the demo bundle and its LaunchServices / PlugInKit
# registration again (so the demo widget no longer shows in the gallery).
#
# --with-widget also builds the WidgetKit extension and the WidgetCenter
# bridge from apple/ and embeds them (PlugIns/, Frameworks/), which makes
# this bundle a complete miniature of what scripts/bundle.sh has to produce
# for Romail.app. The widget then registers as
# sh.roder.romail.platformdemo.widget.
#
# The bundle goes to target/platform-demo/RomailPlatformDemo.app. Output of
# the demo is written to target/platform-demo/demo.log (apps started through
# LaunchServices have no terminal).
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT="$(pwd)"
OUT="$ROOT/target/platform-demo"
APP="$OUT/RomailPlatformDemo.app"
BUNDLE_ID="sh.roder.romail.platformdemo"

RUN=1
WIDGET=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-run) RUN=0; shift ;;
        --with-widget) WIDGET=1; shift ;;
        --unregister)
            LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
            if [[ -d "$APP" ]]; then
                pluginkit -r "$APP/Contents/PlugIns/RomailWidget.appex" 2>/dev/null || true
                "$LSREGISTER" -u "$APP" || true
                rm -rf "$APP"
            fi
            echo "removed $APP"
            exit 0 ;;
        --) shift; break ;;
        *) break ;;
    esac
done

cargo build -p romail-platform --example platform_demo

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp "$ROOT/target/debug/examples/platform_demo" "$APP/Contents/MacOS/platform_demo"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleName</key><string>Romail Platform Demo</string>
    <key>CFBundleDisplayName</key><string>Romail Platform Demo</string>
    <key>CFBundleExecutable</key><string>platform_demo</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>0.1.0</string>
    <key>CFBundleVersion</key><string>1</string>
    <key>LSMinimumSystemVersion</key><string>14.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSUserNotificationAlertStyle</key><string>alert</string>
</dict>
</plist>
PLIST

if [[ $WIDGET -eq 1 ]]; then
    # Nested code is built and signed first; the app is signed last, without
    # --deep, so the extension keeps its own (sandbox) entitlements.
    "$ROOT/apple/RomailWidget/build.sh" appex --out "$APP/Contents/PlugIns" \
        --bundle-id "$BUNDLE_ID.widget" --version 0.1.0 --build 1
    "$ROOT/apple/RomailWidget/build.sh" bridge --out "$APP/Contents/Frameworks"
fi

# Ad-hoc signature ("-"): enough for UNUserNotificationCenter on this macOS.
codesign --force --sign - --identifier "$BUNDLE_ID" "$APP"
codesign --verify --strict "$APP"
echo "bundle: $APP"
if [[ $WIDGET -eq 1 ]]; then
    # Tell LaunchServices about the bundle so PlugInKit discovers the widget.
    LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
    "$LSREGISTER" -f -R "$APP" || true
    pluginkit -a "$APP/Contents/PlugIns/RomailWidget.appex" || true
    sleep 1
    echo "pluginkit:"
    pluginkit -m -A -D -v -i "$BUNDLE_ID.widget" || true
fi

if [[ $RUN -eq 1 ]]; then
    : > "$OUT/demo.log"
    # -W waits for the app to quit; -n starts a fresh instance.
    open -W -n "$APP" --stdout "$OUT/demo.log" --stderr "$OUT/demo.log" --args "$@"
    cat "$OUT/demo.log"
fi
