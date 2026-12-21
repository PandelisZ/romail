#!/bin/bash
# Vendor Sparkle 2 into vendor/sparkle/ from the official release archive.
#
#   scripts/appcast/fetch-sparkle.sh [--check]
#
# Downloads Sparkle-$SPARKLE_VERSION.tar.xz from
# github.com/sparkle-project/Sparkle/releases into a temporary directory,
# verifies its SHA-256 against the value pinned below (the same digest
# GitHub reports for the release asset; the Swift-package zip of the same
# release is pinned too and is checked against the `checksum` in that
# tag's Package.swift when you bump the version), and copies only what
# RumoMail needs:
#
#   vendor/sparkle/Sparkle.framework   minus Headers, PrivateHeaders,
#                                      Modules (RumoMail loads it at run time
#                                      and does not compile against it) and
#                                      XPCServices (only sandboxed apps use
#                                      them; RumoMail is not sandboxed)
#   vendor/sparkle/bin/sign_update     EdDSA-signs release archives
#   vendor/sparkle/bin/generate_keys   creates the key pair in the login
#                                      Keychain (once)
#   vendor/sparkle/LICENSE             Sparkle's licence (MIT-style)
#
# Sparkle ships its framework ad-hoc signed (no team): there is no
# upstream code signature to verify beyond the archive digest, and
# scripts/bundle.sh re-signs every piece with RumoMail's identity.
#
# --check re-extracts into a temporary directory and compares it with the
# vendored copy (exit 1 on any difference).
#
# To upgrade: set SPARKLE_VERSION and both digests (GitHub shows them on the
# release; cross-check the zip's against Package.swift at the tag), run this
# script, run scripts/appcast/verify-local-update.sh, and record the
# version in docs/RELEASE.md.
set -euo pipefail

SPARKLE_VERSION="2.11.0"
SPARKLE_TAR_SHA256="34940e60a4f8a0b1c3bcbb8a6ecc15a0708b55d0b667e9a3bfc732df354bb89e"
# Not downloaded here; recorded for the cross-check with Package.swift.
SPARKLE_SPM_ZIP_SHA256="f5328479d1cc4474e22ee872b4bba05f1db736490aedf9edfa50cf07f98a6c15"

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
DEST="$ROOT/vendor/sparkle"
CHECK=0
[[ "${1:-}" == "--check" ]] && CHECK=1

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
ARCHIVE="$WORK/Sparkle-$SPARKLE_VERSION.tar.xz"
curl -fsSL --proto '=https' -o "$ARCHIVE" \
    "https://github.com/sparkle-project/Sparkle/releases/download/$SPARKLE_VERSION/Sparkle-$SPARKLE_VERSION.tar.xz"
if command -v shasum >/dev/null; then
    ACTUAL="$(shasum -a 256 "$ARCHIVE" | awk '{print $1}')"
else
    ACTUAL="$(sha256sum "$ARCHIVE" | awk '{print $1}')"
fi
if [[ "$ACTUAL" != "$SPARKLE_TAR_SHA256" ]]; then
    echo "fetch-sparkle: SHA-256 mismatch for Sparkle-$SPARKLE_VERSION.tar.xz" >&2
    echo "  expected $SPARKLE_TAR_SHA256" >&2
    echo "  actual   $ACTUAL" >&2
    exit 1
fi
mkdir -p "$WORK/x"
tar -xf "$ARCHIVE" -C "$WORK/x"

OUT="$WORK/out"
mkdir -p "$OUT/bin"
cp -R "$WORK/x/Sparkle.framework" "$OUT/Sparkle.framework"
FW="$OUT/Sparkle.framework"
for part in Headers PrivateHeaders Modules XPCServices; do
    rm -rf "$FW/$part" "$FW/Versions/B/$part"
done
# The upstream seal no longer matches after stripping; bundle.sh re-signs.
rm -rf "$FW/Versions/B/_CodeSignature"
cp "$WORK/x/bin/sign_update" "$WORK/x/bin/generate_keys" "$OUT/bin/"
cp "$WORK/x/LICENSE" "$OUT/LICENSE"
printf '%s\n' "$SPARKLE_VERSION" > "$OUT/VERSION"
# Extended attributes (com.apple.provenance and the like) are not content.
if command -v xattr >/dev/null; then xattr -cr "$OUT"; fi

if [[ "$CHECK" == 1 ]]; then
    # vendor/sparkle/README.md is ours, not upstream's; leave it out.
    if diff -r -x README.md "$OUT" "$DEST" >/dev/null 2>&1 && [[ "$(cd "$OUT" && find . -type l -exec readlink {} \; | sort)" == "$(cd "$DEST" && find . -type l -exec readlink {} \; | sort)" ]]; then
        echo "vendor/sparkle matches Sparkle $SPARKLE_VERSION (sha256 $SPARKLE_TAR_SHA256)"
        exit 0
    fi
    echo "fetch-sparkle: vendor/sparkle differs from Sparkle $SPARKLE_VERSION" >&2
    diff -r "$OUT" "$DEST" >&2 || true
    exit 1
fi

# Keep vendor/sparkle/README.md (ours); replace the rest.
mkdir -p "$DEST"
find "$DEST" -mindepth 1 -maxdepth 1 ! -name README.md -exec rm -rf {} +
cp -R "$OUT/." "$DEST/"
echo "vendored Sparkle $SPARKLE_VERSION into vendor/sparkle ($(du -sh "$DEST" | awk '{print $1}'))"
