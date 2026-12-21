#!/bin/bash
# End-to-end check of the update from Romail 0.2.x to RumoMail through
# Sparkle, against an appcast on 127.0.0.1.
#
#   scripts/appcast/verify-rename-update.sh --old-harness <binary>
#                                           [--sign <identity>] [--keep]
#                                           [--skip-build]
#
# The rename changes both things Sparkle uses to find the update inside the
# archive: the bundle's file name (Romail.app -> RumoMail.app) and its
# identifier (sh.roder.romail -> com.rumomail.app). This script installs an
# old-style bundle and updates it, like verify-local-update.sh, with the
# updater harness (crates/rumomail-platform/examples/updater_harness.rs):
#
#   old   Romail.app, CFBundleName Romail, id sh.roder.romail.updaterharness,
#         executable romail-updater-harness: the harness built from the
#         Romail 0.2 tree (--old-harness, e.g. from origin/main before the
#         rename), version 0.2.9-test
#   new   CFBundleName RumoMail, id com.rumomail.app.updaterharness,
#         executable rumomail-updater-harness: the harness of this tree,
#         version 0.3.0-test (and 0.3.1-test for scenario 3)
#
# Both identifiers get the harness suffix so that nothing here ever reads or
# writes the real apps' preferences, data or Keychain items; what matters to
# Sparkle (old name != new name, old id != new id) is the same as for the
# real bundles. Signing is the same as scripts/bundle.sh's (Developer ID
# from the login Keychain when there is one, else ad hoc).
#
# Scenarios:
#   1. archive with RumoMail.app inside. Expect: Sparkle cannot find the
#      update in it ("Searched ... for Romail.(app) or bundle identifier
#      sh.roder...."), nothing installed.
#   2. archive with the new bundle stored as Romail.app (what release.sh
#      ships). Expect: found by name, validated (EdDSA, and the team-based
#      code-signing check accepts the new identifier), installed in place of
#      Romail.app, relaunched; the new app then renames itself to
#      RumoMail.app and relaunches from there.
#   3. the next update, RumoMail -> RumoMail, same archive layout (Romail.app
#      inside). Expect: found by bundle identifier, installed at
#      RumoMail.app.
#   4. like 2, but RumoMail.app already exists in the folder. Expect: the
#      update installs at Romail.app and the app stays there.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# shellcheck source=sparkle.sh
source "$ROOT/scripts/appcast/sparkle.sh"

OLD_ID="sh.roder.romail.updaterharness"
NEW_ID="com.rumomail.app.updaterharness"
OLD_EXE="romail-updater-harness"
NEW_EXE="rumomail-updater-harness"
SIGN=""
KEEP=0
BUILD_HARNESS=1
OLD_HARNESS=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --old-harness) OLD_HARNESS="$2"; shift 2 ;;
        --sign) SIGN="$2"; shift 2 ;;
        --keep) KEEP=1; shift ;;
        --skip-build) BUILD_HARNESS=0; shift ;;
        -h|--help) awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"; exit 0 ;;
        *) echo "verify-rename-update: unknown argument $1" >&2; exit 2 ;;
    esac
done
[[ -x "$OLD_HARNESS" ]] || { echo "verify-rename-update: --old-harness <binary built from the Romail 0.2 tree> is required" >&2; exit 2; }
if [[ -z "$SIGN" ]]; then
    SIGN="$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/.*"\(Developer ID Application: .*\)"/\1/p' | head -1)"
    [[ -n "$SIGN" ]] || SIGN="-"
fi

# Physical path: a relaunched app reports its bundle with /private/var/...
WORK="$(cd "$(mktemp -d "${TMPDIR:-/tmp}/rumomail-rename-test.XXXXXX")" && pwd -P)"
SERVER_PID=""
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
cleanup() {
    local status=$?
    [[ -n "$SERVER_PID" ]] && kill "$SERVER_PID" 2>/dev/null || true
    pkill -f "$WORK/.*/(${OLD_EXE}|${NEW_EXE})" 2>/dev/null || true
    for id in "$OLD_ID" "$NEW_ID"; do
        defaults delete "$id" >/dev/null 2>&1 || true
        rm -rf "$HOME/Library/Caches/$id" "$HOME/Library/HTTPStorages/$id" \
            "$HOME/Library/HTTPStorages/$id.binarycookies" \
            "$HOME/Library/Saved Application State/$id.savedState" \
            "$HOME/Library/Preferences/$id.plist"
    done
    if [[ "$KEEP" == 0 ]]; then
        find "$WORK" -name "*.app" -maxdepth 4 -exec "$LSREGISTER" -u {} \; 2>/dev/null || true
        rm -rf "$WORK"
    else
        echo "kept $WORK"
    fi
    exit $status
}
trap cleanup EXIT INT TERM

if [[ "$BUILD_HARNESS" == 1 ]]; then
    (cd "$ROOT" && cargo build --release -p rumomail-platform --example updater_harness)
fi
NEW_HARNESS="$ROOT/target/release/examples/updater_harness"
[[ -x "$NEW_HARNESS" ]] || { echo "verify-rename-update: $NEW_HARNESS is missing" >&2; exit 1; }

# ---- throwaway EdDSA key (as verify-local-update.sh) ------------------------------
KEYDIR="$WORK/key"
mkdir -p "$KEYDIR"
chmod 700 "$KEYDIR"
OPENSSL=""
for candidate in /opt/homebrew/bin/openssl /usr/local/bin/openssl openssl; do
    if command -v "$candidate" >/dev/null 2>&1 \
        && "$candidate" genpkey -algorithm ed25519 -outform DER -out "$KEYDIR/k.der" >/dev/null 2>&1; then
        OPENSSL="$candidate"
        break
    fi
done
[[ -n "$OPENSSL" ]] || { echo "verify-rename-update: needs an openssl with Ed25519 (brew install openssl)" >&2; exit 1; }
tail -c 32 "$KEYDIR/k.der" | base64 > "$KEYDIR/private.key"
TEST_PUBLIC_KEY="$("$OPENSSL" pkey -inform DER -in "$KEYDIR/k.der" -pubout -outform DER | tail -c 32 | base64)"
rm -f "$KEYDIR/k.der"

# ---- server ------------------------------------------------------------------------
SERVE="$WORK/serve"
mkdir -p "$SERVE"
PORT="$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()')"
FEED="http://127.0.0.1:$PORT/appcast.xml"
python3 -I -m http.server "$PORT" --bind 127.0.0.1 --directory "$SERVE" >"$WORK/server.log" 2>&1 &
SERVER_PID=$!

LOG="$WORK/harness.log"
# <dir> <file name> <CFBundleName> <id> <exe> <binary> <version> <build> <mode>
make_bundle() {
    local dir="$1" file="$2" name="$3" id="$4" exe="$5" binary="$6" version="$7" build="$8" mode="$9"
    local app="$dir/$file"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Frameworks"
    cp "$binary" "$app/Contents/MacOS/$exe"
    # Both spellings of the harness keys: the Romail 0.2 harness reads
    # Romail*, this tree's reads RumoMail*.
    cat > "$app/Contents/Info.plist" <<PLIST_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>$id</string>
    <key>CFBundleExecutable</key><string>$exe</string>
    <key>CFBundleName</key><string>$name</string>
    <key>CFBundleDisplayName</key><string>$name</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$build</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>LSUIElement</key><true/>
    <key>NSPrincipalClass</key><string>NSApplication</string>
    <key>RomailUpdaterHarnessLog</key><string>$LOG</string>
    <key>RomailUpdaterHarnessMode</key><string>$mode</string>
    <key>RomailUpdaterHarnessTimeout</key><string>90</string>
    <key>RumoMailUpdaterHarnessLog</key><string>$LOG</string>
    <key>RumoMailUpdaterHarnessMode</key><string>$mode</string>
    <key>RumoMailUpdaterHarnessTimeout</key><string>90</string>
</dict>
</plist>
PLIST_END
    sparkle_plist "$app/Contents/Info.plist" "$SPARKLE_DEFAULT_FEED" "$TEST_PUBLIC_KEY" false
    sparkle_embed "$app"
    local ts="--timestamp=none"
    sparkle_sign "$app" "$SIGN" "$ts"
    if [[ "$SIGN" == "-" ]]; then
        codesign --force --sign - --identifier "$id" "$app"
    else
        codesign --force --options runtime "$ts" --sign "$SIGN" --identifier "$id" "$app"
    fi
    codesign --verify --strict "$app"
    sparkle_verify "$app"
}

# <zip> <dir> <file name>
zip_bundle() {
    (cd "$2" && ditto -c -k --sequesterRsrc --keepParent "$3" "$1")
}

# <zip> <version> <build>
publish() {
    local zip="$1" version="$2" build="$3"
    rm -f "$SERVE"/*
    local name
    name="$(basename "$zip")"
    cp "$zip" "$SERVE/$name"
    local signature length
    signature="$("$SPARKLE_VENDOR/bin/sign_update" --ed-key-file "$KEYDIR/private.key" -p "$zip")"
    length="$(stat -f %z "$zip")"
    python3 -I "$ROOT/scripts/appcast/appcast.py" --appcast "$SERVE/appcast.xml" \
        --version "$version" --build "$build" --url "http://127.0.0.1:$PORT/$name" \
        --length "$length" --signature "$signature"
}

INSTALL="$WORK/Applications"
reset_install() {
    pkill -f "$WORK/.*/(${OLD_EXE}|${NEW_EXE})" 2>/dev/null || true
    for id in "$OLD_ID" "$NEW_ID"; do
        defaults delete "$id" >/dev/null 2>&1 || true
        rm -rf "$HOME/Library/Caches/$id"
    done
    find "$INSTALL" -name "*.app" -maxdepth 1 -exec "$LSREGISTER" -u {} \; 2>/dev/null || true
    rm -rf "$INSTALL"
    mkdir -p "$INSTALL"
    : > "$LOG"
}

plist_of() { # <app> <key>
    /usr/libexec/PlistBuddy -c "Print :$2" "$1/Contents/Info.plist" 2>/dev/null
}

wait_for() { # <pattern> <seconds>
    local i
    for ((i = 0; i < $2 * 5; i++)); do
        grep -q "$1" "$LOG" 2>/dev/null && return 0
        sleep 0.2
    done
    return 1
}

run_app() { # <app> <exe>
    ROMAIL_UPDATE_FEED_URL="$FEED" RUMOMAIL_UPDATE_FEED_URL="$FEED" "$1/Contents/MacOS/$2" \
        >>"$WORK/harness.stdout" 2>&1 &
}

FAILURES=0
check() { # <description> <command...>
    local what="$1"; shift
    if "$@"; then echo "  ok   $what"; else echo "  FAIL $what"; FAILURES=$((FAILURES + 1)); fi
}

echo "signing identity: ${SIGN/#-/ad hoc}; feed $FEED; Sparkle $(cat "$SPARKLE_VENDOR/VERSION")"

# ---- bundles -----------------------------------------------------------------------
OLD="$WORK/build-old"
make_bundle "$OLD" "Romail.app" "Romail" "$OLD_ID" "$OLD_EXE" "$OLD_HARNESS" "0.2.9-test" 209 update
# The new app as RumoMail.app (scenario 1) and as Romail.app (2, 4).
NEW_PLAIN="$WORK/build-new-plain"
make_bundle "$NEW_PLAIN" "RumoMail.app" "RumoMail" "$NEW_ID" "$NEW_EXE" "$NEW_HARNESS" "0.3.0-test" 300 report
NEW_COMPAT="$WORK/build-new-compat"
make_bundle "$NEW_COMPAT" "Romail.app" "RumoMail" "$NEW_ID" "$NEW_EXE" "$NEW_HARNESS" "0.3.0-test" 300 report
# Scenario 3: an installed RumoMail 0.3.0 that updates, to 0.3.1.
NEW_INSTALLED="$WORK/build-new-installed"
make_bundle "$NEW_INSTALLED" "RumoMail.app" "RumoMail" "$NEW_ID" "$NEW_EXE" "$NEW_HARNESS" "0.3.0-test" 300 update
NEXT_COMPAT="$WORK/build-next-compat"
make_bundle "$NEXT_COMPAT" "Romail.app" "RumoMail" "$NEW_ID" "$NEW_EXE" "$NEW_HARNESS" "0.3.1-test" 301 report

zip_bundle "$WORK/RumoMail-0.3.0-test-plain.zip" "$NEW_PLAIN" "RumoMail.app"
zip_bundle "$WORK/RumoMail-0.3.0-test.zip" "$NEW_COMPAT" "Romail.app"
zip_bundle "$WORK/RumoMail-0.3.1-test.zip" "$NEXT_COMPAT" "Romail.app"
echo "archive layout shipped by release.sh:"
unzip -l "$WORK/RumoMail-0.3.0-test.zip" | awk 'NR > 3 && $4 ~ /Info.plist$|MacOS\/[^\/]+$/ { print "    " $4 }'

# ---- 1. RumoMail.app inside the archive ------------------------------------------
echo "scenario 1: Romail 0.2 -> archive with RumoMail.app inside"
reset_install
cp -R "$OLD/Romail.app" "$INSTALL/"
publish "$WORK/RumoMail-0.3.0-test-plain.zip" "0.3.0-test" 300
run_app "$INSTALL/Romail.app" "$OLD_EXE"
check "the old app reports a failure" wait_for "^failed message=" 100
check "nothing was installed" test "$(plist_of "$INSTALL/Romail.app" CFBundleShortVersionString)" = "0.2.9-test"
check "no RumoMail.app appeared" test ! -e "$INSTALL/RumoMail.app"
sed 's/^/    | /' "$LOG"
SCENARIO1_LOG="$(log show --last 3m --style compact --predicate 'process == "Autoupdate" OR process == "Installer Progress" OR process == "Updater"' 2>/dev/null | grep -i 'Searched' | tail -1 || true)"
[[ -n "$SCENARIO1_LOG" ]] && echo "    | unified log: $SCENARIO1_LOG"

# ---- 2. the shipped layout: Romail.app inside ------------------------------------
echo "scenario 2: Romail 0.2 -> archive with the new app stored as Romail.app"
reset_install
cp -R "$OLD/Romail.app" "$INSTALL/"
publish "$WORK/RumoMail-0.3.0-test.zip" "0.3.0-test" 300
run_app "$INSTALL/Romail.app" "$OLD_EXE"
check "the update was found and downloaded" wait_for '"state":"ready_to_install","version":"0.3.0-test"' 100
check "prepare_to_install ran" wait_for "^prepare_to_install" 30
check "RumoMail launched from the old path first" wait_for "launched version=0.3.0-test .*bundle=$INSTALL/Romail.app id=$NEW_ID" 120
check "it renamed itself" wait_for "^renamed from=$INSTALL/Romail.app to=$INSTALL/RumoMail.app relaunch_ok=true" 30
check "and relaunched from RumoMail.app" wait_for "launched version=0.3.0-test .*bundle=$INSTALL/RumoMail.app id=$NEW_ID" 60
check "Romail.app is gone" test ! -e "$INSTALL/Romail.app"
check "RumoMail.app is the new bundle" test "$(plist_of "$INSTALL/RumoMail.app" CFBundleIdentifier)" = "$NEW_ID"
check "RumoMail.app still verifies" codesign --verify --strict "$INSTALL/RumoMail.app"
check "the server served the archive" grep -q "GET /RumoMail-0.3.0-test.zip" "$WORK/server.log"
sed 's/^/    | /' "$LOG"

# ---- 3. the next update, RumoMail -> RumoMail ------------------------------------
echo "scenario 3: RumoMail 0.3.0 at RumoMail.app -> archive with Romail.app inside"
reset_install
cp -R "$NEW_INSTALLED/RumoMail.app" "$INSTALL/"
publish "$WORK/RumoMail-0.3.1-test.zip" "0.3.1-test" 301
run_app "$INSTALL/RumoMail.app" "$NEW_EXE"
check "the update was found (by bundle identifier)" wait_for '"state":"ready_to_install","version":"0.3.1-test"' 100
check "relaunched into 0.3.1 at RumoMail.app" wait_for "launched version=0.3.1-test .*bundle=$INSTALL/RumoMail.app" 120
check "the installed bundle is 0.3.1" test "$(plist_of "$INSTALL/RumoMail.app" CFBundleShortVersionString)" = "0.3.1-test"
check "no Romail.app appeared" test ! -e "$INSTALL/Romail.app"
check "RumoMail.app still verifies" codesign --verify --strict "$INSTALL/RumoMail.app"
sed 's/^/    | /' "$LOG"

# ---- 4. RumoMail.app already taken ---------------------------------------------
echo "scenario 4: like 2, with a RumoMail.app already in the folder"
reset_install
cp -R "$OLD/Romail.app" "$INSTALL/"
mkdir -p "$INSTALL/RumoMail.app"
publish "$WORK/RumoMail-0.3.0-test.zip" "0.3.0-test" 300
run_app "$INSTALL/Romail.app" "$OLD_EXE"
check "RumoMail launched at Romail.app" wait_for "launched version=0.3.0-test .*bundle=$INSTALL/Romail.app" 120
check "and kept the name" wait_for "^rename-kept reason=" 30
check "Romail.app is the new bundle" test "$(plist_of "$INSTALL/Romail.app" CFBundleIdentifier)" = "$NEW_ID"
check "the other RumoMail.app was not touched" test -z "$(ls -A "$INSTALL/RumoMail.app")"
sed 's/^/    | /' "$LOG"

if [[ "$FAILURES" -gt 0 ]]; then
    echo "verify-rename-update: $FAILURES check(s) failed" >&2
    exit 1
fi
echo "verify-rename-update: all checks passed"
