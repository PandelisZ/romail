#!/bin/bash
# Command-line build of the RumoMail WidgetKit extension (no Xcode project).
#
#   build.sh appex   --out <dir> [--bundle-id <id>] [--team-id <TEAMID>]
#                    [--sign <identity>] [--version <x.y.z>] [--build <n>]
#                    [--arch <arm64|x86_64|universal>] [--debug]
#       Builds <dir>/RumoMailWidget.appex, signed and sandboxed.
#
#   build.sh bridge  --out <dir> [--sign <identity>] [--arch ...]
#       Builds <dir>/libRumoMailWidgetBridge.dylib (WidgetCenter reload bridge
#       that the Rust app loads from Contents/Frameworks).
#
#   build.sh preview [snapshot.json] [out-dir]
#       Renders the widget's views to PNG files (no WidgetKit involved).
#
# Signing:
#   * default identity is "-" (ad-hoc). The extension then reads the snapshot
#     from ~/Library/Application Support/Romail/widget-snapshot.json through
#     a read-only sandbox exception for exactly that file.
#   * with --team-id (and --sign "Developer ID Application: … (<TEAMID>)") the
#     extension gets the App Group <TEAMID>.com.rumomail.app instead, and
#     records it in its Info.plist under RumoMailAppGroup. The app must be
#     signed with the same group entitlement and carry the same Info.plist
#     key (see crates/rumomail-platform/PLATFORM.md).
#
# The extension's bundle id must be the app's bundle id plus a suffix
# (com.rumomail.app -> com.rumomail.app.widget), and its version numbers
# should equal the app's.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
BRIDGE_SRC="$HERE/../RumoMailWidgetBridge/Bridge.swift"
WIDGET_ASSETS="$HERE/../../assets/widget"
MIN_MACOS="13.0"
SDK="$(xcrun --sdk macosx --show-sdk-path)"

COMMAND="${1:-}"
[[ -n "$COMMAND" ]] && shift

OUT=""
BUNDLE_ID="com.rumomail.app.widget"
APP_GROUP_BASE="com.rumomail.app"
TEAM_ID=""
SIGN="-"
VERSION="0.1.0"
BUILD="1"
ARCH="$(uname -m)"
OPT="-O"
POSITIONAL=()
while [[ $# -gt 0 ]]; do
    case "$1" in
        --out) OUT="$2"; shift 2 ;;
        --bundle-id) BUNDLE_ID="$2"; shift 2 ;;
        --team-id) TEAM_ID="$2"; shift 2 ;;
        --sign) SIGN="$2"; shift 2 ;;
        --version) VERSION="$2"; shift 2 ;;
        --build) BUILD="$2"; shift 2 ;;
        --arch) ARCH="$2"; shift 2 ;;
        --debug) OPT="-Onone"; shift ;;
        *) POSITIONAL+=("$1"); shift ;;
    esac
done

if [[ -n "$TEAM_ID" && ! "$TEAM_ID" =~ ^[A-Z0-9]{10}$ ]]; then
    echo "error: --team-id must be a 10-character Apple team id" >&2
    exit 2
fi

archs() {
    if [[ "$ARCH" == "universal" ]]; then echo "arm64 x86_64"; else echo "$ARCH"; fi
}

# compile <output> <extra swiftc args...> -- <sources...>
compile() {
    local output="$1"; shift
    local tmp; tmp="$(mktemp -d)"
    local slices=()
    for arch in $(archs); do
        xcrun swiftc $OPT -sdk "$SDK" -target "$arch-apple-macos$MIN_MACOS" \
            -swift-version 5 "$@" -o "$tmp/$arch"
        slices+=("$tmp/$arch")
    done
    if [[ ${#slices[@]} -gt 1 ]]; then
        lipo -create "${slices[@]}" -output "$output"
    else
        mv "${slices[0]}" "$output"
    fi
    rm -rf "$tmp"
}

case "$COMMAND" in
appex)
    [[ -n "$OUT" ]] || { echo "error: --out <dir> is required" >&2; exit 2; }
    APPEX="$OUT/RumoMailWidget.appex"
    rm -rf "$APPEX"
    mkdir -p "$APPEX/Contents/MacOS"

    # App extensions start in NSExtensionMain, not in main().
    compile "$APPEX/Contents/MacOS/RumoMailWidget" \
        -parse-as-library -application-extension -module-name RumoMailWidget \
        -Xlinker -e -Xlinker _NSExtensionMain \
        "$HERE"/Sources/*.swift

    # The placeholder picture of the message states (Views.swift,
    # `placeholderImage`): light and dark, 1x and 2x.
    if compgen -G "$WIDGET_ASSETS/widget-placeholder*.png" > /dev/null; then
        mkdir -p "$APPEX/Contents/Resources"
        cp "$WIDGET_ASSETS"/widget-placeholder*.png "$APPEX/Contents/Resources/"
    else
        echo "build.sh: no placeholder picture in $WIDGET_ASSETS; the widget draws a glyph" >&2
    fi

    GROUP_KEY=""
    if [[ -n "$TEAM_ID" ]]; then
        GROUP_KEY="    <key>RumoMailAppGroup</key><string>$TEAM_ID.$APP_GROUP_BASE</string>"
    fi
    cat > "$APPEX/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>en</string>
    <key>CFBundleDisplayName</key><string>RumoMail</string>
    <key>CFBundleExecutable</key><string>RumoMailWidget</string>
    <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleName</key><string>RumoMailWidget</string>
    <key>CFBundlePackageType</key><string>XPC!</string>
    <key>CFBundleShortVersionString</key><string>$VERSION</string>
    <key>CFBundleVersion</key><string>$BUILD</string>
    <key>CFBundleSupportedPlatforms</key><array><string>MacOSX</string></array>
    <key>LSMinimumSystemVersion</key><string>$MIN_MACOS</string>
$GROUP_KEY
    <key>NSExtension</key>
    <dict>
        <key>NSExtensionPointIdentifier</key><string>com.apple.widgetkit-extension</string>
    </dict>
</dict>
</plist>
PLIST
    plutil -lint "$APPEX/Contents/Info.plist" > /dev/null

    # WidgetKit refuses extensions that are not sandboxed.
    ENTITLEMENTS="$(mktemp -t rumomail-widget-entitlements).plist"
    if [[ -n "$TEAM_ID" ]]; then
        ACCESS="    <key>com.apple.security.application-groups</key>
    <array><string>$TEAM_ID.$APP_GROUP_BASE</string></array>"
    else
        # No team, no App Group: read exactly one file in the user's home.
        ACCESS="    <key>com.apple.security.temporary-exception.files.home-relative-path.read-only</key>
    <array><string>/Library/Application Support/Romail/widget-snapshot.json</string></array>"
    fi
    cat > "$ENTITLEMENTS" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.app-sandbox</key><true/>
$ACCESS
</dict>
</plist>
PLIST
    plutil -lint "$ENTITLEMENTS" > /dev/null

    SIGN_ARGS=(--force --sign "$SIGN" --identifier "$BUNDLE_ID" --entitlements "$ENTITLEMENTS")
    # The hardened runtime is required for notarisation; harmless otherwise.
    [[ "$SIGN" != "-" ]] && SIGN_ARGS+=(--options runtime --timestamp)
    codesign "${SIGN_ARGS[@]}" "$APPEX"
    codesign --verify --strict "$APPEX"
    rm -f "$ENTITLEMENTS"
    echo "$APPEX"
    ;;

bridge)
    [[ -n "$OUT" ]] || { echo "error: --out <dir> is required" >&2; exit 2; }
    mkdir -p "$OUT"
    DYLIB="$OUT/libRumoMailWidgetBridge.dylib"
    compile "$DYLIB" \
        -parse-as-library -emit-library -module-name RumoMailWidgetBridge \
        -Xlinker -install_name -Xlinker "@rpath/libRumoMailWidgetBridge.dylib" \
        "$BRIDGE_SRC"
    SIGN_ARGS=(--force --sign "$SIGN")
    [[ "$SIGN" != "-" ]] && SIGN_ARGS+=(--options runtime --timestamp)
    codesign "${SIGN_ARGS[@]}" "$DYLIB"
    echo "$DYLIB"
    ;;

preview)
    TMP="$(mktemp -d)"
    xcrun swiftc -Onone -sdk "$SDK" -target "$(uname -m)-apple-macos$MIN_MACOS" \
        -swift-version 5 -module-name RumoMailWidgetPreview \
        "$HERE/Sources/Snapshot.swift" "$HERE/Sources/Views.swift" "$HERE/Preview/main.swift" \
        -o "$TMP/preview"
    RUMOMAIL_WIDGET_ASSETS="$WIDGET_ASSETS" "$TMP/preview" ${POSITIONAL[@]+"${POSITIONAL[@]}"}
    rm -rf "$TMP"
    ;;

*)
    sed -n '2,32p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
    ;;
esac
