# Romail assets

Brand and imagery for the app (ARCHITECTURE.md section 19). This file is the
contract between whoever produces the assets and the UI owners who place
them. **Nothing here exists yet**; the names below are reserved so views can
be written against them.

## Rules

* One visual language, matching the app's theme: calm, neutral, glassy, one
  restrained accent. No stock-art look, no text baked into an image, nothing
  resembling another company's marks.
* Generated with the Codex plugin (the user authorised it for this):
  `codex` CLI 0.179 is installed and reports its `image_generation` feature
  as enabled; whether `codex exec` or the plugin's rescue agent is the route
  that actually writes image files is to be established by the asset owner
  and recorded here.
* A prompt never contains anything about the user or this machine. Every
  prompt that produced a kept image is saved next to it.
* Assets are **bundled resources**. The app never fetches an image at
  runtime, and a missing asset means "no image", never an error.

## Layout

```
assets/
  brand/
    source/            master files (largest size, lossless)
    prompts/           <name>.txt, the exact prompt used
    logo-mark.png      + @2x          mark only
    wordmark.png       + @2x          mark + "Romail" (set in type, not generated)
  icon/
    source/  prompts/
    AppIcon-1024.png                   light / default
    AppIcon-dark-1024.png              dark variant
    AppIcon-tinted-1024.png            monochrome for tinted mode
    AppIcon.icns                       built by scripts/ from the 1024 px master
                                       (16, 32, 128, 256, 512 px and @2x)
  illustrations/
    source/  prompts/
    onboarding-welcome.png             + @2x, light and dark (-dark suffix)
    onboarding-connect.png
    onboarding-keyboard.png
    add-account.png
    empty-inbox-zero.png
    empty-no-results.png
    empty-no-account.png
    empty-offline.png
    callout-ai.png
    callout-mcp.png
    callout-codes.png
    callout-shared-labels.png
    widget-placeholder.png
```

Illustrations are transparent PNGs drawn to sit on the theme's content
surface in both appearances; where one image cannot serve both, a `-dark`
variant sits beside it. Display sizes: onboarding 320x240 pt, empty states
200x160 pt, callouts 96x96 pt.

## Loading

The bundle script copies `assets/` (without `source/` and `prompts/`) into
`Romail.app/Contents/Resources/assets`; under `cargo run` the same relative
paths are read from the repository. Views ask for an asset by its file stem
(`"empty-inbox-zero"`) through one loader owned by the design phase; they do
not build paths themselves.
