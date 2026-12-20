// Render from the same Express B templates as the handbook.
import { chromium } from "playwright-core";
import { fileURLToPath } from "node:url";
import { mkdirSync } from "node:fs";

const output = new URL("../src/cards/", import.meta.url);
mkdirSync(output, { recursive: true });
const templates = {
  home: "launch",
  docs: "guides",
  log: "release",
  setup: "setup",
  search: "search",
  inbox: "inbox",
};
const browser = await chromium.launch({ channel: "chrome" });
try {
  const page = await browser.newPage({
    viewport: { width: 1200, height: 630 },
  });
  for (const [name, template] of Object.entries(templates)) {
    const src = new URL(
      `../../assets/express/templates/${template}.html`,
      import.meta.url,
    );
    await page.goto(src.href);
    await page.evaluate(async () => {
      await document.fonts.ready;
      await Promise.all(Array.from(document.images, (img) => img.decode()));
      if (!document.fonts.check("italic 900 100px Archivo"))
        throw Error("Missing display font");
    });
    await page.screenshot({
      path: fileURLToPath(new URL(name + ".jpg", output)),
      quality: 94,
    });
  }
} finally {
  await browser.close();
}
