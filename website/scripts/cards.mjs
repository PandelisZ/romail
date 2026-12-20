// Render share cards with the site's fonts, native artwork and real demo mail.
// Run from website/ with Google Chrome installed. No remote requests.
import { chromium } from "playwright-core";
import { mkdirSync, readFileSync } from "node:fs";

const uri = (path, type = "image/png") =>
  "data:" + type + ";base64," + readFileSync(path).toString("base64");
const font = (path) => uri("node_modules/" + path, "font/woff2");
const icon = uri("../assets/app-icon/AppIcon-1024.png");
const paper = uri("../assets/app-icon/Romail.icon/Assets/paper.png");
const inbox = uri("../docs/screenshots/theme/dark-on-dark-inbox.png");
const layout = `
@font-face { font-family: DM; src: url(${font("@fontsource-variable/dm-sans/files/dm-sans-latin-wght-normal.woff2")}); font-weight:100 1000 }
@font-face { font-family: Instrument; src:url(${font("@fontsource/instrument-serif/files/instrument-serif-latin-400-italic.woff2")}) }
body{margin:0;font-family:DM;color:#211910;background:#ff791f;overflow:hidden}
.brand{position:absolute;left:60px;top:58px;display:flex;align-items:center;gap:7px;font-weight:760;letter-spacing:-4px;font-size:60px}
.brand img{width:93px;filter:drop-shadow(0 4px 7px #80210038)}
h1{position:absolute;top:190px;left:70px;margin:0;font-size:124px;letter-spacing:-.079em;font-weight:630;line-height:1}
em{display:block;font:normal 145px/.96 Instrument;letter-spacing:-.035em;color:#fffaf2}
p{position:absolute;left:76px;bottom:65px;font-size:36px;font-weight:550;letter-spacing:-1.5px;margin:0}
.inbox{position:absolute;left:628px;top:103px;width:860px;border-radius:20px;box-shadow:0 16px 48px #71220055}
.back,.pocket{position:absolute;top:315px;left:569px;width:800px;height:440px}
.back{background:#a93200;border-radius:36px}
.pocket{filter:drop-shadow(0 -8px 18px #6a250054)}
.pocket:before{content:'';position:absolute;inset:0;background:url(${paper}) center bottom/100% 410%;clip-path:polygon(0 0,50% 58%,100% 0,100% 100%,0 100%);border-radius:28px}
.setup{background:#fffaf2}
.setup h1{font-size:132px}
.setup em{color:#df4700;font-size:154px}
.big{position:absolute;width:618px;top:6px;right:2px;filter:drop-shadow(0 18px 18px #7d2f0026)}
.log{background:#211910;color:#fffaf2}
.log em{color:#ff791f;font-size:170px}
.log h1{font-size:138px;top:186px}
.stack{position:absolute;inset:0}
.stack img{position:absolute;width:500px;left:530px;top:26px;filter:drop-shadow(6px 18px 16px #32170055)}
.stack img:nth-child(2){left:608px;top:65px}
.stack img:nth-child(3){left:686px;top:104px}
`;
const cards = {
  docs: `<h1>Romail<em>guides.</em></h1><p>Gmail for Mac</p><img class="inbox" src="${inbox}">`,
  setup: `<h1>Gmail<em>setup.</em></h1><p>Getting started on Mac</p><img class="big" src="${icon}">`,
  home: `<h1>Fast mail.<em>Full focus.</em></h1><p>Gmail for Mac</p>
    <div class="back"></div><img class="inbox" src="${inbox}"><div class="pocket"></div>`,
  log: `<h1>What’s<em>new.</em></h1><p>Release notes</p>
    <div class="stack">${`<img src="${icon}">`.repeat(3)}</div>`,
};
mkdirSync("src/cards", { recursive: true });
const browser = await chromium.launch({ channel: "chrome" });
try {
  for (const [name, body] of Object.entries(cards)) {
    const page = await browser.newPage({
      viewport: { width: 1200, height: 630 },
    });
    await page.setContent(
      `<!doctype html><meta charset="utf-8"><style>${layout}</style><body class="${name}"><div class="brand"><img src="${icon}">Romail</div>${body}</body>`,
    );
    await page.evaluate(async () => {
      await document.fonts.ready;
      await Promise.all(Array.from(document.images, (img) => img.decode()));
    });
    await page.screenshot({ path: "src/cards/" + name + ".jpg", quality: 94 });
    await page.close();
  }
} finally {
  await browser.close();
}
