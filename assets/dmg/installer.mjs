// Renders background.tiff. Needs Chrome, ImageMagick and macOS tiffutil;
// run `npm ci` in assets/ first, then `node assets/dmg/installer.mjs`.
// Finder positions the two icons and their labels. Keep these out of the art.
import { chromium } from "playwright-core";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const here = (path) => new URL(path, import.meta.url);
const data = (path) => readFileSync(here(path)).toString("base64");
const paper = data("../app-icon/RumoMail.icon/Assets/paper.png");
const sans = data(
  "../node_modules/@fontsource-variable/dm-sans/files/dm-sans-latin-wght-normal.woff2",
);
const italic = data(
  "../node_modules/@fontsource/instrument-serif/files/instrument-serif-latin-400-italic.woff2",
);
const markup = `<!doctype html><meta charset="utf-8">
<style>
@font-face{font-family:DM;src:url(data:font/woff2;base64,${sans});font-weight:100 1000}
@font-face{font-family:Serif;src:url(data:font/woff2;base64,${italic})}
body{margin:0;background:#fffaf2;color:#211910;text-align:center;font-family:DM}
h1{margin:34px 0 6px;font-size:51px;line-height:1.1;letter-spacing:-3.4px;font-weight:620}
em{font:normal 57px/1 Serif;color:#df4700;letter-spacing:-1.9px}
p{margin:0;color:#564638;font-size:17px;letter-spacing:-.45px;font-weight:500}
svg,.fold,.fold:before,.fold:after{position:absolute;inset:0}
.fold{filter:drop-shadow(0 -3px 6px #9b3b001c)}
.fold:before,.fold:after{content:'';background:#ff791f url(data:image/png;base64,${paper}) center bottom/100% 660px;clip-path:polygon(0 67%,100% 100%,0 100%)}
.fold:after{transform:scaleX(-1);filter:brightness(1.08) drop-shadow(2px 4px 6px #88260080)}
</style>
<h1>Install <em>RumoMail</em></h1>
<p>Drag RumoMail to the Applications folder.</p>
<svg width="660" height="440" viewBox="0 0 660 440">
<path d="M240 218 C290 255 356 256 398 210" fill="none" stroke="#e75708" stroke-linecap="round" stroke-width="2.8" stroke-dasharray="4 8"/>
<g transform="translate(399 209) rotate(-37)">
<path d="M-10 -16 L30 0 L-10 16 L-4 0Z" fill="#ff751a"/>
<path d="M-10 16L-4 0H30Z" fill="#e64b00"/>
<path d="M-4 0L30 0L-5 3Z" fill="#fff4de"/>
</g>
</svg><div class="fold"></div>`;
const tmp = mkdtempSync(join(tmpdir(), "rumomail-art-"));
const chrome = await chromium.launch({ channel: "chrome" });
try {
  const files = [];
  for (const scale of [1, 2]) {
    const page = await chrome.newPage({
      viewport: { width: 660, height: 440 },
      deviceScaleFactor: scale,
    });
    await page.setContent(markup);
    await page.evaluate(() => document.fonts.ready);
    const file = join(tmp, String(scale));
    await page.screenshot({ path: file + ".png" });
    execFileSync("magick", [
      file + ".png",
      "-alpha",
      "off",
      "-units",
      "PixelsPerInch",
      "-density",
      String(scale * 72),
      "-compress",
      "LZW",
      file + ".tiff",
    ]);
    files.push(file + ".tiff");
  }
  execFileSync("tiffutil", [
    "-cathidpicheck",
    ...files,
    "-out",
    fileURLToPath(here("background.tiff")),
  ]);
} finally {
  await chrome.close();
  rmSync(tmp, { recursive: true, force: true });
}
