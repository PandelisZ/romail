#!/bin/bash
# Generates one master image with the Codex CLI's built-in image generation.
#
#   assets/scripts/generate.sh <name> <prompt.txt> <out-dir> [reference-image]
#
#   # a new light illustration, styled after the app icon
#   assets/scripts/generate.sh empty-foo assets/illustrations/prompts/empty-foo.txt /tmp/gen \
#       assets/app-icon/source/AppIcon-light-generated.webp
#   # its dark twin, redrawn from the light one
#   assets/scripts/generate.sh empty-foo-dark assets/illustrations/prompts/_style-dark.txt /tmp/gen \
#       /tmp/gen/empty-foo.png
#
# Writes <out-dir>/<name>.png (RGBA, real transparency). LOOK at the result
# before keeping it; then store it as a lossless WebP master
#   magick <name>.png -define webp:lossless=true assets/illustrations/source/<name>.webp
# and run assets/scripts/build.sh.
#
# How it works (established for codex-cli 0.179): `codex exec` runs one agent
# turn; asked to use its image generation tool, the agent writes the PNG under
# ~/.codex/generated_images/<session>/ and then copies it into its working
# directory. The working directory is an empty scratch folder, so the agent
# sees nothing of this repository. The prompt file is sent verbatim: it must
# not contain anything about the user, this machine or the project's files.
# This is a build-time tool for whoever maintains the artwork; the app never
# runs it and never fetches an image.
set -euo pipefail

name="$1"; prompt="$2"; out="$3"; ref="${4:-}"
mkdir -p "$out"
work="$(mktemp -d "${TMPDIR:-/tmp}/rumomail-gen.XXXXXX")"

{
    echo "Use your built-in image generation tool to create exactly one image, then copy the resulting PNG file into the current working directory as $name.png. Do not write code, do not draw it with scripts, do not run any other commands. Reply with the file name only."
    echo
    echo "Image description:"
    cat "$prompt"
} > "$work/prompt.txt"

args=(exec --skip-git-repo-check --ephemeral -s workspace-write -C "$work")
if [ -n "$ref" ]; then
    # The CLI attaches PNG/JPEG; masters are stored as WebP.
    magick "$ref" "$work/reference.png"
    args+=(-i "$work/reference.png")
fi

# The copy step occasionally fails inside the agent's sandbox; one retry has
# always been enough.
for attempt in 1 2 3; do
    codex "${args[@]}" - < "$work/prompt.txt" > "$work/codex.log" 2>&1 || true
    if [ -f "$work/$name.png" ]; then
        mv "$work/$name.png" "$out/$name.png"
        echo "wrote $out/$name.png"
        exit 0
    fi
done
echo "generation failed; see $work/codex.log" >&2
exit 1
