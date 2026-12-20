# Romail website

From this directory, use Node 24 and run `npm ci`, then `npm run dev`.
Run `npm run build && npm run preview` to check the production site at
`/romail/`. Keep the parent repository available during the build. Astro
imports the app artwork, demo screenshots and release version directly.

The Website workflow publishes to https://pandelisz.github.io/romail/
on changes to the site or its inputs on main. GitHub Pages must use
GitHub Actions as its source. The download uses the release convention
`vX.Y.Z/Romail-X.Y.Z.dmg` for the first version in appcast.xml.
