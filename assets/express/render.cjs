const { chromium } = require("../../website/node_modules/playwright-core");
const { pathToFileURL } = require("node:url");
(async () => {
  const browser = await chromium.launch({ channel: "chrome" });
  try {
    const page = await browser.newPage({
      viewport: { width: 1200, height: 630 },
    });
    for (const name of [
      "templates/launch",
      "templates/search",
      "templates/guides",
      "templates/release",
      "templates/setup",
      "templates/inbox",
      "guide",
    ]) {
      await page.goto(pathToFileURL(process.cwd() + "/" + name + ".html").href);
      await page.evaluate(async () => {
        await document.fonts.ready;
        await Promise.all([...document.images].map((x) => x.decode()));
      });
      if (name != "guide") {
        await page.screenshot({ path: name + ".png" });
        if (name !== "templates/launch") {
          for (const [format, height] of [
            ["square", 1080],
            ["portrait", 1350],
          ]) {
            await page.setViewportSize({ width: 1080, height });
            await page.screenshot({ path: name + "-" + format + ".png" });
          }
          await page.setViewportSize({ width: 1200, height: 630 });
        }
        continue;
      }
      console.log(
        await page.evaluate(() =>
          [...document.querySelectorAll("section")].map((s) => [
            s.dataset.title,
            Math.round(
              s.lastElementChild.getBoundingClientRect().top -
                s.lastElementChild.previousElementSibling.getBoundingClientRect()
                  .bottom,
            ),
          ]),
        ),
      );
      await page.pdf({
        path: "Romail-Express.pdf",
        preferCSSPageSize: true,
        printBackground: true,
        tagged: true,
      });
    }
  } finally {
    await browser.close();
  }
})();
