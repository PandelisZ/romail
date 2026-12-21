# Sparkle steps shared by scripts/bundle.sh, scripts/release.sh and
# scripts/appcast/verify-local-update.sh. Source it; it defines functions
# only.
#
#   sparkle_embed <app>                      copy vendor/sparkle/Sparkle.framework
#                                            into <app>/Contents/Frameworks
#   sparkle_plist <plist> <feed-url> <public-key> [auto-check]
#                                            add SUFeedURL, SUPublicEDKey,
#                                            SUEnableAutomaticChecks (default
#                                            true), SUAutomaticallyUpdate=false,
#                                            SUAllowsAutomaticUpdates=true (so
#                                            the "download automatically"
#                                            setting works on its own, not
#                                            only with automatic checks on)
#   sparkle_sign <app> <identity> [<timestamp-flag>]
#                                            sign Sparkle's nested code inside
#                                            out: XPC services (if present),
#                                            Autoupdate, Updater.app, the
#                                            framework. Identity "-" = ad hoc
#                                            (no hardened runtime); anything
#                                            else gets --options runtime.
#   sparkle_verify <app>                     codesign --verify --strict every
#                                            piece and check they share the
#                                            app's team
#   sparkle_public_key                       the committed public key
#                                            (scripts/appcast/ed25519-public-key)
#
# Never --deep: each piece is signed on its own, the app last (by the
# caller).

SPARKLE_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SPARKLE_VENDOR="$SPARKLE_ROOT/vendor/sparkle"
SPARKLE_PUBLIC_KEY_FILE="$SPARKLE_ROOT/scripts/appcast/ed25519-public-key"
# Keychain account of the EdDSA private key (generate_keys --account).
# Kept from Romail 0.2.x on purpose: the release key already lives there.
SPARKLE_KEY_ACCOUNT="sh.roder.romail"
SPARKLE_DEFAULT_FEED="https://raw.githubusercontent.com/PandelisZ/rumomail/main/appcast.xml"

sparkle_public_key() {
    [[ -f "$SPARKLE_PUBLIC_KEY_FILE" ]] || return 0
    tr -d '[:space:]' < "$SPARKLE_PUBLIC_KEY_FILE"
}

sparkle_embed() {
    local app="$1"
    local fw="$SPARKLE_VENDOR/Sparkle.framework"
    if [[ ! -f "$fw/Versions/B/Sparkle" ]]; then
        echo "sparkle: $fw is missing (run scripts/appcast/fetch-sparkle.sh)" >&2
        return 1
    fi
    mkdir -p "$app/Contents/Frameworks"
    rm -rf "$app/Contents/Frameworks/Sparkle.framework"
    # -R keeps the framework's Versions/Current symlinks intact.
    cp -R "$fw" "$app/Contents/Frameworks/Sparkle.framework"
    # Sparkle's licence asks for its notice in redistributions.
    mkdir -p "$app/Contents/Resources/Licenses"
    cp "$SPARKLE_VENDOR/LICENSE" "$app/Contents/Resources/Licenses/Sparkle.txt"
}

sparkle_plist() {
    local plist="$1" feed="$2" key="$3" auto="${4:-true}"
    local buddy=/usr/libexec/PlistBuddy
    "$buddy" -c "Delete :SUFeedURL" "$plist" >/dev/null 2>&1 || true
    "$buddy" -c "Delete :SUPublicEDKey" "$plist" >/dev/null 2>&1 || true
    "$buddy" -c "Delete :SUEnableAutomaticChecks" "$plist" >/dev/null 2>&1 || true
    "$buddy" -c "Delete :SUAutomaticallyUpdate" "$plist" >/dev/null 2>&1 || true
    "$buddy" -c "Delete :SUAllowsAutomaticUpdates" "$plist" >/dev/null 2>&1 || true
    "$buddy" -c "Add :SUFeedURL string $feed" "$plist"
    if [[ -n "$key" ]]; then
        "$buddy" -c "Add :SUPublicEDKey string $key" "$plist"
    fi
    "$buddy" -c "Add :SUEnableAutomaticChecks bool $auto" "$plist"
    "$buddy" -c "Add :SUAutomaticallyUpdate bool false" "$plist"
    "$buddy" -c "Add :SUAllowsAutomaticUpdates bool true" "$plist"
}

sparkle_sign() {
    local app="$1" identity="$2" timestamp="${3:---timestamp}"
    local fw="$app/Contents/Frameworks/Sparkle.framework"
    local v="$fw/Versions/B"
    local args=(--force --sign "$identity")
    if [[ "$identity" != "-" ]]; then
        args+=(--options runtime "$timestamp")
    fi
    # Sparkle's documented order: XPC services, Autoupdate, Updater.app,
    # then the framework itself. Identifiers and entitlements are kept.
    if [[ -d "$v/XPCServices/Installer.xpc" ]]; then
        codesign "${args[@]}" "$v/XPCServices/Installer.xpc"
    fi
    if [[ -d "$v/XPCServices/Downloader.xpc" ]]; then
        codesign "${args[@]}" --preserve-metadata=entitlements "$v/XPCServices/Downloader.xpc"
    fi
    codesign "${args[@]}" --identifier org.sparkle-project.Sparkle.Autoupdate "$v/Autoupdate"
    codesign "${args[@]}" "$v/Updater.app"
    codesign "${args[@]}" "$fw"
}

sparkle_verify() {
    local app="$1"
    local fw="$app/Contents/Frameworks/Sparkle.framework"
    local app_team piece team
    app_team="$(codesign -dv "$app" 2>&1 | sed -n 's/^TeamIdentifier=//p')"
    for piece in "$fw/Versions/B/Autoupdate" "$fw/Versions/B/Updater.app" "$fw"; do
        codesign --verify --strict "$piece" || { echo "sparkle: $piece fails verification" >&2; return 1; }
        team="$(codesign -dv "$piece" 2>&1 | sed -n 's/^TeamIdentifier=//p')"
        if [[ "$team" != "$app_team" ]]; then
            echo "sparkle: $piece is signed by team '$team', the app by '$app_team'" >&2
            return 1
        fi
    done
}
