#!/bin/bash
# The Roder release built into RumoMail.app (Contents/Helpers/roder).
#
#   scripts/roder/fetch-roder.sh <file>
#
# Downloads the pinned release archive once into target/roder/, checks its
# SHA-256 and the binary's Developer ID signature, and copies the binary to
# <file>. It keeps Roder's own signature: hardened runtime, timestamped, the
# same team as RumoMail.
#
# To upgrade: set RODER_VERSION and RODER_SHA256 (GitHub shows the digest of
# roder-aarch64-apple-darwin.tar.gz on the release; the .json next to it has
# it too), then run the live tests against it:
#
#   RUMOMAIL_RODER_PATH=<file> cargo test -p rumomail-ai --test live_roder -- --ignored
#
# Roder publishes no Intel Mac build, so an x86_64 bundle has none.
set -euo pipefail

RODER_VERSION="0.7.78"
RODER_SHA256="a70f11211326ea343faf33a30e155c69f28c1f23e5548f745f8f7f60236b4939"
RODER_TEAM_ID="7UNZ734ZYN"

[[ $# == 1 ]] || { echo "usage: fetch-roder.sh <file>" >&2; exit 2; }
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
CACHE="$ROOT/target/roder"
ARCHIVE="$CACHE/roder-$RODER_VERSION-aarch64-apple-darwin.tar.gz"
matches() { [[ -f "$1" && "$(shasum -a 256 "$1" | awk '{print $1}')" == "$RODER_SHA256" ]]; }

mkdir -p "$CACHE"
if ! matches "$ARCHIVE"; then
    curl -fsSL --proto '=https' --retry 3 -o "$ARCHIVE.part" \
        "https://github.com/RoderAI/roder/releases/download/roder/v$RODER_VERSION/roder-aarch64-apple-darwin.tar.gz"
    if ! matches "$ARCHIVE.part"; then
        rm -f "$ARCHIVE.part"
        echo "fetch-roder: SHA-256 mismatch for Roder $RODER_VERSION" >&2
        exit 1
    fi
    mv "$ARCHIVE.part" "$ARCHIVE"
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
tar -xzf "$ARCHIVE" -C "$WORK" roder-aarch64-apple-darwin/roder
BINARY="$WORK/roder-aarch64-apple-darwin/roder"
codesign --verify --strict \
    -R="anchor apple generic and certificate leaf[subject.OU] = \"$RODER_TEAM_ID\"" "$BINARY"
cp "$BINARY" "$1"
chmod 755 "$1"
echo "Roder $RODER_VERSION"
