#!/usr/bin/env python3
"""生成 xsrv 内置的等宽点阵字体表（src-tauri/src/xsrv/font_data.rs）。

自研 X server 不依赖系统字体服务，核心协议里 `OpenFont` / `ImageText8` 需要的
字形数据必须自带。这里用 Pillow 把系统等宽字体（Consolas，缺失时退化为其他）
在固定字号下栅格化成 7x14 的点阵，输出成 Rust 常量表。

只在改了字号/字体/字符范围时手工跑一次：

    python scripts/gen-xfont.py

生成的 `font_data.rs` 一并提交，构建时不需要 Python 与字体文件。
"""

from __future__ import annotations

import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

# 单元格尺寸与度量：字宽 7、高 14、基线在 row 10（基线以上 10 行、以下 4 行）。
# 这组数字来自对 12/13px Consolas 的实测：13px 下字宽 7.14px，取整 7 后
# 字形不会被裁边，x-height 正好 6 行，和经典 X11 `fixed` 字体的观感接近。
CELL_WIDTH = 7
CELL_HEIGHT = 14
ASCENT = 10
DESCENT = 4
FONT_SIZE = 13
# 阈值：低于它算背景。0.23 左右能把抗锯齿边缘收成 1 像素笔画，太粗会糊。
THRESHOLD = 60

FIRST_CHAR = 0x20
LAST_CHAR = 0xFF

CANDIDATES = [
    "C:/Windows/Fonts/consola.ttf",
    "C:/Windows/Fonts/cour.ttf",
    "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    "/System/Library/Fonts/Menlo.ttc",
]

OUTPUT = Path(__file__).resolve().parent.parent / "src-tauri/src/xsrv/font_data.rs"


def load_font() -> ImageFont.FreeTypeFont:
    for path in CANDIDATES:
        if Path(path).exists():
            print(f"使用字体：{path}")
            return ImageFont.truetype(path, FONT_SIZE)
    raise SystemExit("找不到可用的等宽字体，请修改 CANDIDATES 或安装 Consolas/DejaVuSansMono")


def render(font: ImageFont.FreeTypeFont, code: int) -> list[int]:
    """把一个字符渲染成 CELL_HEIGHT 行、每行 CELL_WINDTH 位（bit x = 第 x 列）的位图。"""
    image = Image.new("L", (CELL_WIDTH, CELL_HEIGHT), 0)
    if code >= 0x20:
        draw = ImageDraw.Draw(image)
        # anchor='ls'：以基线与左端对齐，和 X11 的 TextItem 坐标语义一致
        draw.text((0, ASCENT), chr(code), fill=255, font=font, anchor="ls")
    pixels = image.load()
    rows = []
    for y in range(CELL_HEIGHT):
        bits = 0
        for x in range(CELL_WIDTH):
            if pixels[x, y] > THRESHOLD:
                bits |= 1 << x
        rows.append(bits)
    return rows


def main() -> int:
    font = load_font()
    count = LAST_CHAR - FIRST_CHAR + 1
    glyphs = [render(font, code) for code in range(FIRST_CHAR, LAST_CHAR + 1)]

    lines = [
        "//! 内置等宽点阵字体表。",
        "//!",
        "//! **由 `scripts/gen-xfont.py` 生成，请勿手工编辑。**",
        "//!",
        f"//! 单元格 {CELL_WIDTH}x{CELL_HEIGHT}，基线以上 {ASCENT} 行、以下 {DESCENT} 行，",
        f"//! 覆盖字符 0x{FIRST_CHAR:02x}..=0x{LAST_CHAR:02x}（Latin-1）。",
        "",
        f"pub const GLYPH_WIDTH: u16 = {CELL_WIDTH};",
        f"pub const GLYPH_HEIGHT: u16 = {CELL_HEIGHT};",
        f"pub const ASCENT: i16 = {ASCENT};",
        f"pub const DESCENT: i16 = {DESCENT};",
        f"pub const FIRST_CHAR: u16 = 0x{FIRST_CHAR:02x};",
        f"pub const LAST_CHAR: u16 = 0x{LAST_CHAR:02x};",
        "",
        f"pub const GLYPHS: [[u8; GLYPH_HEIGHT as usize]; {count}] = [",
    ]
    for index, rows in enumerate(glyphs):
        code = FIRST_CHAR + index
        body = ", ".join(f"0x{row:02x}" for row in rows)
        label = chr(code) if 0x20 <= code < 0x7F else "?"
        lines.append(f"    [{body}], // 0x{code:02x} {label}")
    lines.append("];")
    lines.append("")

    OUTPUT.write_text("\n".join(lines), encoding="utf-8")
    print(f"已写入 {OUTPUT}（{count} 个字形）")
    return 0


if __name__ == "__main__":
    sys.exit(main())
