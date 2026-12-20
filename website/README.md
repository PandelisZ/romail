# Romail website

From this directory, use Node 24 and run `npm ci`, then `npm run dev`.
Run `npm run build && npm run preview` to check the production site at
`/romail/`. Keep the parent repository available during the build. Astro
imports the app artwork, demo screenshots and release version directly.

The Website workflow publishes to https://pandelisz.github.io/romail/
on changes to the site or its inputs on main. GitHub Pages must use
GitHub Actions as its source. The download uses the release convention
`vX.Y.Z/Romail-X.Y.Z.dmg` for the first version in appcast.xml. The refreshed 0.2.1 installer adds the suffix `-orange`.

## Updating What’s new

Run `npm run check:releases` from this folder with GitHub CLI installed.
It compares the changelog with public, stable GitHub releases, checking
version coverage, UTC dates, duplicates and screenshot files. The site
build itself needs no GitHub access.

For a new release, prepend one entry to `src/changelog.json`. Use the GitHub
publication date, a benefit-led title, a short explanation of how to try it
and a few concrete changes. Skip internal tooling and unreleased changes.
Add a real screenshot from the matching version using sample accounts only.
Save it under `docs/screenshots/` in the repository, import it in
`src/pages/changelog.astro` and add the filename to the sources map.
Use a descriptive alt text and keep old screenshots intact.

Run the check and `npm run build`. In the preview, test
`/romail/changelog/#vX.Y.Z`, screenshot zoom, and navigation back to
the homepage at desktop and phone widths. The daily Codex check uses
the same procedure. If there is no new release, no edits are needed.

## Search and link previews

`src/Metadata.astro` renders each page’s canonical URL, Open Graph and X
cards, and JSON-LD into the initial HTML. Keep the app facts in sync with
the visible copy. The release feed supplies the version, download URL and
macOS minimum for the site and the plain-text guide at `/romail/llms.txt`.
The generated sitemap is at `/romail/sitemap-index.xml`.

Run `npm run cards` with Google Chrome installed to regenerate the six Express
1200 × 630 JPEGs from local artwork, screenshots and fonts. Review and
commit the files in `src/cards/`. Astro fingerprints the URLs, so changing
the artwork also changes the image URL. The Pages build uses those files
and needs no browser.

## Updating the guides

Edit `src/guides.ts` to add a guide or revise its instructions. Keep published
slugs stable, link to a related guide by slug and use screenshots with sample
mail. Check the steps against the published Mac release. The Gmail setup
walkthrough lives separately in `src/pages/gmail-setup.astro`.

The build generates the guide pages, search list, structured data and links
in `llms.txt`. Check the guide links with JavaScript disabled, then enable it
to test search and screenshot zoom.
