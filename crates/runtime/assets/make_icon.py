#!/usr/bin/env python3
"""Regenerate icon.ico from the game's own icon.

    python3 -I make_icon.py "<game folder>/icons/gc-cs-icon-128x128.png"

The game's gem with a "+" badge in the top-right corner, so the recompiled
build is told apart from the original. Each size is drawn on its own (the
badge is not just scaled down) so it stays readable at 16 px. Needs Pillow.
"""
import io
import os
import struct
import sys

from PIL import Image, ImageDraw

SIZES = [16, 24, 32, 48, 64, 128]
SS = 8  # supersampling for the badge


def badge(n):
    """The "+" badge for an n x n icon, as an RGBA layer."""
    big = n * SS
    layer = Image.new("RGBA", (big, big), (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)
    arm = 0.46 * big  # whole width of the plus
    thick = max(0.15 * big, 3 * SS)  # bar thickness
    edge = max(0.045 * big, 1.0 * SS)  # dark outline
    cx = big - arm / 2 - 0.02 * big
    cy = arm / 2 + 0.02 * big

    def plus(half, t, fill):
        d.rectangle([cx - half, cy - t / 2, cx + half, cy + t / 2], fill=fill)
        d.rectangle([cx - t / 2, cy - half, cx + t / 2, cy + half], fill=fill)

    plus(arm / 2 + edge, thick + 2 * edge, (24, 16, 8, 255))
    plus(arm / 2, thick, (255, 255, 255, 255))
    return layer.resize((n, n), Image.LANCZOS)


def icon(src, n):
    gem = src.resize((n, n), Image.LANCZOS)
    return Image.alpha_composite(gem, badge(n))


def ico(images):
    """An .ico holding every image as an embedded PNG (Vista and later)."""
    pngs = []
    for im in images:
        b = io.BytesIO()
        im.save(b, "PNG", optimize=True)
        pngs.append(b.getvalue())
    out = struct.pack("<HHH", 0, 1, len(images))
    offset = 6 + 16 * len(images)
    for im, data in zip(images, pngs):
        w = im.width if im.width < 256 else 0
        out += struct.pack("<BBBBHHII", w, w, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    return out + b"".join(pngs)


def main():
    src = Image.open(sys.argv[1]).convert("RGBA")
    here = os.path.dirname(os.path.abspath(__file__))
    images = [icon(src, n) for n in SIZES]
    with open(os.path.join(here, "icon.ico"), "wb") as f:
        f.write(ico(images))


if __name__ == "__main__":
    main()
