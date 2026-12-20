# Romail Express B

Use the ten-line wordmark in `marks/express-black.svg` or `marks/express-paper.svg`.
The compact variant omits the lines. The app keeps its existing paper envelope.

The editable handbook is `guide.html`. To render all graphics and the PDF, install
Chrome, then run these commands from the repository root.

```sh
cd website
npm ci
npm run cards
cd ../assets/express
node render.cjs
```

The site uses six JPEGs from `website/src/cards/`. Commit these after changing
the HTML templates. The handbook renderer also produces square and portrait PNGs
for the five feature layouts. Open `guide.html` after rendering for the complete
illustrated edition. The PDF and PNG exports are local build outputs.

See [the photography guide](generation.md) for prompt recipes. Keep real app
screens in product illustrations. The fonts and their licences are in `fonts/`.
To regenerate the SVGs from Archivo, run `python3 wordmark.py` in this directory
with fonttools and brotli installed.
