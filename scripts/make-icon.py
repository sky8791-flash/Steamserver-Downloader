#!/usr/bin/env python3
"""Generate the Steamserver-Downloader application icon.

The mark follows the product's own visual language (see UI-DESIGN.md): a paper
tile with ink and one accent colour. It must stay legible at 16 px, so it is
built from three shapes only — a tile, a chevron and a storage block.

Run from the repository root:

    python scripts/make-icon.py

Outputs (assets/):
    icon.svg             vector source for design edits
    icon-{16..512}.png   raster sizes used by the .ico and by docs
    app.ico              multi-size Windows icon embedded into the EXE
    icon-dark.png        dark-tile preview variant

Every raster is rendered at 8x and downsampled with LANCZOS, so edges are
anti-aliased without relying on font hinting or external assets.
"""

from __future__ import annotations

import io
import pathlib

from PIL import Image, ImageDraw

ROOT = pathlib.Path(__file__).resolve().parent.parent
ASSETS = ROOT / "assets"

# Palette taken from ui/main.slint (Skin) so the icon matches the app.
PAPER = (246, 247, 248, 255)        # light canvas
INK = (26, 33, 39, 255)             # light-theme body text
ACCENT = (43, 107, 124, 255)        # light-theme accent (青灰蓝)
EDGE = (225, 229, 232, 255)         # light-theme hairline
DARK_CANVAS = (19, 23, 27, 255)
DARK_INK = (233, 238, 242, 255)
DARK_ACCENT = (109, 177, 192, 255)

SIZES = (16, 24, 32, 48, 64, 128, 256, 512)
SUPERSAMPLE = 8

# Geometry on a 512-unit grid. Keeping the mark inside a 384-unit safe area
# leaves the same optical margin Windows uses for its own tile icons.
TILE_INSET = 16
TILE_RADIUS = 108

CHEVRON_TOP = 118
CHEVRON_BOTTOM = 226
CHEVRON_HALF_WIDTH = 104
CHEVRON_STROKE = 58

BLOCK_LEFT = 134
BLOCK_RIGHT = 378
BLOCK_TOP = 296
BLOCK_BOTTOM = 392
BLOCK_RADIUS = 22


def rounded_rect(draw: ImageDraw.ImageDraw, box, radius: float, fill) -> None:
    draw.rounded_rectangle(box, radius=radius, fill=fill)


def draw_mark(size: int, tile: tuple, ink: tuple, accent: tuple, edge: tuple) -> Image.Image:
    """Render one square icon at `size` with high-resolution supersampling.

    Detailed rendering keeps the rack slots and the exact spacing; below 48 px
    the slots average into grey noise, so the mark is simplified and scaled up
    to hold the same optical weight in the Windows taskbar.
    """
    detailed = size >= 48
    scale = SUPERSAMPLE
    canvas = size * scale
    unit = canvas / 512.0

    def u(value: float) -> float:
        return value * unit

    image = Image.new("RGBA", (canvas, canvas), (0, 0, 0, 0))
    draw = ImageDraw.Draw(image)

    # Tile. A hairline border keeps the paper tile from dissolving into a light
    # taskbar; on dark surfaces the tile itself supplies the contrast.
    rounded_rect(
        draw,
        (u(TILE_INSET), u(TILE_INSET), u(512 - TILE_INSET), u(512 - TILE_INSET)),
        u(TILE_RADIUS),
        tile,
    )
    draw.rounded_rectangle(
        (u(TILE_INSET), u(TILE_INSET), u(512 - TILE_INSET), u(512 - TILE_INSET)),
        radius=u(TILE_RADIUS),
        outline=edge,
        width=max(1, round(u(4))),
    )

    # Chevron: a download arrow reduced to its head, so 16 px still reads.
    if detailed:
        chevron_top, chevron_bottom = CHEVRON_TOP, CHEVRON_BOTTOM
        chevron_half, stroke_u = CHEVRON_HALF_WIDTH, CHEVRON_STROKE
        block_top, block_bottom = BLOCK_TOP, BLOCK_BOTTOM
        block_left, block_right = BLOCK_LEFT, BLOCK_RIGHT
    else:
        # Below 48 px the detailed spacing collapses into one blob. The mark is
        # redrawn to fill the safe area: a wider, heavier chevron and a shorter,
        # wider block keep the gap and the silhouette at 16 px.
        chevron_top, chevron_bottom = 86, 218
        chevron_half, stroke_u = 108, 62
        block_top, block_bottom = 286, 386
        block_left, block_right = 126, 386
    stroke = u(stroke_u)
    centre_x = u(256)
    draw.line(
        [
            (centre_x - u(chevron_half), u(chevron_top)),
            (centre_x, u(chevron_bottom)),
            (centre_x + u(chevron_half), u(chevron_top)),
        ],
        fill=accent,
        width=round(stroke),
        joint="curve",
    )
    # Round the two free ends; Pillow only rounds joins, not caps.
    radius = stroke / 2
    for x in (centre_x - u(chevron_half), centre_x + u(chevron_half)):
        draw.ellipse(
            (x - radius, u(chevron_top) - radius, x + radius, u(chevron_top) + radius),
            fill=accent,
        )

    # Storage block: the destination of the download, drawn in ink so the mark
    # stays readable when the tile is shown small or on a printed page.
    rounded_rect(
        draw,
        (u(block_left), u(block_top), u(block_right), u(block_bottom)),
        u(BLOCK_RADIUS),
        ink,
    )
    if detailed:
        # Two slots suggest a server rack. They are pure paper cut-outs, so they
        # vanish cleanly at 16 px instead of turning into grey noise.
        slot_height = u(16)
        slot_gap = u(26)
        slot_left = u(BLOCK_LEFT + 34)
        slot_right = u(BLOCK_RIGHT - 34)
        slot_top = u(BLOCK_TOP + 30)
        for index in range(2):
            top = slot_top + index * (slot_height + slot_gap)
            rounded_rect(
                draw,
                (slot_left, top, slot_right, top + slot_height),
                slot_height / 2,
                tile,
            )
    return image.resize((size, size), Image.LANCZOS)


def write_ico(path: pathlib.Path, images: dict[int, Image.Image], sizes: list[int]) -> None:
    """Write a multi-image .ico from per-size renders.

    Pillow's own ICO writer regenerates every entry from one bitmap, which would
    throw away the size-specific geometry above. Writing the container directly
    keeps each entry as its own PNG, matching what modern Windows expects.
    """
    import struct

    entries = [(size, images[size]) for size in sorted(sizes)]
    header = struct.pack("<HHH", 0, 1, len(entries))
    payload = bytearray()
    directory = bytearray()
    offset = 6 + 16 * len(entries)
    for size, image in entries:
        buffer = io.BytesIO()
        image.save(buffer, format="PNG")
        data = buffer.getvalue()
        directory += struct.pack(
            "<BBBBHHII",
            0 if size >= 256 else size,
            0 if size >= 256 else size,
            0,
            0,
            1,
            32,
            len(data),
            offset,
        )
        payload += data
        offset += len(data)
    path.write_bytes(header + directory + bytes(payload))


def build_icon() -> pathlib.Path:
    ASSETS.mkdir(parents=True, exist_ok=True)

    raster: dict[int, Image.Image] = {}
    for size in SIZES:
        image = draw_mark(size, PAPER, INK, ACCENT, EDGE)
        image.save(ASSETS / f"icon-{size}.png")
        raster[size] = image

    # A dark-tile variant documents how the mark behaves on a dark surface and
    # is useful for README headers; Windows itself uses the paper tile.
    dark = draw_mark(256, DARK_CANVAS, DARK_INK, DARK_ACCENT, (39, 46, 54, 255))
    dark.save(ASSETS / "icon-dark.png")

    ico_path = ASSETS / "app.ico"
    ico_sizes = [16, 24, 32, 48, 64, 128, 256]
    write_ico(ico_path, raster, ico_sizes)
    return ico_path


def build_svg() -> pathlib.Path:
    svg = f"""<!-- Steamserver-Downloader icon. Generated to match scripts/make-icon.py. -->
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512" width="512" height="512">
  <rect x="{TILE_INSET}" y="{TILE_INSET}" width="{512 - 2 * TILE_INSET}" height="{512 - 2 * TILE_INSET}"
        rx="{TILE_RADIUS}" fill="rgb(246,247,248)" stroke="rgb(225,229,232)" stroke-width="4"/>
  <path d="M {256 - CHEVRON_HALF_WIDTH} {CHEVRON_TOP} L 256 {CHEVRON_BOTTOM} L {256 + CHEVRON_HALF_WIDTH} {CHEVRON_TOP}"
        fill="none" stroke="rgb(43,107,124)" stroke-width="{CHEVRON_STROKE}"
        stroke-linecap="round" stroke-linejoin="round"/>
  <rect x="{BLOCK_LEFT}" y="{BLOCK_TOP}" width="{BLOCK_RIGHT - BLOCK_LEFT}" height="{BLOCK_BOTTOM - BLOCK_TOP}"
        rx="{BLOCK_RADIUS}" fill="rgb(26,33,39)"/>
  <rect x="{BLOCK_LEFT + 34}" y="{BLOCK_TOP + 30}" width="{BLOCK_RIGHT - BLOCK_LEFT - 68}" height="16"
        rx="8" fill="rgb(246,247,248)"/>
  <rect x="{BLOCK_LEFT + 34}" y="{BLOCK_TOP + 72}" width="{BLOCK_RIGHT - BLOCK_LEFT - 68}" height="16"
        rx="8" fill="rgb(246,247,248)"/>
</svg>
"""
    path = ASSETS / "icon.svg"
    path.write_text(svg, encoding="utf-8")
    return path


def main() -> None:
    ico = build_icon()
    svg = build_svg()
    print(f"wrote {svg.relative_to(ROOT)}")
    for size in SIZES:
        print(f"wrote assets/icon-{size}.png")
    print(f"wrote {ico.relative_to(ROOT)} ({ico.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
