#!/bin/bash
# End-to-end check of the updater against an appcast on 127.0.0.1.
#
#   scripts/appcast/verify-local-update.sh [--sign <identity>] [--keep]
#                                          [--skip-build] [--interactive]
#
# Builds the updater harness (crates/rumomail-platform/examples/
# updater_harness.rs, which runs rumomail_platform::updater::SparkleUpdater
# inside a minimal AppKit app), bundles it twice with the vendored Sparkle
# signed exactly as scripts/bundle.sh signs RumoMail:
#
#   0.2.0-test (build 200)  installed into a scratch "Applications" folder
#   0.2.1-test (build 201)  zipped, EdDSA-signed, listed in an appcast
#
# serves the appcast and archive from 127.0.0.1 with python's http.server,
# and runs two scenarios:
#
#   1. tampered: the appcast offers an archive whose bytes do not match its
#      EdDSA signature. Expect: Sparkle rejects it, the harness reports
#      Failed ("signature is not valid"), 0.2.0-test stays installed and
#      nothing relaunches.
#   1b. foreign key: the genuine archive signed with a different EdDSA key
#      (an attacker's). Expect the same rejection.
#   2. genuine: the real archive. Expect: found, downloaded, verified,
#      prepare_to_install called, installed, and the app relaunched into
#      0.2.1-test (the relaunched process logs its version).
#
# The EdDSA key used here is a throwaway pair generated for the run (never
# the release key in the login Keychain). The harness has its own bundle
# identifier (com.rumomail.app.updaterharness): RumoMail's defaults, data and
# Keychain items are never touched, and the real app is never launched.
# Everything (server, processes, scratch folder, the harness's defaults and
# caches, its LaunchServices registration) is removed on exit unless
# --keep.
#
# --interactive runs scenario 2 through Sparkle's own "Check for Updates…"
# window instead (click "Install Update", then "Install and Relaunch").
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# shellcheck source=sparkle.sh
source "$ROOT/scripts/appcast/sparkle.sh"

HARNESS_ID="com.rumomail.app.updaterharness"
HARNESS_EXE="rumomail-updater-harness"
APP_NAME="RumoMailUpdaterHarness"
SIGN=""
KEEP=0
BUILD_HARNESS=1
INTERACTIVE=0
while [[ $# -gt 0 ]]; do
    case "$1" in
        --sign) SIGN="$2"; shift 2 ;;
        --keep) KEEP=1; shift ;;
        --skip-build) BUILD_HARNESS=0; shift ;;
        --interactive) INTERACTIVE=1; shift ;;
        -h|--help) awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"; exit 0 ;;
        *) echo "verify-local-update: unknown argument $1" >&2; exit 2 ;;
    esac
done
if [[ -z "$SIGN" ]]; then
    SIGN="$(security find-identity -v -p codesigning 2>/dev/null | sed -n 's/.*"\(Developer ID Application: .*\)"/\1/p' | head -1)"
    [[ -n "$SIGN" ]] || SIGN="-"
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/rumomail-update-test.XXXXXX")"
SERVER_PID=""
LSREGISTER=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
cleanup() {
    local status=$?
    [[ -n "$SERVER_PID" ]] && kill "$SERVER_PID" 2>/dev/null || true
    # Any harness process still running from the scratch folder.
    pkill -f "$WORK/.*/$HARNESS_EXE" 2>/dev/null || true
    defaults delete "$HARNESS_ID" >/dev/null 2>&1 || true
    rm -rf "$HOME/Library/Caches/$HARNESS_ID" "$HOME/Library/HTTPStorages/$HARNESS_ID" \
        "$HOME/Library/HTTPStorages/$HARNESS_ID.binarycookies" \
        "$HOME/Library/Saved Application State/$HARNESS_ID.savedState" \
        "$HOME/Library/Preferences/$HARNESS_ID.plist"
    if [[ "$KEEP" == 0 ]]; then
        find "$WORK" -name "$APP_NAME.app" -maxdepth 4 -exec "$LSREGISTER" -u {} \; 2>/dev/null || true
        rm -rf "$WORK"
    else
        echo "kept $WORK"
    fi
    exit $status
}
trap cleanup EXIT INT TERM

# ---- harness binary ----------------------------------------------------------------
if [[ "$BUILD_HARNESS" == 1 ]]; then
    (cd "$ROOT" && cargo build --release -p rumomail-platform --example updater_harness)
fi
HARNESS_BIN="$ROOT/target/release/examples/updater_harness"
[[ -x "$HARNESS_BIN" ]] || { echo "verify-local-update: $HARNESS_BIN is missing" >&2; exit 1; }

# ---- throwaway EdDSA key -----------------------------------------------------------
# Sparkle's key file is the base64 32-byte Ed25519 seed; SUPublicEDKey is the
# base64 32-byte public key. Prefer an OpenSSL with Ed25519 (Homebrew's);
# macOS's LibreSSL has none.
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
[[ -n "$OPENSSL" ]] || { echo "verify-local-update: needs an openssl with Ed25519 (brew install openssl)" >&2; exit 1; }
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

# ---- bundles -----------------------------------------------------------------------
LOG="$WORK/harness.log"
make_bundle() { # <dir> <version> <build> <mode>
    local dir="$1" version="$2" build="$3" mode="$4"
    local app="$dir/$APP_NAME.app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Frameworks"
    cp "$HARNESS_BIN" "$app/Contents/MacOS/$HARNESS_EXE"
    cat > "$app/Contents/Info.plist" <<PLIST_END
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleIdentifier</key><string>$HARNESS_ID</string>
    <key>CFBundleExecutable</key><string>$HARNESS_EXE</string>
    <key>CFBundleName</key><string>$APP_NAME</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$build</string>
    <key>LSMinimumSystemVersion</key><string>13.0</string>
    <key>LSUIElement</key><true/>
    <key>NSPrincipalClass</key><string>NSApplication</string>
    <key>RumoMailUpdaterHarnessLog</key><string>$LOG</string>
    <key>RumoMailUpdaterHarnessMode</key><string>$mode</string>
    <key>RumoMailUpdaterHarnessTimeout</key><string>90</string>
</dict>
</plist>
PLIST_END
    # The production feed in Info.plist, as in RumoMail; the test overrides it
    # with RUMOMAIL_UPDATE_FEED_URL (the facade's validated override).
    sparkle_plist "$app/Contents/Info.plist" "$SPARKLE_DEFAULT_FEED" "$TEST_PUBLIC_KEY" false
    sparkle_embed "$app"
    local ts="--timestamp=none"
    sparkle_sign "$app" "$SIGN" "$ts"
    if [[ "$SIGN" == "-" ]]; then
        codesign --force --sign - --identifier "$HARNESS_ID" "$app"
    else
        codesign --force --options runtime "$ts" --sign "$SIGN" --identifier "$HARNESS_ID" "$app"
    fi
    codesign --verify --strict "$app"
    sparkle_verify "$app"
}

OLD="$WORK/build-old"; NEW="$WORK/build-new"; INSTALL="$WORK/Applications"
make_bundle "$OLD" "0.2.0-test" "200" "$([[ "$INTERACTIVE" == 1 ]] && echo interactive || echo update)"
make_bundle "$NEW" "0.2.1-test" "201" "report"
ZIP_NAME="$APP_NAME-0.2.1-test.zip"
(cd "$NEW" && ditto -c -k --sequesterRsrc --keepParent "$APP_NAME.app" "$WORK/$ZIP_NAME")
SIGNATURE="$("$SPARKLE_VENDOR/bin/sign_update" --ed-key-file "$KEYDIR/private.key" -p "$WORK/$ZIP_NAME")"
LENGTH="$(stat -f %z "$WORK/$ZIP_NAME")"
"$SPARKLE_VENDOR/bin/sign_update" --verify --ed-key-file "$KEYDIR/private.key" "$WORK/$ZIP_NAME" "$SIGNATURE" >/dev/null

# The tampered archive: the same app with one changed resource, re-zipped,
# offered with the genuine archive's signature and length.
TAMPER="$WORK/build-tampered"
cp -R "$NEW" "$TAMPER"
printf 'tampered\n' > "$TAMPER/$APP_NAME.app/Contents/Resources-tampered.txt"
(cd "$TAMPER" && ditto -c -k --sequesterRsrc --keepParent "$APP_NAME.app" "$WORK/tampered.zip")
if "$SPARKLE_VENDOR/bin/sign_update" --verify --ed-key-file "$KEYDIR/private.key" "$WORK/tampered.zip" "$SIGNATURE" >/dev/null 2>&1; then
    echo "verify-local-update: the tampered archive verifies with sign_update?" >&2
    exit 1
fi

publish() { # <archive> [<signature>]
    rm -f "$SERVE"/*
    cp "$1" "$SERVE/$ZIP_NAME"
    python3 -I "$ROOT/scripts/appcast/appcast.py" --appcast "$SERVE/appcast.xml" \
        --version "0.2.1-test" --build 201 --url "http://127.0.0.1:$PORT/$ZIP_NAME" \
        --length "$LENGTH" --signature "${2:-$SIGNATURE}"
}

# A second throwaway key: the genuine archive signed by someone else.
"$OPENSSL" genpkey -algorithm ed25519 -outform DER -out "$KEYDIR/other.der" >/dev/null 2>&1
tail -c 32 "$KEYDIR/other.der" | base64 > "$KEYDIR/other.key"
rm -f "$KEYDIR/other.der"
FOREIGN_SIGNATURE="$("$SPARKLE_VENDOR/bin/sign_update" --ed-key-file "$KEYDIR/other.key" -p "$WORK/$ZIP_NAME")"

install_old() {
    pkill -f "$WORK/.*/$HARNESS_EXE" 2>/dev/null || true
    defaults delete "$HARNESS_ID" >/dev/null 2>&1 || true
    rm -rf "$HOME/Library/Caches/$HARNESS_ID" "$INSTALL"
    mkdir -p "$INSTALL"
    cp -R "$OLD/$APP_NAME.app" "$INSTALL/"
    : > "$LOG"
}

installed_version() {
    /usr/libexec/PlistBuddy -c "Print :CFBundleShortVersionString" "$INSTALL/$APP_NAME.app/Contents/Info.plist"
}

wait_for() { # <pattern> <seconds>
    local i
    for ((i = 0; i < $2 * 5; i++)); do
        grep -q "$1" "$LOG" 2>/dev/null && return 0
        sleep 0.2
    done
    return 1
}

run_old() {
    RUMOMAIL_UPDATE_FEED_URL="$FEED" "$INSTALL/$APP_NAME.app/Contents/MacOS/$HARNESS_EXE" \
        >>"$WORK/harness.stdout" 2>&1 &
}

FAILURES=0
check() { # <description> <command...>
    local what="$1"; shift
    if "$@"; then echo "  ok   $what"; else echo "  FAIL $what"; FAILURES=$((FAILURES + 1)); fi
}

echo "signing identity: ${SIGN/#-/ad hoc}; feed $FEED; Sparkle $(cat "$SPARKLE_VENDOR/VERSION")"

# ---- 1. tampered -------------------------------------------------------------------
if [[ "$INTERACTIVE" == 0 ]]; then
    echo "scenario 1: tampered archive"
    install_old
    publish "$WORK/tampered.zip"
    run_old
    check "the harness reports a failure" wait_for "^failed message=" 100
    check "the failure is the signature" grep -q "signature is not valid" "$LOG"
    check "nothing was installed" test "$(installed_version)" = "0.2.0-test"
    sleep 3
    check "no relaunch into the new version" bash -c "! grep -q 'launched version=0.2.1-test' '$LOG'"
    check "prepare_to_install was never called" bash -c "! grep -q prepare_to_install '$LOG'"
    sed 's/^/    | /' "$LOG"

    echo "scenario 1b: genuine archive signed with a foreign key"
    install_old
    publish "$WORK/$ZIP_NAME" "$FOREIGN_SIGNATURE"
    run_old
    check "the harness reports a failure" wait_for "^failed message=" 100
    check "the failure is the signature" grep -q "signature is not valid" "$LOG"
    check "nothing was installed" test "$(installed_version)" = "0.2.0-test"
    sleep 3
    check "no relaunch into the new version" bash -c "! grep -q 'launched version=0.2.1-test' '$LOG'"
    sed 's/^/    | /' "$LOG"
fi

# ---- 2. genuine --------------------------------------------------------------------
echo "scenario 2: genuine archive"
install_old
publish "$WORK/$ZIP_NAME"
run_old
if [[ "$INTERACTIVE" == 1 ]]; then
    echo "  Sparkle's window should be open: click Install Update, then Install and Relaunch"
    WAIT=600
else
    WAIT=120
fi
check "the relaunched app reports 0.2.1-test" wait_for "launched version=0.2.1-test" "$WAIT"
check "the update was found" grep -q '"state":"ready_to_install","version":"0.2.1-test"\|"state":"update_available","version":"0.2.1-test"' "$LOG"
check "prepare_to_install ran before the relaunch" grep -q "prepare_to_install" "$LOG"
check "the installed bundle is 0.2.1-test" test "$(installed_version)" = "0.2.1-test"
check "the installed bundle still verifies" codesign --verify --strict "$INSTALL/$APP_NAME.app"
check "the server served the archive" grep -q "GET /$ZIP_NAME" "$WORK/server.log"
sed 's/^/    | /' "$LOG"

if [[ "$FAILURES" -gt 0 ]]; then
    echo "verify-local-update: $FAILURES check(s) failed" >&2
    exit 1
fi
echo "verify-local-update: all checks passed"
