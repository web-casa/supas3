#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-or-later
"""Draws the supaS3 Concept C (Twin-Rail Kinetic Transfer) icon and writes the
files the desktop packages use:

    python3 packaging/icons/make-icons.py

Needs Pillow (with optional numpy for fast gradients; falls back cleanly to
pure Pillow). The outputs are committed; rerun only when the icon changes.
"""
from __future__ import annotations

import math
from pathlib import Path
from PIL import Image, ImageChops, ImageDraw, ImageFilter

HERE = Path(__file__).resolve().parent
SIZE = 1024
SCALE = 2  # 2048x2048 supersampled canvas -> crisp Lanczos downsample to 1024
SIDE = SIZE * SCALE

# Canonical Concept C geometry in 64x64 coordinate space (mapped into 896x896 tile)
TILE_ORIGIN = 64
TILE_SIZE = 896
TILE_RADIUS = 204
MARK_ORIGIN = 172
MARK_SCALE = 10.625  # 64 * 10.625 = 680px centered inside 1024px canvas


def _lerp(a: float, b: float, t: float) -> float:
    return a + (b - a) * t


def _quad_bezier(p0: tuple[float, float], p1: tuple[float, float], p2: tuple[float, float], steps: int = 16):
    pts = []
    for i in range(1, steps + 1):
        t = i / steps
        u = 1.0 - t
        x = u * u * p0[0] + 2 * u * t * p1[0] + t * t * p2[0]
        y = u * u * p0[1] + 2 * u * t * p1[1] + t * t * p2[1]
        pts.append((x, y))
    return pts


def _to_canvas(x: float, y: float) -> tuple[float, float]:
    return (
        (MARK_ORIGIN + x * MARK_SCALE) * SCALE,
        (MARK_ORIGIN + y * MARK_SCALE) * SCALE,
    )


def _chevron_polygon(mirror: bool = False) -> list[tuple[float, float]]:
    """Returns exact Concept C chevron vertices in supersampled canvas pixels."""
    def pt(x: float, y: float) -> tuple[float, float]:
        return (64.0 - x, y) if mirror else (x, y)

    # Exact path matching brand mark SVG:
    # M 9 14.5 H 17.5 L 29.2 28.8 Q 30.2 30.0 30.2 32.0 Q 30.2 34.0 29.2 35.2
    # L 17.5 49.5 H 9 V 43.2 L 18.2 32.0 L 9 20.8 Z
    raw: list[tuple[float, float]] = [
        pt(9.0, 14.5),
        pt(17.5, 14.5),
        pt(29.2, 28.8),
    ]
    raw.extend(_quad_bezier(pt(29.2, 28.8), pt(30.2, 30.0), pt(30.2, 32.0), 14))
    raw.extend(_quad_bezier(pt(30.2, 32.0), pt(30.2, 34.0), pt(29.2, 35.2), 14))
    raw.extend([
        pt(17.5, 49.5),
        pt(9.0, 49.5),
        pt(9.0, 43.2),
        pt(18.2, 32.0),
        pt(9.0, 20.8),
    ])
    return [_to_canvas(x, y) for x, y in raw]


def _make_vertical_gradient(
    width: int,
    height: int,
    stops: list[tuple[float, tuple[int, int, int, int]]],
) -> Image.Image:
    strip = Image.new("RGBA", (1, height))
    px = strip.load()
    for y in range(height):
        t = y / max(1, height - 1)
        for i in range(len(stops) - 1):
            t0, c0 = stops[i]
            t1, c1 = stops[i + 1]
            if t <= t1 or i == len(stops) - 2:
                local = 0.0 if t1 == t0 else max(0.0, min(1.0, (t - t0) / (t1 - t0)))
                px[0, y] = tuple(int(round(_lerp(c0[k], c1[k], local))) for k in range(4))
                break
    return strip.resize((width, height), Image.BILINEAR)


def _make_radial_glow(size: int, color: tuple[int, int, int], max_alpha: int, radius_frac: float) -> Image.Image:
    # Build at 256x256 and upsample smoothly for instant execution.
    low = 256
    img = Image.new("RGBA", (low, low), (0, 0, 0, 0))
    px = img.load()
    cx = low * 0.5
    cy = low * 0.52
    r_max = low * radius_frac
    for y in range(low):
        dy = y - cy
        for x in range(low):
            dx = x - cx
            d = math.hypot(dx, dy) / r_max
            if d < 1.0:
                falloff = (1.0 - d) ** 2.1
                px[x, y] = (color[0], color[1], color[2], int(round(max_alpha * falloff)))
    return img.resize((size, size), Image.BICUBIC)


def draw() -> Image.Image:
    canvas = Image.new("RGBA", (SIDE, SIDE), (0, 0, 0, 0))

    # 1. macOS squircle tile mask
    x0 = TILE_ORIGIN * SCALE
    x1 = (TILE_ORIGIN + TILE_SIZE) * SCALE
    rad = TILE_RADIUS * SCALE
    tile_mask = Image.new("L", (SIDE, SIDE), 0)
    ImageDraw.Draw(tile_mask).rounded_rectangle([x0, x0, x1, x1], radius=rad, fill=255)

    # 2. Obsidian-graphite vertical gradient base
    bg_grad = _make_vertical_gradient(
        SIDE,
        SIDE,
        [
            (0.0, (34, 32, 43, 255)),     # #22202B
            (0.45, (19, 18, 25, 255)),    # #131219
            (1.0, (10, 9, 14, 255)),      # #0A090E
        ],
    )
    tile = Image.new("RGBA", (SIDE, SIDE), (0, 0, 0, 0))
    tile.paste(bg_grad, (0, 0), tile_mask)

    # 3. Warm subtle radial orange aura inside the tile
    glow = _make_radial_glow(SIDE, (249, 115, 22), max_alpha=64, radius_frac=0.40)
    glow_clipped = Image.new("RGBA", (SIDE, SIDE), (0, 0, 0, 0))
    glow_clipped.paste(glow, (0, 0), tile_mask)
    tile = Image.alpha_composite(tile, glow_clipped)

    # 4. Crisp subtle top-lit rim bevel
    rim_mask = Image.new("L", (SIDE, SIDE), 0)
    rim_draw = ImageDraw.Draw(rim_mask)
    inset = 3 * SCALE
    rim_draw.rounded_rectangle(
        [x0 + inset, x0 + inset, x1 - inset, x1 - inset],
        radius=rad - inset,
        outline=255,
        width=6 * SCALE,
    )
    rim_grad = _make_vertical_gradient(
        SIDE,
        SIDE,
        [
            (0.0, (255, 255, 255, 62)),
            (0.24, (255, 255, 255, 16)),
            (1.0, (0, 0, 0, 128)),
        ],
    )
    rim_layer = Image.new("RGBA", (SIDE, SIDE), (0, 0, 0, 0))
    rim_layer.paste(rim_grad, (0, 0), rim_mask)
    tile = Image.alpha_composite(tile, rim_layer)

    # 5. Concept C Twin-Rail Chevrons (left titanium white, right vibrant orange gradient)
    left_poly = _chevron_polygon(mirror=False)
    right_poly = _chevron_polygon(mirror=True)

    # Soft drop shadow under both chevrons
    shadow_mask = Image.new("L", (SIDE, SIDE), 0)
    sd = ImageDraw.Draw(shadow_mask)
    dy = int(18 * SCALE)
    sd.polygon([(x, y + dy) for x, y in left_poly], fill=145)
    sd.polygon([(x, y + dy) for x, y in right_poly], fill=145)
    shadow_mask = shadow_mask.filter(ImageFilter.GaussianBlur(radius=22 * SCALE))
    shadow_layer = Image.new("RGBA", (SIDE, SIDE), (0, 0, 0, 255))
    shadow_layer.putalpha(ImageChops.multiply(shadow_mask, tile_mask))
    tile = Image.alpha_composite(tile, shadow_layer)

    # Left chevron: crisp titanium white with subtle metallic top-to-bottom sheen
    left_mask = Image.new("L", (SIDE, SIDE), 0)
    ImageDraw.Draw(left_mask).polygon(left_poly, fill=255)
    left_grad = _make_vertical_gradient(
        SIDE,
        SIDE,
        [
            (0.25, (255, 255, 255, 255)),
            (0.80, (238, 238, 244, 255)),
        ],
    )
    left_layer = Image.new("RGBA", (SIDE, SIDE), (0, 0, 0, 0))
    left_layer.paste(left_grad, (0, 0), left_mask)
    tile = Image.alpha_composite(tile, left_layer)

    # Right chevron: vibrant orange gradient (#FB923C -> #F97316 -> #EA580C)
    right_mask = Image.new("L", (SIDE, SIDE), 0)
    ImageDraw.Draw(right_mask).polygon(right_poly, fill=255)
    right_grad = _make_vertical_gradient(
        SIDE,
        SIDE,
        [
            (0.25, (251, 146, 60, 255)),  # #FB923C
            (0.54, (249, 115, 22, 255)),  # #F97316
            (0.82, (234, 88, 12, 255)),   # #EA580C
        ],
    )
    right_layer = Image.new("RGBA", (SIDE, SIDE), (0, 0, 0, 0))
    right_layer.paste(right_grad, (0, 0), right_mask)
    tile = Image.alpha_composite(tile, right_layer)

    canvas = Image.alpha_composite(canvas, tile)
    return canvas.resize((SIZE, SIZE), Image.LANCZOS)


def main() -> None:
    icon = draw()
    icon.save(HERE / "supas3-1024.png", optimize=True)
    icon.resize((256, 256), Image.LANCZOS).save(HERE / "supas3-256.png", optimize=True)
    icon.save(
        HERE / "supas3.ico",
        sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)],
    )


if __name__ == "__main__":
    main()
