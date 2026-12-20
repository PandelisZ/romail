import sitemap from "@astrojs/sitemap";
import { defineConfig } from "astro/config";

export default defineConfig({
  site: "https://pandelisz.github.io",
  integrations: [sitemap()],
  base: "/romail/",
});
