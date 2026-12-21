#!/usr/bin/env python3
"""Draw RumoMail's placeholder app icon (a white envelope on a blue rounded
square) as a 1024x1024 PNG, with nothing but the standard library.

usage: make-icon.py <out.png>
"""
import struct
import sys
import zlib

SIZE = 1024


def rounded(x, y, x0, y0, x1, y1, r):
    """Coverage (0..1) of the rounded rectangle at pixel (x, y)."""
    if x < x0 or x > x1 or y < y0 or y > y1:
        return 0.0
    cx = min(max(x, x0 + r), x1 - r)
    cy = min(max(y, y0 + r), y1 - r)
    d = ((x - cx) ** 2 + (y - cy) ** 2) ** 0.5
    return max(0.0, min(1.0, r - d + 0.5))


def segment(x, y, ax, ay, bx, by, width):
    """Coverage of a line segment with round caps."""
    dx, dy = bx - ax, by - ay
    t = ((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)
    t = max(0.0, min(1.0, t))
    d = ((x - ax - t * dx) ** 2 + (y - ay - t * dy) ** 2) ** 0.5
    return max(0.0, min(1.0, width / 2 - d + 0.5))


def pixel(x, y):
    plate = rounded(x, y, 100, 100, 924, 924, 185)
    if plate == 0.0:
        return (0, 0, 0, 0)
    t = (y - 100) / 824
    r, g, b = (int(74 - 36 * t), int(134 - 54 * t), int(232 - 40 * t))
    paper = rounded(x, y, 252, 342, 772, 682, 44)
    if paper > 0:
        flap = max(
            segment(x, y, 276, 372, 512, 548, 30),
            segment(x, y, 748, 372, 512, 548, 30),
        )
        ink = (r, g, b)
        white = (246, 248, 252)
        mixed = tuple(int(white[i] * (1 - flap) + ink[i] * flap) for i in range(3))
        r, g, b = (int(c * (1 - paper) + m * paper) for c, m in zip((r, g, b), mixed))
    return (r, g, b, int(255 * plate))


def main():
    out = sys.argv[1]
    raw = bytearray()
    for y in range(SIZE):
        raw.append(0)
        for x in range(SIZE):
            raw.extend(pixel(x, y))

    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

    png = b"\x89PNG\r\n\x1a\n"
    png += chunk(b"IHDR", struct.pack(">IIBBBBB", SIZE, SIZE, 8, 6, 0, 0, 0))
    png += chunk(b"IDAT", zlib.compress(bytes(raw), 6))
    png += chunk(b"IEND", b"")
    with open(out, "wb") as handle:
        handle.write(png)


if __name__ == "__main__":
    main()
