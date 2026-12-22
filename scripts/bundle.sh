#!/bin/bash
# Build RumoMail.app.
#
#   scripts/bundle.sh [--out <dir>] [--version <x.y.z>] [--build <n>]
#                     [--team-id <TEAMID>] [--sign <identity>]
#                     [--arch <arm64|x86_64>] [--no-widget] [--skip-build]
#                     [--no-layered-icon]
#                     [--no-timestamp] [--register]
#                     [--no-roder] [--no-sparkle] [--feed-url <url>] [--ed-public-key <base64>]
#
# Produces <dir>/RumoMail.app (default dir: dist/) containing
#   Contents/MacOS/rumomail            the app
#   Contents/MacOS/rumomail-mcp        stdio bridge for MCP clients
#   Contents/MacOS/rumomail-clipboard-watchdog   clears a copied one-time code
#                                    if the app dies (see PLATFORM.md)
#   Contents/Helpers/roder           the pinned Roder release for the AI
#                                    features (scripts/roder/fetch-roder.sh),
#                                    with Roder's own signature; arm64 only,
#                                    skipped with --no-roder
#   Contents/PlugIns/RumoMailWidget.appex        the WidgetKit extension
#   Contents/Frameworks/libRumoMailWidgetBridge.dylib   widget reload bridge
#   Contents/Frameworks/Sparkle.framework      the updater (vendor/sparkle,
#                                    Sparkle 2; see docs/RELEASE.md). Info.plist
#                                    gets SUFeedURL (default: the appcast on the
#                                    repository's main branch, or --feed-url) and
#                                    SUPublicEDKey (scripts/appcast/ed25519-public-key
#                                    or --ed-public-key; public key only). Skip
#                                    with --no-sparkle
#   Contents/Resources/RumoMail.icns   assets/app-icon/AppIcon.icns, or built from
#                                    assets/app-icon/AppIcon-1024.png, or (if
#                                    neither exists) a placeholder drawn here
#   Contents/Resources/Assets.car    the layered icon (assets/app-icon/RumoMail.icon)
#                                    compiled by actool, for the dark and tinted
#                                    appearances; skipped with --no-layered-icon
#                                    or without Xcode
#
# Signing: ad-hoc ("-") by default. Notifications, the notch popup, the
# clipboard and the rumomail:// scheme work with an ad-hoc signature; the
# widget then reads its snapshot through a sandbox exception for one file.
# With --team-id and --sign "Developer ID Application: ... (<TEAMID>)" the
# app and the widget share the App Group <TEAMID>.com.rumomail.app instead,
# everything is signed with the hardened runtime and a secure timestamp
# (--no-timestamp for offline builds), and macOS keeps the notification and
# Keychain decisions across rebuilds. Local use only: this script does not
# notarise. See crates/rumomail-platform/PLATFORM.md for what was verified.
#
# The app is signed last and never with --deep: --deep would re-sign the
# widget extension without its sandbox, and WidgetKit would ignore it.
#
# --register tells LaunchServices about the bundle so the widget shows up
# in the gallery without moving the app to /Applications. Undo with
#   lsregister -u <dir>/RumoMail.app
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BUNDLE_ID="com.rumomail.app"
OUT="$ROOT/dist"
VERSION="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
BUILD="1"
TEAM_ID=""
SIGN="-"
ARCH=""
WIDGET=1
LAYERED_ICON=1
CARGO_BUILD=1
REGISTER=0
TIMESTAMP="--timestamp"
RODER=1
SPARKLE=1
FEED_URL=""
ED_PUBLIC_KEY=""
# shellcheck source=appcast/sparkle.sh
source "$ROOT/scripts/appcast/sparkle.sh"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out) OUT="$2"; shift 2 ;;
        --version) VERSION="$2"; shift 2 ;;
        --build) BUILD="$2"; shift 2 ;;
        --team-id) TEAM_ID="$2"; shift 2 ;;
        --sign) SIGN="$2"; shift 2 ;;
        --arch) ARCH="$2"; shift 2 ;;
        --no-widget) WIDGET=0; shift ;;
        --no-layered-icon) LAYERED_ICON=0; shift ;;
        --skip-build) CARGO_BUILD=0; shift ;;
        --no-timestamp) TIMESTAMP="--timestamp=none"; shift ;;
        --register) REGISTER=1; shift ;;
        --no-roder) RODER=0; shift ;;
        --no-sparkle) SPARKLE=0; shift ;;
        --feed-url) FEED_URL="$2"; shift 2 ;;
        --ed-public-key) ED_PUBLIC_KEY="$2"; shift 2 ;;
        -h|--help) awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"; exit 0 ;;
        *) echo "bundle.sh: unknown argument $1" >&2; exit 2 ;;
    esac
done
if [[ -n "$TEAM_ID" && "$SIGN" == "-" ]]; then
    echo "bundle.sh: --team-id needs --sign <identity of that team>" >&2
    exit 2
fi

# ---- 1. binaries ------------------------------------------------------------
TARGET_DIR="$ROOT/target/release"
CARGO_ARGS=(build --release -p rumomail-app -p rumomail-mcp -p rumomail-platform --bins)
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
for binary in rumomail rumomail-mcp rumomail-clipboard-watchdog; do
    [[ -x "$TARGET_DIR/$binary" ]] || { echo "bundle.sh: $TARGET_DIR/$binary is missing" >&2; exit 1; }
done

APP="$OUT/RumoMail.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources" "$APP/Contents/PlugIns" "$APP/Contents/Frameworks"
cp "$TARGET_DIR/rumomail" "$APP/Contents/MacOS/rumomail"
cp "$TARGET_DIR/rumomail-mcp" "$APP/Contents/MacOS/rumomail-mcp"
cp "$TARGET_DIR/rumomail-clipboard-watchdog" "$APP/Contents/MacOS/rumomail-clipboard-watchdog"
RODER_NOTE="no Roder"
if [[ "$RODER" == 1 ]]; then
    if [[ "${ARCH:-$(uname -m)}" == arm64 ]]; then
        mkdir -p "$APP/Contents/Helpers"
        RODER_NOTE="$("$ROOT/scripts/roder/fetch-roder.sh" "$APP/Contents/Helpers/roder")"
    else
        echo "bundle.sh: Roder has no Intel Mac build; the bundle has none" >&2
    fi
fi

# ---- 2. icon and bundled assets -----------------------------------------------------
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
ICON_DIR="$ROOT/assets/app-icon"
if [[ -f "$ICON_DIR/AppIcon.icns" ]]; then
    cp "$ICON_DIR/AppIcon.icns" "$APP/Contents/Resources/RumoMail.icns"
    ICON_SOURCE="assets/app-icon/AppIcon.icns"
else
    if [[ -f "$ICON_DIR/AppIcon-1024.png" ]]; then
        cp "$ICON_DIR/AppIcon-1024.png" "$WORK/icon.png"
        ICON_SOURCE="assets/app-icon/AppIcon-1024.png"
    else
        python3 "$ROOT/scripts/make-icon.py" "$WORK/icon.png"
        ICON_SOURCE="placeholder"
    fi
    ICONSET="$WORK/RumoMail.iconset"
    mkdir -p "$ICONSET"
    for size in 16 32 128 256 512; do
        sips -s format png -z "$size" "$size" "$WORK/icon.png" --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
        double=$((size * 2))
        sips -s format png -z "$double" "$double" "$WORK/icon.png" --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
    done
    iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/RumoMail.icns"
fi
# The art the app shows is compiled into the binary (crates/rumomail-app/src/
# brand.rs embeds it), and the widget's placeholder is copied into the
# extension by its own build: nothing else of assets/ belongs in the bundle.

# The layered icon (assets/app-icon/RumoMail.icon), compiled into an asset
# catalog: with CFBundleIconName the system draws the icon itself and with
# it the dark and tinted appearances. RumoMail.icns stays as CFBundleIconFile
# for everything that does not read the catalog. Needs Xcode's actool.
ICON_NAME=""
if [[ "$LAYERED_ICON" == 1 && -d "$ICON_DIR/RumoMail.icon" ]] && xcrun --find actool >/dev/null 2>&1; then
    if TMPDIR="$WORK" "$ROOT/assets/scripts/compile-icon.sh" "$WORK/layered" RumoMail >/dev/null 2>"$WORK/actool.log" \
        && [[ -f "$WORK/layered/Assets.car" ]]; then
        cp "$WORK/layered/Assets.car" "$APP/Contents/Resources/Assets.car"
        ICON_NAME="RumoMail"
        ICON_SOURCE="$ICON_SOURCE + RumoMail.icon (dark, tinted)"
    else
        echo "bundle.sh: could not compile the layered icon; the bundle has the flat icon only" >&2
        sed 's/^/    /' "$WORK/actool.log" >&2 || true
    fi
fi

# ---- 3. Info.plist -----------------------------------------------------------------
PLIST="$APP/Contents/Info.plist"
cat > "$PLIST" <<PLIST_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleExecutable</key><string>rumomail</string>
    <key>CFBundleName</key><string>RumoMail</string>
    <key>CFBundleDisplayName</key><string>RumoMail</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$BUILD</string>
    <key>CFBundleIconFile</key><string>RumoMail</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.productivity</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
    <key>NSUserNotificationAlertStyle</key><string>alert</string>
    <key>CFBundleURLTypes</key>
    <array>
        <dict>
            <key>CFBundleURLName</key><string>$BUNDLE_ID</string>
            <!-- romail: the scheme of Romail 0.2.x, before the rename;
                 links saved since then keep opening RumoMail. -->
            <key>CFBundleURLSchemes</key><array><string>rumomail</string><string>romail</string></array>
        </dict>
        <dict>
            <!-- A3: lets the user pick RumoMail as the default mail app
                 (rumomail_platform::mail_handler); macOS never makes it the
                 default by itself. -->
            <key>CFBundleURLName</key><string>Email Address URL</string>
            <key>CFBundleURLSchemes</key><array><string>mailto</string></array>
        </dict>
    </array>
    <!-- Sender pictures from the Contacts card (rumomail-avatars); asked the
         first time a picture is looked up, and only while Settings >
         General > "Use pictures from Contacts" is on. -->
    <key>NSContactsUsageDescription</key>
    <string>RumoMail shows the pictures of people you know next to their mail.</string>
</dict>
</plist>
PLIST_END
if [[ -n "$TEAM_ID" ]]; then
    /usr/libexec/PlistBuddy -c "Add :RumoMailAppGroup string $TEAM_ID.$BUNDLE_ID" "$PLIST"
fi
if [[ -n "$ICON_NAME" ]]; then
    /usr/libexec/PlistBuddy -c "Add :CFBundleIconName string $ICON_NAME" "$PLIST"
fi
if [[ "$SPARKLE" == 1 ]]; then
    [[ -n "$FEED_URL" ]] || FEED_URL="$SPARKLE_DEFAULT_FEED"
    [[ -n "$ED_PUBLIC_KEY" ]] || ED_PUBLIC_KEY="$(sparkle_public_key)"
    if [[ -z "$ED_PUBLIC_KEY" ]]; then
        echo "bundle.sh: no EdDSA public key (scripts/appcast/ed25519-public-key); the updater will report itself unavailable" >&2
    fi
    sparkle_plist "$PLIST" "$FEED_URL" "$ED_PUBLIC_KEY"
fi
plutil -lint "$PLIST" >/dev/null

# ---- 4. widget extension and reload bridge -----------------------------------------
SIGN_ARGS=()
[[ "$SIGN" != "-" ]] && SIGN_ARGS+=(--sign "$SIGN")
[[ -n "$TEAM_ID" ]] && SIGN_ARGS+=(--team-id "$TEAM_ID")
ARCH_ARGS=()
[[ -n "$ARCH" ]] && ARCH_ARGS+=(--arch "$ARCH")
if [[ "$WIDGET" == 1 ]]; then
    "$ROOT/apple/RumoMailWidget/build.sh" appex --out "$APP/Contents/PlugIns" \
        --bundle-id "$BUNDLE_ID.widget" --version "$VERSION" --build "$BUILD" \
        ${SIGN_ARGS[@]+"${SIGN_ARGS[@]}"} ${ARCH_ARGS[@]+"${ARCH_ARGS[@]}"}
    BRIDGE_SIGN=()
    [[ "$SIGN" != "-" ]] && BRIDGE_SIGN+=(--sign "$SIGN")
    "$ROOT/apple/RumoMailWidget/build.sh" bridge --out "$APP/Contents/Frameworks" \
        ${BRIDGE_SIGN[@]+"${BRIDGE_SIGN[@]}"} ${ARCH_ARGS[@]+"${ARCH_ARGS[@]}"}
else
    rmdir "$APP/Contents/PlugIns"
fi
if [[ "$SPARKLE" == 1 ]]; then
    sparkle_embed "$APP"
fi
rmdir "$APP/Contents/Frameworks" 2>/dev/null || true

# ---- 5. sign: nested code first, the app last, never --deep ------------------------
# Sparkle's nested code (XPC services if any, Autoupdate, Updater.app, the
# framework) is signed inside out with the same identity, hardened runtime
# and timestamp, before the app (scripts/appcast/sparkle.sh).
if [[ "$SPARKLE" == 1 ]]; then
    sparkle_sign "$APP" "$SIGN" "$TIMESTAMP"
fi
if [[ "$SIGN" == "-" ]]; then
    codesign --force --sign - --identifier "$BUNDLE_ID.mcp-bridge" "$APP/Contents/MacOS/rumomail-mcp"
    codesign --force --sign - --identifier "$BUNDLE_ID.clipboard-watchdog" \
        "$APP/Contents/MacOS/rumomail-clipboard-watchdog"
    codesign --force --sign - --identifier "$BUNDLE_ID" "$APP"
else
    # Hardened runtime throughout. No runtime exceptions are needed: nothing
    # is JIT-compiled, no unsigned library is loaded (the widget bridge is
    # signed by the same team), and the helpers need no entitlement at all.
    codesign --force --options runtime $TIMESTAMP --sign "$SIGN" \
        --identifier "$BUNDLE_ID.mcp-bridge" "$APP/Contents/MacOS/rumomail-mcp"
    codesign --force --options runtime $TIMESTAMP --sign "$SIGN" \
        --identifier "$BUNDLE_ID.clipboard-watchdog" \
        "$APP/Contents/MacOS/rumomail-clipboard-watchdog"
    # The hardened runtime blocks Contacts unless the app asks for it.
    GROUPS_ENTRY=""
    if [[ -n "$TEAM_ID" ]]; then
        GROUPS_ENTRY="<key>com.apple.security.application-groups</key>
    <array><string>$TEAM_ID.$BUNDLE_ID</string></array>"
    fi
    cat > "$WORK/app.entitlements" <<ENT_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.personal-information.addressbook</key><true/>
    $GROUPS_ENTRY
</dict>
</plist>
ENT_END
    ENTITLEMENTS=(--entitlements "$WORK/app.entitlements")
    codesign --force --options runtime $TIMESTAMP --sign "$SIGN" \
        ${ENTITLEMENTS[@]+"${ENTITLEMENTS[@]}"} "$APP"
fi

# ---- 6. verify ---------------------------------------------------------------------
codesign --verify --strict "$APP"
for helper in rumomail-mcp rumomail-clipboard-watchdog; do
    codesign --verify --strict "$APP/Contents/MacOS/$helper"
done
if [[ -e "$APP/Contents/Helpers/roder" ]]; then
    codesign --verify --strict "$APP/Contents/Helpers/roder"
fi
if [[ "$SPARKLE" == 1 ]]; then
    sparkle_verify "$APP"
fi
if [[ "$WIDGET" == 1 ]]; then
    if ! codesign -d --entitlements - "$APP/Contents/PlugIns/RumoMailWidget.appex" 2>/dev/null \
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

SPARKLE_NOTE="no updater"
[[ "$SPARKLE" == 1 ]] && SPARKLE_NOTE="Sparkle $(cat "$SPARKLE_VENDOR/VERSION"), feed $FEED_URL"
echo "built $APP ($VERSION build $BUILD, signed with ${SIGN/#-/ad-hoc}, icon: $ICON_SOURCE, $RODER_NOTE, $SPARKLE_NOTE)"
du -sh "$APP" | awk '{print "size: " $1}'
