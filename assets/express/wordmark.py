"""Build the RumoMail SVGs with Python, fonttools and brotli."""
from pathlib import Path
from fontTools.ttLib import TTFont
from fontTools.varLib.instancer import instantiateVariableFont
from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.pens.boundsPen import BoundsPen

font = instantiateVariableFont(TTFont("fonts/archivo.woff2"), {"wdth": 90, "wght": 900})
glyphs = font.getGlyphSet()
cmap = font.getBestCmap()
tracking = {"R": -37, "u": -29, "m": -28, "o": -42, "M": -34, "a": -13, "i": -32, "l": 0}


def stem(bottom, top):
    """Walk up the actual sloping left edge of the R, including all ten lines."""
    x0, baseline = bottom
    x1, cap = top
    assert baseline == 0 and cap < 0 and x1 > x0
    height = baseline - cap
    left = x0 - height * 0.73
    count = 10
    pitch = height / (count - 0.32)
    width = pitch * 0.68

    def edge(y):
        return (x0 + (x1 - x0) * (y - baseline) / (cap - baseline), y)

    for i in range(count):
        lower = baseline - i * pitch
        upper = lower - width
        if i:
            yield edge(lower)
        # Flush outside edges. Fan the tips evenly across the same height
        # as the stem. No overlapping shapes or seams at the join.
        tip = baseline - i * (height - width * 0.12) / (count - 1)
        yield (left, tip)
        yield (left, cap if i == count - 1 else tip - width * 0.12)
        yield top if i == count - 1 else edge(upper)


class ExpressPen(TransformPen):
    def moveTo(self, point):
        self.start = point
        super().moveTo(point)

    def lineTo(self, point):
        if self.first:
            self.first = False
            for p in stem(self._transformation.transformPoint(self.start),
                          self._transformation.transformPoint(point)):
                self._outPen.lineTo(p)
        else:
            super().lineTo(point)


for fast in (False, True):
    path = SVGPathPen(glyphs, ntos=lambda n: str(round(n, 4)))
    bounds = BoundsPen(glyphs)
    x = 0
    for char in "RumoMail":
        glyph = glyphs[cmap[ord(char)]]
        for target in (path, bounds):
            pen = ExpressPen(target, (1, 0, 0.095, -1, x, 0))
            pen.first = fast and char == "R"
            glyph.draw(pen)
        x += glyph.width + tracking[char]
    l, t, r, b = bounds.bounds
    box = " ".join(str(round(n, 4)) for n in (l, t, r-l, b-t))
    for shade, color in [("black", "#100F0D"), ("paper", "#FFFAF2")]:
        name = "express" if fast else "rumomail"
        Path(f"marks/{name}-{shade}.svg").write_text(
            f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{box}" '
            f'fill="{color}" role="img" aria-label="RumoMail">'
            f'<path d="{path.getCommands()}"/></svg>\n')
