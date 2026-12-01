"""Turns `tmux capture-pane -e` snapshots into terminal-window PNG frames."""

from __future__ import annotations

import re
import subprocess
import unicodedata
from dataclasses import dataclass, field
from functools import lru_cache
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

FONT_DIR = Path("/usr/share/fonts/truetype")
FONT_REGULAR = FONT_DIR / "jetbrains-mono/JetBrainsMono-Regular.ttf"
FONT_BOLD = FONT_DIR / "jetbrains-mono/JetBrainsMono-Bold.ttf"
FONT_CJK = FONT_DIR / "wqy/wqy-zenhei.ttc"
FONT_SYMBOLS = FONT_DIR / "dejavu/DejaVuSansMono.ttf"

FONT_SIZE = 15
CELL_W = 9
CELL_H = 19
PAD_X = 14
PAD_Y = 10
TITLE_H = 30

BG = (17, 19, 27)
FG = (205, 211, 222)
TITLE_BG = (28, 31, 42)
TITLE_FG = (128, 135, 152)

# A dark palette for the 16 named colors (terminal themes differ; this one reads well
# against BG and keeps the brand blue → magenta → red recognizable).
ANSI = [
    (40, 44, 56), (232, 84, 98), (114, 214, 140), (236, 196, 104),
    (82, 139, 255), (199, 102, 255), (86, 205, 222), (196, 202, 214),
    (92, 99, 118), (255, 112, 126), (142, 236, 166), (255, 216, 128),
    (122, 170, 255), (222, 136, 255), (120, 226, 240), (240, 243, 250),
]


def xterm256(n: int) -> tuple[int, int, int]:
    if n < 16:
        return ANSI[n]
    if n < 232:
        n -= 16
        steps = [0, 95, 135, 175, 215, 255]
        return steps[n // 36], steps[(n // 6) % 6], steps[n % 6]
    v = 8 + (n - 232) * 10
    return v, v, v


@dataclass
class Style:
    fg: tuple[int, int, int] | None = None
    bg: tuple[int, int, int] | None = None
    bold: bool = False
    dim: bool = False
    italic: bool = False
    underline: bool = False
    reverse: bool = False

    def copy(self) -> Style:
        return Style(**self.__dict__)


@dataclass
class Cell:
    ch: str = " "
    style: Style = field(default_factory=Style)
    width: int = 1


SGR_RE = re.compile(r"\x1b\[([0-9;:]*)m")
OTHER_ESC_RE = re.compile(r"\x1b\[[0-9;?]*[A-Za-ln-z]|\x1b\][^\x07]*\x07")


def apply_sgr(style: Style, params: str) -> Style:
    codes = [int(p) if p else 0 for p in params.replace(":", ";").split(";")] if params else [0]
    i = 0
    while i < len(codes):
        c = codes[i]
        if c == 0:
            style = Style()
        elif c == 1:
            style.bold = True
        elif c == 2:
            style.dim = True
        elif c == 3:
            style.italic = True
        elif c == 4:
            style.underline = True
        elif c == 7:
            style.reverse = True
        elif c == 22:
            style.bold = style.dim = False
        elif c == 23:
            style.italic = False
        elif c == 24:
            style.underline = False
        elif c == 27:
            style.reverse = False
        elif 30 <= c <= 37:
            style.fg = ANSI[c - 30]
        elif 90 <= c <= 97:
            style.fg = ANSI[c - 90 + 8]
        elif 40 <= c <= 47:
            style.bg = ANSI[c - 40]
        elif 100 <= c <= 107:
            style.bg = ANSI[c - 100 + 8]
        elif c == 39:
            style.fg = None
        elif c == 49:
            style.bg = None
        elif c in (38, 48) and i + 1 < len(codes):
            if codes[i + 1] == 5 and i + 2 < len(codes):
                color = xterm256(codes[i + 2])
                i += 2
            elif codes[i + 1] == 2 and i + 4 < len(codes):
                color = (codes[i + 2], codes[i + 3], codes[i + 4])
                i += 4
            else:
                color = None
            if c == 38:
                style.fg = color
            else:
                style.bg = color
        i += 1
    return style


def char_width(ch: str) -> int:
    if unicodedata.combining(ch):
        return 0
    return 2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1


def parse(capture: str, cols: int, rows: int) -> list[list[Cell]]:
    grid = [[Cell() for _ in range(cols)] for _ in range(rows)]
    for y, line in enumerate(capture.split("\n")[:rows]):
        style = Style()
        x = 0
        pos = 0
        line = OTHER_ESC_RE.sub("", line)
        while pos < len(line) and x < cols:
            m = SGR_RE.match(line, pos)
            if m:
                style = apply_sgr(style.copy(), m.group(1))
                pos = m.end()
                continue
            ch = line[pos]
            pos += 1
            w = char_width(ch)
            if w == 0:
                continue
            grid[y][x] = Cell(ch, style.copy(), w)
            if w == 2 and x + 1 < cols:
                grid[y][x + 1] = Cell("", style.copy(), 0)
            x += w
    return grid


@lru_cache(maxsize=None)
def font(path: Path, size: int = FONT_SIZE) -> ImageFont.FreeTypeFont:
    return ImageFont.truetype(str(path), size)


@lru_cache(maxsize=None)
def coverage(path: Path) -> list[tuple[int, int]]:
    """Code point ranges the font covers, from `fc-query`."""
    out = subprocess.run(["fc-query", "--format", "%{charset} ", str(path)],
                         capture_output=True, text=True, check=True).stdout
    ranges = []
    for part in out.split():
        lo, _, hi = part.partition("-")
        ranges.append((int(lo, 16), int(hi or lo, 16)))
    return ranges


def has_glyph(path: Path, ch: str) -> bool:
    o = ord(ch)
    return any(lo <= o <= hi for lo, hi in coverage(path))


def font_for(ch: str, bold: bool) -> ImageFont.FreeTypeFont:
    primary = FONT_BOLD if bold else FONT_REGULAR
    if ord(ch) < 0x2E80 and has_glyph(primary, ch):
        return font(primary)
    if char_width(ch) == 2 and has_glyph(FONT_CJK, ch):
        return font(FONT_CJK)
    if has_glyph(FONT_SYMBOLS, ch):
        return font(FONT_SYMBOLS)
    return font(primary)


def blend(a: tuple[int, int, int], b: tuple[int, int, int], t: float) -> tuple[int, int, int]:
    return tuple(round(x + (y - x) * t) for x, y in zip(a, b))  # type: ignore[return-value]


def draw_block(d: ImageDraw.ImageDraw, ch: str, x: int, y: int, w: int, color) -> bool:
    """Block elements as exact rectangles so they tile without seams."""
    o = ord(ch)
    hw, hh = w // 2, CELL_H // 2
    quads = {
        0x2596: "3", 0x2597: "4", 0x2598: "1", 0x259D: "2", 0x259A: "14", 0x259E: "23",
        0x2599: "134", 0x259B: "123", 0x259C: "124", 0x259F: "234",
    }
    shades = {0x2591: 0.25, 0x2592: 0.5, 0x2593: 0.75}
    if 0x2801 <= o <= 0x28FF:
        bits = o - 0x2800
        dots = [(0, 0, 0x01), (0, 1, 0x02), (0, 2, 0x04), (1, 0, 0x08), (1, 1, 0x10),
                (1, 2, 0x20), (0, 3, 0x40), (1, 3, 0x80)]
        dx, dy = w / 2, CELL_H / 4
        r = max(1.0, min(dx, dy) * 0.28)
        for col, row, bit in dots:
            if bits & bit:
                cx, cy = x + dx * (col + 0.5), y + dy * (row + 0.5)
                d.ellipse([cx - r, cy - r, cx + r, cy + r], fill=color)
    elif o in shades:
        d.rectangle([x, y, x + w - 1, y + CELL_H - 1], fill=blend(BG, color, shades[o]))
    elif o == 0x2588:
        d.rectangle([x, y, x + w - 1, y + CELL_H - 1], fill=color)
    elif o == 0x2580:
        d.rectangle([x, y, x + w - 1, y + hh - 1], fill=color)
    elif 0x2581 <= o <= 0x2587:
        h = round(CELL_H * (o - 0x2580) / 8)
        d.rectangle([x, y + CELL_H - h, x + w - 1, y + CELL_H - 1], fill=color)
    elif 0x2589 <= o <= 0x258F:
        ww = round(w * (0x2590 - o) / 8)
        d.rectangle([x, y, x + ww - 1, y + CELL_H - 1], fill=color)
    elif o == 0x2590:
        d.rectangle([x + hw, y, x + w - 1, y + CELL_H - 1], fill=color)
    elif o == 0x2584:
        d.rectangle([x, y + hh, x + w - 1, y + CELL_H - 1], fill=color)
    elif o == 0x258C:
        d.rectangle([x, y, x + hw - 1, y + CELL_H - 1], fill=color)
    elif o in quads:
        boxes = {"1": (0, 0), "2": (1, 0), "3": (0, 1), "4": (1, 1)}
        for q in quads[o]:
            qx, qy = boxes[q]
            d.rectangle([x + qx * hw, y + qy * hh, x + (w if qx else hw) - 1,
                         y + (CELL_H if qy else hh) - 1], fill=color)
    else:
        return False
    return True


def render(
    grid: list[list[Cell]],
    title: str,
    cursor: tuple[int, int] | None = None,
) -> Image.Image:
    rows, cols = len(grid), len(grid[0])
    width = PAD_X * 2 + cols * CELL_W
    height = TITLE_H + PAD_Y * 2 + rows * CELL_H
    img = Image.new("RGB", (width, height), BG)
    d = ImageDraw.Draw(img)

    d.rectangle([0, 0, width, TITLE_H], fill=TITLE_BG)
    for i, color in enumerate([(255, 95, 87), (254, 188, 46), (40, 200, 64)]):
        cx = 18 + i * 20
        d.ellipse([cx - 6, TITLE_H // 2 - 6, cx + 6, TITLE_H // 2 + 6], fill=color)
    tf = font(FONT_REGULAR, 13)
    tw = d.textlength(title, font=tf)
    d.text(((width - tw) / 2, TITLE_H / 2), title, font=tf, fill=TITLE_FG, anchor="lm")

    oy = TITLE_H + PAD_Y
    for y, row in enumerate(grid):
        for x, cell in enumerate(row):
            if cell.width == 0:
                continue
            s = cell.style
            fg = s.fg or FG
            bg = s.bg
            if s.reverse:
                fg, bg = (bg or BG), (s.fg or FG)
            if s.dim:
                fg = blend(fg, bg or BG, 0.45)
            px, py = PAD_X + x * CELL_W, oy + y * CELL_H
            cw = CELL_W * cell.width
            if bg:
                d.rectangle([px, py, px + cw - 1, py + CELL_H - 1], fill=bg)
            if cell.ch.strip() and not draw_block(d, cell.ch, px, py, cw, fg):
                f = font_for(cell.ch, s.bold)
                d.text((px + cw / 2, py + CELL_H / 2), cell.ch, font=f, fill=fg, anchor="mm")
            if s.underline:
                d.line([px, py + CELL_H - 2, px + cw - 1, py + CELL_H - 2], fill=fg)
    if cursor:
        cx, cy = cursor
        px, py = PAD_X + cx * CELL_W, oy + cy * CELL_H
        d.rectangle([px, py + 1, px + CELL_W - 1, py + CELL_H - 2], fill=(220, 224, 232))
        if 0 <= cy < rows and 0 <= cx < cols and grid[cy][cx].ch.strip():
            ch = grid[cy][cx].ch
            d.text((px + CELL_W / 2, py + CELL_H / 2), ch, font=font_for(ch, False), fill=BG, anchor="mm")
    return img
