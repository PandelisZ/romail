import { guides } from "../guides";
import type { APIRoute } from "astro";
import { minimum, release, repo, version } from "../release";

export const GET: APIRoute = ({ site }) => {
  const home = new URL(import.meta.env.BASE_URL, site).href;
  const text = `# Romail

> Romail is a free, open-source Gmail client for Mac. It combines multiple Gmail accounts, searches synced mail offline and supports keyboard shortcuts, snoozing and scheduled sending.

The published Mac download is version ${version} for Apple silicon and macOS ${minimum} or later. Source builds may have different requirements.

## Product

- [Romail](${home}): Features, screenshots, keyboard demo and download.
- [Gmail setup](${home}gmail-setup/): Google app passwords, multiple accounts and sign-in troubleshooting.
- [Privacy](${home}#privacy): Local storage, Keychain and remote images.
- [Optional AI](${home}#ai): Roder integration and provider access.
- [Offline use](${home}#offline): Which actions need Romail running or online.

## Romail guides

- [All guides](${home}docs/)
${guides.map((g) => `- [${g.title}](${home}docs/${g.slug}/): ${g.summary}`).join("\n")}

## Releases and documentation

- [Changelog](${home}changelog/): Published features by version and date.
- [Mac release ${version}](${release}): Installer and release notes.
- [Compatibility](${repo}#limitations): Known limitations and testing scope.
- [User guide](${repo}/blob/main/docs/GUIDE.md): Account setup, shortcuts and optional integrations.
- [Source code](${repo}): Rust and GPUI implementation under the MIT licence.
`;
  return new Response(text, {
    headers: { "Content-Type": "text/plain; charset=utf-8" },
  });
};
