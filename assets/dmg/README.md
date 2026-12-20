# Romail installer artwork

Finder draws the app and the Applications link. The background contains
the instructions, paper plane and orange pocket. Keep both icon centres
at the coordinates in `dmg-settings.py` and leave space for Finder labels
and the window title bar.

To regenerate the 1× and 2× TIFF on macOS, install Chrome and ImageMagick,
then run these commands from the repository root.

```sh
cd website
npm ci
node scripts/installer.mjs
```

The renderer uses the website fonts and the app icon’s paper artwork.
Commit the resulting `assets/dmg/background.tiff`. The release build uses
it directly and does not need Chrome.

Install `dmgbuild` on the release machine or point `DMGBUILD` at its
executable. The plain hdiutil fallback cannot display custom art.
Before publishing, mount the finished DMG read-only, check the Applications
link and run `codesign --verify --strict --deep` on the mounted app.
