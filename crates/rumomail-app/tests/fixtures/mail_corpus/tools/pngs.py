"""Small, valid PNGs for the corpus's inline images (R7).

Pure standard library: a line chart, a bar chart and a word-mark-like logo,
drawn into RGBA rows and written with zlib. Deterministic output.
"""
import struct
import zlib


def _png(width, height, pixel):
    rows = bytearray()
    for y in range(height):
        rows.append(0)
        for x in range(width):
            rows.extend(pixel(x, y))

    def chunk(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF))

    ihdr = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr)
            + chunk(b"IDAT", zlib.compress(bytes(rows), 9)) + chunk(b"IEND", b""))


BG = (255, 255, 255, 255)
GRID = (226, 230, 236, 255)
INK = (52, 101, 214, 255)
SPIKE = (214, 69, 65, 255)


def latency_chart():
    """240x120: a week of latency with a spike on the second day."""
    w, h = 240, 120
    values = [30, 92, 34, 31, 29, 33, 28]

    def y_of(x):
        t = x / (w - 1) * (len(values) - 1)
        i = min(int(t), len(values) - 2)
        f = t - i
        v = values[i] * (1 - f) + values[i + 1] * f
        return h - 12 - int(v)

    def pixel(x, y):
        line = y_of(x)
        if abs(y - line) <= 1:
            return SPIKE if 30 < x < 80 else INK
        if y > line and y < h - 12:
            return (232, 239, 252, 255)
        if y % 24 == 0 or y == h - 12:
            return GRID
        return BG

    return _png(w, h, pixel)


def accounts_chart():
    """240x120: bars per account."""
    w, h = 240, 120
    bars = [40, 78, 55, 25]

    def pixel(x, y):
        slot = x // 60
        inner = x % 60
        top = h - 12 - bars[slot]
        if 14 <= inner < 46 and top <= y < h - 12:
            return INK if slot != 1 else SPIKE
        if y % 24 == 0 or y == h - 12:
            return GRID
        return BG

    return _png(w, h, pixel)


def logo():
    """128x40: a rounded mark and three bars of 'text'."""
    w, h = 128, 40

    def pixel(x, y):
        dx, dy = x - 20, y - 20
        if dx * dx + dy * dy <= 14 * 14:
            return INK
        if 42 <= x < 120 and (12 <= y < 18 or 22 <= y < 28) and not (x > 100 and y >= 22):
            return (60, 64, 72, 255)
        return (0, 0, 0, 0)

    return _png(w, h, pixel)


def screenshot():
    """64x40: a window with a title bar."""
    def pixel(x, y):
        if y < 8:
            return (220, 222, 226, 255)
        return (250, 250, 251, 255) if (x // 8 + y // 8) % 2 else (240, 242, 245, 255)

    return _png(64, 40, pixel)
