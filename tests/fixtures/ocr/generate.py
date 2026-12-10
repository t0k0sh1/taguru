"""Regenerates the real-engine fixtures in this folder (ADR 0062, issue
#1116): ``invoice.png``, ``invoice.jpg``, ``scanned.pdf``, a PDF whose two
pages are images with no text layer, and ``scanned-bilevel.pdf``, one page
of black-and-white image (CCITT G4, as a scanner usually writes it), and
``not-png-or-jpeg/``, a small image in each format Pillow opens but the
adapters refuse (issue #1181). Needs Pillow and a Japanese font; the
default path is macOS's Hiragino Kaku Gothic, so pass another with --font
elsewhere. The CI runners have no Japanese font, which is why the images are
committed rather than drawn by the tests.

    python tests/fixtures/ocr/generate.py [--font PATH]
"""

from __future__ import annotations

import argparse
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

HERE = Path(__file__).resolve().parent
DEFAULT_FONT = "/System/Library/Fonts/ヒラギノ角ゴシック W3.ttc"

JAPANESE = ["請求書の合計金額は12,345円です。", "支払期限は2025年1月31日です。"]
ENGLISH = ["Invoice total: 12,345 JPY", "Payment due: 31 January 2025"]


def draw(lines: list[str], font: ImageFont.FreeTypeFont) -> Image.Image:
    image = Image.new("L", (1400, 400), 255)
    pen = ImageDraw.Draw(image)
    for row, line in enumerate(lines):
        pen.text((60, 80 + row * 120), line, font=font, fill=0)
    return image


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--font", default=DEFAULT_FONT)
    font = ImageFont.truetype(parser.parse_args().font, 56)
    japanese = draw(JAPANESE, font)
    japanese.save(HERE / "invoice.png", optimize=True)
    japanese.save(HERE / "invoice.jpg", quality=90)
    english = draw(ENGLISH, font)
    # 150 DPI makes each page 672 x 192 points.
    japanese.save(HERE / "scanned.pdf", resolution=150, save_all=True, append_images=[english])
    japanese.convert("1").save(HERE / "scanned-bilevel.pdf", resolution=150)
    refused = HERE / "not-png-or-jpeg"
    refused.mkdir(exist_ok=True)
    blank = Image.new("L", (16, 16), 255)
    for suffix in ("gif", "bmp", "tiff", "webp"):
        blank.save(refused / f"image.{suffix}")


if __name__ == "__main__":
    main()
