#!/bin/bash
# Wrap the platform_demo example in an ad-hoc signed .app bundle and run it.
#
# Notifications (UNUserNotificationCenter), the Dock badge and URL schemes
# only work for a process that runs from an app bundle with a bundle
# identifier and a code signature; this script is the smallest thing that
# provides one, so those parts can be checked without the full RumoMail.app.
#
#   crates/rumomail-platform/demo-bundle.sh [--with-widget] [--no-run] [--background]
#       [--team-id <TEAMID> --sign <identity>] [-- demo options...]
#   crates/rumomail-platform/demo-bundle.sh --unregister
#
# --unregister removes the demo bundle and its LaunchServices / PlugInKit
# registration again (so the demo widget no longer shows in the gallery).
#
# --with-widget also builds the WidgetKit extension and the WidgetCenter
# bridge from apple/ and embeds them (PlugIns/, Frameworks/), which makes
# this bundle a complete miniature of what scripts/bundle.sh has to produce
# for RumoMail.app. The widget then registers as
# com.rumomail.app.platformdemo.widget.
#
# --team-id/--sign sign the bundle with a Developer ID instead of ad-hoc:
# hardened runtime, and the app and the widget share the App Group
# <TEAMID>.com.rumomail.app (the same group as RumoMail.app, so this demo can
# write the snapshot that RumoMail's widget reads). Local use only.
#
# --background starts the demo without bringing it to the front (open -g),
# which is what the notch focus check needs.
#
# The bundle goes to target/platform-demo/RumoMailPlatformDemo.app. Output of
# the demo is written to target/platform-demo/demo.log (apps started through
# LaunchServices have no terminal).
set -euo pipefail

cd "$(dirname "$0")/../.."
ROOT="$(pwd)"
OUT="$ROOT/target/platform-demo"
APP="$OUT/RumoMailPlatformDemo.app"
BUNDLE_ID="com.rumomail.app.platformdemo"

RUN=1
WIDGET=0
TEAM_ID=""
SIGN="-"
OPEN_ARGS=(-W -n)
while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-run) RUN=0; shift ;;
        --with-widget) WIDGET=1; shift ;;
        --team-id) TEAM_ID="$2"; shift 2 ;;
        --sign) SIGN="$2"; shift 2 ;;
        --background) OPEN_ARGS+=(-g); shift ;;
        --unregister)
            LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
            if [[ -d "$APP" ]]; then
                pluginkit -r "$APP/Contents/PlugIns/RumoMailWidget.appex" 2>/dev/null || true
                "$LSREGISTER" -u "$APP" || true
                rm -rf "$APP"
            fi
            echo "removed $APP"
            exit 0 ;;
        --) shift; break ;;
        *) break ;;
    esac
done

if [[ -n "$TEAM_ID" && "$SIGN" == "-" ]]; then
    echo "demo-bundle.sh: --team-id needs --sign <identity of that team>" >&2
    exit 2
fi

cargo build -p rumomail-platform --example platform_demo --bin rumomail-clipboard-watchdog

rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS"
cp "$ROOT/target/debug/examples/platform_demo" "$APP/Contents/MacOS/platform_demo"
# The clipboard watchdog helper sits next to the executable, as in RumoMail.app.
cp "$ROOT/target/debug/rumomail-clipboard-watchdog" "$APP/Contents/MacOS/rumomail-clipboard-watchdog"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleName</key><string>RumoMail Platform Demo</string>
    <key>CFBundleDisplayName</key><string>RumoMail Platform Demo</string>
    <key>CFBundleExecutable</key><string>platform_demo</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>0.1.0</string>
    <key>CFBundleVersion</key><string>1</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSUserNotificationAlertStyle</key><string>alert</string>
</dict>
</plist>
PLIST
if [[ -n "$TEAM_ID" ]]; then
    /usr/libexec/PlistBuddy -c "Add :RumoMailAppGroup string $TEAM_ID.com.rumomail.app" \
        "$APP/Contents/Info.plist"
fi
TEAM_ARGS=()
[[ "$SIGN" != "-" ]] && TEAM_ARGS+=(--sign "$SIGN")
[[ -n "$TEAM_ID" ]] && TEAM_ARGS+=(--team-id "$TEAM_ID")
BRIDGE_ARGS=()
[[ "$SIGN" != "-" ]] && BRIDGE_ARGS+=(--sign "$SIGN")

if [[ $WIDGET -eq 1 ]]; then
    # Nested code is built and signed first; the app is signed last, without
    # --deep, so the extension keeps its own (sandbox) entitlements.
    "$ROOT/apple/RumoMailWidget/build.sh" appex --out "$APP/Contents/PlugIns" \
        --bundle-id "$BUNDLE_ID.widget" --version 0.1.0 --build 1 \
        ${TEAM_ARGS[@]+"${TEAM_ARGS[@]}"}
    "$ROOT/apple/RumoMailWidget/build.sh" bridge --out "$APP/Contents/Frameworks" \
        ${BRIDGE_ARGS[@]+"${BRIDGE_ARGS[@]}"}
fi

if [[ "$SIGN" == "-" ]]; then
    # Ad-hoc signature ("-").
    codesign --force --sign - --identifier "$BUNDLE_ID.clipboard-watchdog" \
        "$APP/Contents/MacOS/rumomail-clipboard-watchdog"
    codesign --force --sign - --identifier "$BUNDLE_ID" "$APP"
else
    codesign --force --options runtime --timestamp --sign "$SIGN" \
        --identifier "$BUNDLE_ID.clipboard-watchdog" \
        "$APP/Contents/MacOS/rumomail-clipboard-watchdog"
    ENTITLEMENTS=()
    if [[ -n "$TEAM_ID" ]]; then
        ENT="$OUT/demo.entitlements"
        cat > "$ENT" <<ENT_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.application-groups</key>
    <array><string>$TEAM_ID.com.rumomail.app</string></array>
</dict>
</plist>
ENT_END
        ENTITLEMENTS=(--entitlements "$ENT")
    fi
    codesign --force --options runtime --timestamp --sign "$SIGN" \
        --identifier "$BUNDLE_ID" ${ENTITLEMENTS[@]+"${ENTITLEMENTS[@]}"} "$APP"
fi
codesign --verify --strict "$APP"
echo "bundle: $APP"
if [[ $WIDGET -eq 1 ]]; then
    # Tell LaunchServices about the bundle so PlugInKit discovers the widget.
    LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
    "$LSREGISTER" -f -R "$APP" || true
    pluginkit -a "$APP/Contents/PlugIns/RumoMailWidget.appex" || true
    sleep 1
    echo "pluginkit:"
    pluginkit -m -A -D -v -i "$BUNDLE_ID.widget" || true
fi

if [[ $RUN -eq 1 ]]; then
    : > "$OUT/demo.log"
    # -W waits for the app to quit; -n starts a fresh instance; -g (with
    # --background) leaves the frontmost app in front.
    open "${OPEN_ARGS[@]}" "$APP" --stdout "$OUT/demo.log" --stderr "$OUT/demo.log" --args "$@"
    cat "$OUT/demo.log"
fi
