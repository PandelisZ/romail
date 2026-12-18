#!/bin/bash
# Build Romail.app.
#
#   scripts/bundle.sh [--out <dir>] [--version <x.y.z>] [--build <n>]
#                     [--team-id <TEAMID>] [--sign <identity>]
#                     [--arch <arm64|x86_64>] [--no-widget] [--skip-build]
#                     [--register]
#
# Produces <dir>/Romail.app (default dir: dist/) containing
#   Contents/MacOS/romail            the app
#   Contents/MacOS/romail-mcp        stdio bridge for MCP clients
#   Contents/PlugIns/RomailWidget.appex        the WidgetKit extension
#   Contents/Frameworks/libRomailWidgetBridge.dylib   widget reload bridge
#   Contents/Resources/Romail.icns   placeholder icon, drawn locally
#
# Signing: ad-hoc ("-") by default. Notifications, the notch popup, the
# clipboard and the romail:// scheme work with an ad-hoc signature; the
# widget then reads its snapshot through a sandbox exception for one file.
# With --team-id and --sign "Developer ID Application: ... (<TEAMID>)" the
# app and the widget share the App Group <TEAMID>.sh.roder.romail instead
# (not tested here, see crates/romail-platform/PLATFORM.md).
#
# The app is signed last and never with --deep: --deep would re-sign the
# widget extension without its sandbox, and WidgetKit would ignore it.
#
# --register tells LaunchServices about the bundle so the widget shows up
# in the gallery without moving the app to /Applications. Undo with
#   lsregister -u <dir>/Romail.app
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BUNDLE_ID="sh.roder.romail"
OUT="$ROOT/dist"
VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
BUILD="1"
TEAM_ID=""
SIGN="-"
ARCH=""
WIDGET=1
CARGO_BUILD=1
REGISTER=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out) OUT="$2"; shift 2 ;;
        --version) VERSION="$2"; shift 2 ;;
        --build) BUILD="$2"; shift 2 ;;
        --team-id) TEAM_ID="$2"; shift 2 ;;
        --sign) SIGN="$2"; shift 2 ;;
        --arch) ARCH="$2"; shift 2 ;;
        --no-widget) WIDGET=0; shift ;;
        --skip-build) CARGO_BUILD=0; shift ;;
        --register) REGISTER=1; shift ;;
        -h|--help) sed -n '2,29p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
        *) echo "bundle.sh: unknown argument $1" >&2; exit 2 ;;
    esac
done
if [[ -n "$TEAM_ID" && "$SIGN" == "-" ]]; then
    echo "bundle.sh: --team-id needs --sign <identity of that team>" >&2
    exit 2
fi

# ---- 1. binaries ------------------------------------------------------------
TARGET_DIR="$ROOT/target/release"
CARGO_ARGS=(build --release -p romail-app -p romail-mcp)
if [[ -n "$ARCH" ]]; then
    case "$ARCH" in
        arm64) TRIPLE="aarch64-apple-darwin" ;;
        x86_64) TRIPLE="x86_64-apple-darwin" ;;
        *) echo "bundle.sh: --arch must be arm64 or x86_64" >&2; exit 2 ;;
    esac
    CARGO_ARGS+=(--target "$TRIPLE")
    TARGET_DIR="$ROOT/target/$TRIPLE/release"
fi
if [[ "$CARGO_BUILD" == 1 ]]; then
    (cd "$ROOT" && cargo "${CARGO_ARGS[@]}")
fi
for binary in romail romail-mcp; do
    [[ -x "$TARGET_DIR/$binary" ]] || { echo "bundle.sh: $TARGET_DIR/$binary is missing" >&2; exit 1; }
done

APP="$OUT/Romail.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/PlugIns" "$APP/Contents/Frameworks"
cp "$TARGET_DIR/romail" "$APP/Contents/MacOS/romail"
cp "$TARGET_DIR/romail-mcp" "$APP/Contents/MacOS/romail-mcp"

# ---- 2. icon (placeholder, generated here) -------------------------------------
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
python3 "$ROOT/scripts/make-icon.py" "$WORK/icon.png"
ICONSET="$WORK/Romail.iconset"
mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$WORK/icon.png" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "$double" "$double" "$WORK/icon.png" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Romail.icns"

# ---- 3. Info.plist -----------------------------------------------------------------
PLIST="$APP/Contents/Info.plist"
cat > "$PLIST" <<PLIST_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleExecutable</key><string>romail</string>
    <key>CFBundleName</key><string>Romail</string>
    <key>CFBundleDisplayName</key><string>Romail</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$BUILD</string>
    <key>CFBundleIconFile</key><string>Romail</string>
    <key>LSMinimumSystemVersion</key><string>14.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.productivity</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
    <key>NSUserNotificationAlertStyle</key><string>alert</string>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleURLName</key><string>$BUNDLE_ID</string>
            <key>CFBundleURLSchemes</key><array><string>romail</string></array>
        </dict>
    </array>
</dict>
</plist>
PLIST_END
if [[ -n "$TEAM_ID" ]]; then
    /usr/libexec/PlistBuddy -c "Add :RomailAppGroup string $TEAM_ID.$BUNDLE_ID" "$PLIST"
fi
plutil -lint "$PLIST" >/dev/null

# ---- 4. widget extension and reload bridge -----------------------------------------
SIGN_ARGS=()
[[ "$SIGN" != "-" ]] && SIGN_ARGS+=(--sign "$SIGN")
[[ -n "$TEAM_ID" ]] && SIGN_ARGS+=(--team-id "$TEAM_ID")
ARCH_ARGS=()
[[ -n "$ARCH" ]] && ARCH_ARGS+=(--arch "$ARCH")
if [[ "$WIDGET" == 1 ]]; then
    "$ROOT/apple/RomailWidget/build.sh" appex --out "$APP/Contents/PlugIns" \
        --bundle-id "$BUNDLE_ID.widget" --version "$VERSION" --build "$BUILD" \
        ${SIGN_ARGS[@]+"${SIGN_ARGS[@]}"} ${ARCH_ARGS[@]+"${ARCH_ARGS[@]}"}
    BRIDGE_SIGN=()
    [[ "$SIGN" != "-" ]] && BRIDGE_SIGN+=(--sign "$SIGN")
    "$ROOT/apple/RomailWidget/build.sh" bridge --out "$APP/Contents/Frameworks" \
        ${BRIDGE_SIGN[@]+"${BRIDGE_SIGN[@]}"} ${ARCH_ARGS[@]+"${ARCH_ARGS[@]}"}
else
    rmdir "$APP/Contents/PlugIns" "$APP/Contents/Frameworks"
fi

# ---- 5. sign: nested code first, the app last, never --deep ------------------------
if [[ "$SIGN" == "-" ]]; then
    codesign --force --sign - --identifier "$BUNDLE_ID.mcp-bridge" "$APP/Contents/MacOS/romail-mcp"
    codesign --force --sign - --identifier "$BUNDLE_ID" "$APP"
else
    codesign --force --options runtime --timestamp --sign "$SIGN" \
        --identifier "$BUNDLE_ID.mcp-bridge" "$APP/Contents/MacOS/romail-mcp"
    ENTITLEMENTS=()
    if [[ -n "$TEAM_ID" ]]; then
        cat > "$WORK/app.entitlements" <<ENT_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.application-groups</key>
    <array><string>$TEAM_ID.$BUNDLE_ID</string></array>
</dict>
</plist>
ENT_END
        ENTITLEMENTS=(--entitlements "$WORK/app.entitlements")
    fi
    codesign --force --options runtime --timestamp --sign "$SIGN" \
        ${ENTITLEMENTS[@]+"${ENTITLEMENTS[@]}"} "$APP"
fi

# ---- 6. verify ---------------------------------------------------------------------
codesign --verify --strict "$APP"
if [[ "$WIDGET" == 1 ]]; then
    if ! codesign -d --entitlements - "$APP/Contents/PlugIns/RomailWidget.appex" 2>/dev/null \
        | grep -q "com.apple.security.app-sandbox"; then
        echo "bundle.sh: the widget extension lost its sandbox entitlement" >&2
        exit 1
    fi
fi

# ---- 7. optional registration ------------------------------------------------------
if [[ "$REGISTER" == 1 ]]; then
    LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
    "$LSREGISTER" -f -R "$APP"
    [[ "$WIDGET" == 1 ]] && pluginkit -m -A -D -v -i "$BUNDLE_ID.widget" || true
fi

echo "built $APP ($VERSION build $BUILD, signed with ${SIGN/#-/ad-hoc})"
du -sh "$APP" | awk '{print "size: " $1}'
