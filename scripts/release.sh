#!/bin/bash
# Build, sign and package a RumoMail release; optionally publish it.
#
#   scripts/release.sh <version> [--build <n>] [--dry-run | --publish [--yes] [--local]]
#                      [--skip-build] [--sign <identity>] [--team-id <TEAMID>]
#                      [--notes <file>] [--keychain-key] [--out <dir>]
#
# Publishing normally runs in the Release workflow (GitHub Actions). --local
# publishes from this Mac instead, signing with the Developer ID certificate,
# the "romail-notary" profile and the Sparkle key in the login Keychain
# (none of which leave the machine). It is an explicit opt-in.
#
# DRY RUN IS THE DEFAULT. A dry run does every local step and nothing that
# leaves the machine or changes the repository:
#
#   1. checks the version (x.y.z) and picks the build number (default: the
#      number of commits on HEAD, which only grows on main)
#   2. release build + scripts/bundle.sh into dist/release/<version>/ (never
#      dist/RumoMail.app): Developer ID signature with the hardened runtime,
#      Sparkle embedded and signed inside out, SUFeedURL + SUPublicEDKey
#   3. notarization: only reports whether the notarytool profile
#      "romail-notary" exists (offline Keychain lookup); nothing is submitted
#   4. RumoMail-<version>.zip (ditto, for Sparkle; the app inside is named
#      Romail.app so Romail 0.2.x finds it, see step 5) and
#      RumoMail-<version>.dmg (hdiutil, signed)
#   5. EdDSA signature of the zip with sign_update. A dry run signs with a
#      throwaway key so the login Keychain is not touched (and no Keychain
#      prompt appears); --keychain-key uses the real key (account
#      sh.roder.romail, kept from Romail 0.2.x) instead. Either way the signature is checked with
#      sign_update --verify.
#   7. release notes (git log since the last tag, or --notes) with install
#      instructions and SHA-256 sums
#   8. writes dist/release/<version>/appcast.xml: the repository's
#      appcast.xml plus the new item (enclosure on the GitHub release, the
#      notes as the item's description)
#   9. prints what --publish would do
#
# --publish runs only inside GitHub Actions (.github/workflows/release.yml;
# start it with `gh workflow run release.yml -f version=x.y.z`). Locally it
# refuses. It additionally, in this order:
#
#   a. refuses unless the tree is clean and on main
#   b. bumps [workspace.package] version in Cargo.toml (+ Cargo.lock),
#      commits "Release <version>", tags v<version>
#   c. builds, signs, notarizes + staples when "romail-notary" exists
#      (otherwise publishes signed-only and says so in the notes)
#   d. signs the zip with the real EdDSA key: the file in
#      $SPARKLE_ED_KEY_FILE when set (the workflow), else the login Keychain
#   e. pushes main and the tag, creates the GitHub release with the zip and
#      DMG (gh release create)
#   f. only then commits the updated appcast.xml and pushes it, so the feed
#      never points at an archive that does not exist yet
#
# It never changes the repository's visibility. The appcast on
# raw.githubusercontent.com is only reachable once the repository is public.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# shellcheck source=appcast/sparkle.sh
source "$ROOT/scripts/appcast/sparkle.sh"

REPO="PandelisZ/rumomail"
NOTARY_PROFILE="romail-notary"
VERSION=""
BUILD=""
MODE="dry-run"
YES=0
LOCAL=0
SKIP_BUILD=0
SIGN=""
TEAM_ID="7UNZ734ZYN"
NOTES_FILE=""
KEYCHAIN_KEY=0
OUT=""

usage() { awk 'NR > 1 && /^#/ { sub(/^# ?/, ""); print; next } NR > 1 { exit }' "$0"; }
while [[ $# -gt 0 ]]; do
    case "$1" in
        --build) BUILD="$2"; shift 2 ;;
        --dry-run) MODE="dry-run"; shift ;;
        --publish) MODE="publish"; shift ;;
        --yes) YES=1; shift ;;
        --local) LOCAL=1; shift ;;
        --skip-build) SKIP_BUILD=1; shift ;;
        --sign) SIGN="$2"; shift 2 ;;
        --team-id) TEAM_ID="$2"; shift 2 ;;
        --notes) NOTES_FILE="$2"; shift 2 ;;
        --keychain-key) KEYCHAIN_KEY=1; shift ;;
        --out) OUT="$2"; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        -*) echo "release.sh: unknown option $1" >&2; exit 2 ;;
        *) [[ -z "$VERSION" ]] || { echo "release.sh: one version only" >&2; exit 2; }; VERSION="$1"; shift ;;
    esac
done

die() { echo "release.sh: $*" >&2; exit 1; }
step() { printf '\n==> %s\n' "$*"; }
would() { echo "    [dry run] would: $*"; }

[[ -n "$VERSION" ]] || { usage; exit 2; }
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "version must be x.y.z (got $VERSION)"
TAG="v$VERSION"
[[ -n "$BUILD" ]] || BUILD="$(git -C "$ROOT" rev-list --count HEAD)"
[[ "$BUILD" =~ ^[0-9]+$ ]] || die "build must be a number"
[[ -n "$OUT" ]] || OUT="$ROOT/dist/release/$VERSION"
case "$(cd "$(dirname "$OUT")" 2>/dev/null && pwd)/$(basename "$OUT")" in
    "$ROOT/dist"|"$ROOT/dist/") die "--out must not be dist/ itself (dist/RumoMail.app is the installed app)" ;;
esac
if [[ -z "$SIGN" ]]; then
    SIGN="$(security find-identity -v -p codesigning 2>/dev/null \
        | sed -n "s/.*\"\(Developer ID Application: .*($TEAM_ID)\)\"/\1/p" | head -1)"
    [[ -n "$SIGN" ]] || die "no 'Developer ID Application: … ($TEAM_ID)' identity in the Keychain (pass --sign)"
fi
PUBLIC_KEY="$(sparkle_public_key)"
[[ -n "$PUBLIC_KEY" ]] || die "scripts/appcast/ed25519-public-key is empty (run vendor/sparkle/bin/generate_keys --account $SPARKLE_KEY_ACCOUNT -p)"

ZIP="RumoMail-$VERSION.zip"
DMG="RumoMail-$VERSION.dmg"
DOWNLOAD_BASE="https://github.com/$REPO/releases/download/$TAG"
NOTES_URL="https://github.com/$REPO/releases/tag/$TAG"

echo "RumoMail $VERSION (build $BUILD), mode: $MODE"
echo "identity: $SIGN"
echo "output:   $OUT"

# ---- 1. preconditions --------------------------------------------------------------
step "1. preconditions"
DIRTY="$(git -C "$ROOT" status --porcelain)"
BRANCH="$(git -C "$ROOT" rev-parse --abbrev-ref HEAD)"
if [[ "$MODE" == "publish" ]]; then
    [[ "${GITHUB_ACTIONS:-}" == "true" || "$LOCAL" == 1 ]] \
        || die "releases are published by the Release workflow (gh workflow run release.yml -f version=$VERSION), or from this Mac with --local"
    [[ -z "$DIRTY" ]] || die "the working tree is not clean"
    [[ "$BRANCH" == "main" || "$BRANCH" == release/* ]] || die "publish from main or a release/* branch (on $BRANCH)"
    git -C "$ROOT" rev-parse -q --verify "refs/tags/$TAG" >/dev/null && die "tag $TAG exists"
    command -v gh >/dev/null || die "gh is required to publish"
    if [[ "$YES" != 1 ]]; then
        read -r -p "Publish RumoMail $VERSION to github.com/$REPO? Type the version to confirm: " answer
        [[ "$answer" == "$VERSION" ]] || die "not confirmed"
    fi
else
    [[ -z "$DIRTY" ]] || echo "    note: the working tree has uncommitted changes (a publish would refuse)"
    [[ "$BRANCH" == "main" ]] || echo "    note: on $BRANCH (a publish would refuse; it runs from main)"
    if git -C "$ROOT" rev-parse -q --verify "refs/tags/$TAG" >/dev/null; then
        echo "    note: tag $TAG already exists (a publish would refuse)"
    fi
fi
CURRENT="$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$ROOT/Cargo.toml" | head -1)"
echo "    Cargo.toml version: $CURRENT"

# ---- 2. version bump ---------------------------------------------------------------
step "2. version bump"
if [[ "$CURRENT" == "$VERSION" ]]; then
    echo "    already $VERSION"
elif [[ "$MODE" == "publish" ]]; then
    sed -i '' "/^\[workspace.package\]/,/^\[/s/^version *= *\".*\"/version = \"$VERSION\"/" "$ROOT/Cargo.toml"
    (cd "$ROOT" && cargo update --workspace --offline >/dev/null 2>&1 || cargo update --workspace >/dev/null)
    git -C "$ROOT" commit -q -m "Release $VERSION" -- Cargo.toml Cargo.lock
    echo "    committed the bump"
else
    would "set [workspace.package] version = \"$VERSION\" in Cargo.toml, update Cargo.lock, commit \"Release $VERSION\""
    echo "    (the dry-run bundle still says $VERSION: bundle.sh --version sets Info.plist)"
fi

# ---- 3. build, bundle, sign --------------------------------------------------------
step "3. build, bundle and sign (hardened runtime, Sparkle inside out)"
mkdir -p "$OUT"
BUNDLE_ARGS=(--out "$OUT" --version "$VERSION" --build "$BUILD" --team-id "$TEAM_ID" --sign "$SIGN"
    --ed-public-key "$PUBLIC_KEY" --feed-url "$SPARKLE_DEFAULT_FEED")
[[ "$SKIP_BUILD" == 1 ]] && BUNDLE_ARGS+=(--skip-build)
"$ROOT/scripts/bundle.sh" "${BUNDLE_ARGS[@]}" 2>&1 | grep -v "replacing existing signature" | sed 's/^/    /'
APP="$OUT/RumoMail.app"
[[ -d "$APP" ]] || die "bundle.sh produced no app"
codesign --verify --strict --deep "$APP"
sparkle_verify "$APP"
echo "    codesign --verify --strict --deep: ok"

# ---- 4. notarization ---------------------------------------------------------------
step "4. notarization"
notary_profile_present() {
    # notarytool keeps profiles in the login Keychain (service
    # com.apple.gke.notary.tool); look the item up without reading it.
    security find-generic-password -s com.apple.gke.notary.tool \
        -a "com.apple.gke.notary.tool.saved-creds.$NOTARY_PROFILE" >/dev/null 2>&1 \
        || security find-generic-password -s com.apple.gke.notary.tool -a "$NOTARY_PROFILE" >/dev/null 2>&1
}
# The workflow keeps the profile in a temporary keychain ($NOTARY_KEYCHAIN).
NOTARY_ARGS=(--keychain-profile "$NOTARY_PROFILE")
[[ -n "${NOTARY_KEYCHAIN:-}" ]] && NOTARY_ARGS+=(--keychain "$NOTARY_KEYCHAIN")
NOTARIZED=0
if [[ "$MODE" == "publish" ]]; then
    if xcrun notarytool history "${NOTARY_ARGS[@]}" >/dev/null 2>&1; then
        ditto -c -k --sequesterRsrc --keepParent "$APP" "$OUT/notarize.zip"
        xcrun notarytool submit "$OUT/notarize.zip" "${NOTARY_ARGS[@]}" --wait
        xcrun stapler staple "$APP"
        rm -f "$OUT/notarize.zip"
        NOTARIZED=1
    else
        die "no usable notarytool profile \"$NOTARY_PROFILE\" (check the APPLE_* secrets); not publishing an unnotarized build"
    fi
else
    if notary_profile_present || xcrun notarytool history "${NOTARY_ARGS[@]}" >/dev/null 2>&1; then
        would "submit to Apple's notary service with profile $NOTARY_PROFILE, wait, staple"
    else
        echo "    WARNING: no notarytool profile \"$NOTARY_PROFILE\" found; a publish would ship signed-only."
        echo "    Create one with: xcrun notarytool store-credentials $NOTARY_PROFILE --apple-id <id> --team-id $TEAM_ID"
    fi
fi
spctl -a -vv -t exec "$APP" 2>&1 | sed 's/^/    spctl: /' || true

# ---- 5. archives -------------------------------------------------------------------
step "5. zip and DMG"
rm -f "$OUT/$ZIP" "$OUT/$DMG"
# The Sparkle archive holds the app under its OLD name, Romail.app. Sparkle
# finds the update inside an archive by the installed bundle's file name
# (or CFBundleName) + .app, or else by its bundle identifier, and the
# rename changed both: an archive with RumoMail.app inside is "not found"
# by every Romail 0.2.x. With Romail.app inside, 0.2.x finds it by name and
# RumoMail (installed as RumoMail.app) by bundle identifier; Sparkle always
# installs in place of the running bundle, and RumoMail renames a
# Romail.app to RumoMail.app on its first launch
# (rumomail_platform::migrate). Renaming the folder does not touch the code
# signature or the stapled ticket. Verified end to end by
# scripts/appcast/verify-rename-update.sh. The DMG (for people) holds
# RumoMail.app.
ZIP_STAGE="$(mktemp -d)"
ditto "$APP" "$ZIP_STAGE/Romail.app"
codesign --verify --strict "$ZIP_STAGE/Romail.app"
(cd "$ZIP_STAGE" && ditto -c -k --sequesterRsrc --keepParent Romail.app "$OUT/$ZIP")
rm -rf "$ZIP_STAGE"
DMG_SRC="$(mktemp -d)"
trap 'rm -rf "$DMG_SRC" "${THROWAWAY:-}"' EXIT
# The installer window (background art, icon layout) comes from dmgbuild
# (pip install dmgbuild; set DMGBUILD to its path when it is not on PATH).
# Without it the DMG is a plain folder with the app and an Applications link.
DMGBUILD="${DMGBUILD:-$(command -v dmgbuild || true)}"
if [[ -n "$DMGBUILD" ]]; then
    "$DMGBUILD" -s "$ROOT/assets/dmg/dmg-settings.py" -D app="$APP" -D assets="$ROOT/assets/dmg" "RumoMail $VERSION" "$OUT/$DMG" | sed 's/^/    /'
else
    echo "    WARNING: dmgbuild not found; building a plain DMG without the installer background"
    cp -R "$APP" "$DMG_SRC/"
    ln -s /Applications "$DMG_SRC/Applications"
    hdiutil create -quiet -volname "RumoMail $VERSION" -srcfolder "$DMG_SRC" -ov -format UDZO "$OUT/$DMG"
fi
codesign --force --sign "$SIGN" --timestamp "$OUT/$DMG"
codesign --verify "$OUT/$DMG"
if [[ "$NOTARIZED" == 1 ]]; then
    xcrun notarytool submit "$OUT/$DMG" "${NOTARY_ARGS[@]}" --wait
    xcrun stapler staple "$OUT/$DMG"
fi
ZIP_LENGTH="$(stat -f %z "$OUT/$ZIP")"
ls -l "$OUT/$ZIP" "$OUT/$DMG" | awk '{print "    " $5 " bytes  " $NF}'
(cd "$OUT" && shasum -a 256 "$ZIP" "$DMG" > SHA256SUMS)

# ---- 6. EdDSA signature ------------------------------------------------------------
step "6. EdDSA signature (Sparkle)"
SIGN_UPDATE="$SPARKLE_VENDOR/bin/sign_update"
if [[ "$MODE" == "publish" && -n "${SPARKLE_ED_KEY_FILE:-}" ]]; then
    echo "    using the release key from \$SPARKLE_ED_KEY_FILE"
    ED_SIGNATURE="$("$SIGN_UPDATE" --ed-key-file "$SPARKLE_ED_KEY_FILE" -p "$OUT/$ZIP")"
    "$SIGN_UPDATE" --ed-key-file "$SPARKLE_ED_KEY_FILE" --verify "$OUT/$ZIP" "$ED_SIGNATURE" >/dev/null
    SIGNATURE_NOTE="release key"
elif [[ "$MODE" == "publish" || "$KEYCHAIN_KEY" == 1 ]]; then
    echo "    using the release key from the login Keychain (account $SPARKLE_KEY_ACCOUNT); macOS may ask to allow sign_update once"
    ED_SIGNATURE="$("$SIGN_UPDATE" --account "$SPARKLE_KEY_ACCOUNT" -p "$OUT/$ZIP")"
    "$SIGN_UPDATE" --account "$SPARKLE_KEY_ACCOUNT" --verify "$OUT/$ZIP" "$ED_SIGNATURE" >/dev/null
    SIGNATURE_NOTE="release key"
else
    THROWAWAY="$(mktemp -d)"
    chmod 700 "$THROWAWAY"
    OPENSSL=""
    for candidate in /opt/homebrew/bin/openssl /usr/local/bin/openssl openssl; do
        if command -v "$candidate" >/dev/null 2>&1 \
            && "$candidate" genpkey -algorithm ed25519 -outform DER -out "$THROWAWAY/k.der" >/dev/null 2>&1; then
            OPENSSL="$candidate"; break
        fi
    done
    [[ -n "$OPENSSL" ]] || die "the dry run needs an openssl with Ed25519 for its throwaway key (or pass --keychain-key)"
    tail -c 32 "$THROWAWAY/k.der" | base64 > "$THROWAWAY/private.key"
    ED_SIGNATURE="$("$SIGN_UPDATE" --ed-key-file "$THROWAWAY/private.key" -p "$OUT/$ZIP")"
    "$SIGN_UPDATE" --ed-key-file "$THROWAWAY/private.key" --verify "$OUT/$ZIP" "$ED_SIGNATURE" >/dev/null
    SIGNATURE_NOTE="THROWAWAY key (dry run; not valid for the shipped SUPublicEDKey)"
fi
echo "    signature ok ($SIGNATURE_NOTE)"

# ---- 7. release notes --------------------------------------------------------------
step "7. release notes"
NOTES="$OUT/RELEASE_NOTES.md"
if [[ -n "$NOTES_FILE" ]]; then
    cp "$NOTES_FILE" "$NOTES"
else
    LAST_TAG="$(git -C "$ROOT" describe --tags --abbrev=0 2>/dev/null || true)"
    {
        echo "## RumoMail $VERSION"
        echo
        if [[ -n "$LAST_TAG" ]]; then
            git -C "$ROOT" log --no-merges --format='- %s' "$LAST_TAG..HEAD"
        else
            git -C "$ROOT" log --no-merges --format='- %s' -20
        fi
    } > "$NOTES"
fi
{
    echo
    echo "### Install"
    echo
    echo "Download $DMG, open it and drag RumoMail to Applications. Requires macOS 13 or later."
    echo "RumoMail updates itself (Sparkle 2, EdDSA-signed updates)."
    if [[ "$NOTARIZED" == 0 ]]; then
        echo
        echo "This build is signed with a Developer ID but **not notarized**: on first launch,"
        echo "Control-click RumoMail in Applications and choose Open."
    fi
    echo
    echo "SHA-256:"
    echo
    sed 's/^/    /' "$OUT/SHA256SUMS"
} >> "$NOTES"
echo "    $NOTES"

# ---- 8. appcast --------------------------------------------------------------------
step "8. appcast"
if [[ -f "$ROOT/appcast.xml" ]]; then
    cp "$ROOT/appcast.xml" "$OUT/appcast.xml"
else
    rm -f "$OUT/appcast.xml"
fi
python3 -I "$ROOT/scripts/appcast/appcast.py" --appcast "$OUT/appcast.xml" \
    --version "$VERSION" --build "$BUILD" --url "$DOWNLOAD_BASE/$ZIP" --length "$ZIP_LENGTH" \
    --signature "$ED_SIGNATURE" --notes-file "$NOTES" --full-notes-url "$NOTES_URL" --min-system 13.0
xmllint --noout "$OUT/appcast.xml"
echo "    $OUT/appcast.xml ($(grep -c '<item>' "$OUT/appcast.xml") item(s)); enclosure $DOWNLOAD_BASE/$ZIP"

# ---- 9. publish --------------------------------------------------------------------
step "9. publish"
if [[ "$MODE" != "publish" ]]; then
    would "push main and tag $TAG to origin"
    would "gh release create $TAG $OUT/$ZIP $OUT/$DMG --repo $REPO --title \"RumoMail $VERSION\" --notes-file $NOTES"
    would "copy $OUT/appcast.xml to appcast.xml, commit \"Appcast: RumoMail $VERSION\" and push (after the release exists)"
    VIS="$(gh repo view "$REPO" --json visibility --jq .visibility 2>/dev/null || echo unknown)"
    echo "    repository visibility: $VIS (release.sh never changes it; the feed needs it public)"
    echo
    echo "Dry run complete. Nothing was pushed, tagged, uploaded or submitted."
    exit 0
fi
git -C "$ROOT" tag -a "$TAG" -m "RumoMail $VERSION"
git -C "$ROOT" push origin "HEAD:main" "$TAG"
gh release create "$TAG" "$OUT/$ZIP" "$OUT/$DMG" --repo "$REPO" \
    --title "RumoMail $VERSION" --notes-file "$NOTES" --verify-tag
cp "$OUT/appcast.xml" "$ROOT/appcast.xml"
git -C "$ROOT" add appcast.xml
git -C "$ROOT" commit -q -m "Appcast: RumoMail $VERSION"
git -C "$ROOT" push origin "HEAD:main"
echo "Published RumoMail $VERSION: https://github.com/$REPO/releases/tag/$TAG"
