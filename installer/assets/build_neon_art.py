"""Rebuild the VoxFlow 3.0 wizard artwork. Uses Pillow, fontTools[woff], AniCraft CLI and Inkscape."""
from io import BytesIO
import subprocess
from tempfile import TemporaryDirectory
from xml.etree import ElementTree
from math import pi, sin
from pathlib import Path

from fontTools.ttLib import TTFont
from PIL import Image, ImageDraw, ImageFilter, ImageFont

HERE = Path(__file__).resolve().parent
SCALE = 4


def gradient(size, start, end):
    ramp = Image.new("RGB", (1, 2))
    ramp.putdata([start, end])
    return ramp.resize(size, Image.Resampling.BILINEAR)


def mark(size):
    # App.tsx / .brand-wave: five 4px bars with 3px gaps and offset even bars.
    mask = Image.new("L", (36 * SCALE, 36 * SCALE))
    draw = ImageDraw.Draw(mask)
    for i, height in enumerate([8, 18, 28, 18, 10]):
        x = (2 + i * 7) * SCALE
        y = (18 - height // 2 - 3 * (i % 2)) * SCALE
        draw.rounded_rectangle((x, y, x + 4*SCALE-1, y + height*SCALE-1), 2*SCALE, fill=255)
    image = gradient(mask.size, (135, 252, 255), (120, 149, 255))
    image.putalpha(mask)
    return image.resize((size, size), Image.Resampling.LANCZOS)


def waves(panel, center, amplitude):
    width, height = panel.size
    ribbon = Image.new("RGBA", panel.size)
    draw = ImageDraw.Draw(ribbon)
    for side, color in [(1, (104, 229, 255)), (-1, (137, 152, 255))]:
        for i in range(22):
            points = []
            for x in range(width):
                t = x / width
                y = center + amplitude * side * sin(t*2*pi + .4 + i*.035) * (1 - .03*i)
                points.append((x, y * height))
            draw.line(points, (*color, 152 if i == 0 else 48), width=4 if i == 0 else 1)
    for layer in (ribbon.filter(ImageFilter.GaussianBlur(12)), ribbon):
        panel.paste(layer, mask=layer)


def banner():
    image = Image.new("RGBA", (808, 1556))
    font = TTFont(HERE.parents[1] / "voxflow/src/assets/fonts/unbounded-latin-700.woff2")
    font.flavor = None
    stream = BytesIO()
    font.save(stream)
    stream.seek(0)
    face = ImageFont.truetype(stream, 68)
    logo = mark(148)
    image.alpha_composite(logo, (330, 364))
    ImageDraw.Draw(image).text((404, 588), "VoxFlow", font=face, anchor="mm", fill="white")
    image.save(HERE / "wizard-banner.png")


def folder():
    image = Image.new("RGBA", (144, 144))
    draw = ImageDraw.Draw(image)
    draw.rounded_rectangle((6, 18, 70, 64), 12, fill="#91d4ff")
    draw.rounded_rectangle((6, 32, 138, 126), 14, fill="#6892df")
    draw.rounded_rectangle((16, 42, 128, 110), 8, fill="#def4ff")
    draw.rounded_rectangle((6, 54, 138, 126), 14, fill="#56cfee")
    draw.line((72, 64, 72, 106), "#14385b", 10)
    draw.line((49, 86, 72, 109, 95, 86), "#14385b", 10, joint="curve")
    image.save(HERE / "folder.png")


def shortcut():
    icon = Image.new("RGBA", (144, 144))
    draw = ImageDraw.Draw(icon)
    draw.rounded_rectangle((9, 12, 134, 110), 14, fill="#163554", outline="#83deff", width=7)
    draw.line((72, 110, 72, 128), "#80baff", 7)
    draw.line((46, 129, 99, 129), "#80baff", 7)
    icon.alpha_composite(mark(82), (32, 21))
    draw.rounded_rectangle((0, 78, 51, 130), 9, fill="#e3f6ff")
    draw.line((10, 119, 39, 90), "#155286", 7)
    draw.line((16, 90, 39, 90, 39, 113), "#155286", 7)
    icon.save(HERE / "shortcut.png")


def transfer():
    # Export the document once. Inno moves it with the actual copy progress.
    with TemporaryDirectory() as tmp:
        svg = Path(tmp) / "file.svg"
        subprocess.run(["anicraft-cli", "export", str(HERE / "transfer.anicraft"),
                        "--format", "svg", "--out", str(svg)], check=True)
        tree = ElementTree.parse(svg)
        root = tree.getroot()
        background = root.find("{http://www.w3.org/2000/svg}rect")
        assert background is not None and background.get("width") == "208"
        root.remove(background)
        root.set("viewBox", "0 0 30 48")
        root.set("width", "30")
        tree.write(svg)
        subprocess.run(["inkscape", str(svg), "--export-width=120",
                        "--export-filename=" + str(HERE / "document.png")], check=True)
    lane = Image.new("RGBA", (280*SCALE, 48*SCALE))
    draw = ImageDraw.Draw(lane)
    for x in range(44, 240, 10):
        draw.ellipse((x*4-4, 92, x*4+4, 100), fill="#7899b6")
    draw.rounded_rectangle((2, 32, 140, 165), 22, fill="#234c7b", outline="#87d5ff", width=5)
    lane.alpha_composite(mark(116), (14, 40))
    lane.alpha_composite(Image.open(HERE / "folder.png"), (244*SCALE, 6*SCALE))
    lane.save(HERE / "transfer.png")


def main():
    banner()
    folder()
    shortcut()
    transfer()
    small = Image.new("RGBA", (220, 220))
    small.alpha_composite(mark(120), (40, 50))
    small.save(HERE / "wizard-small.png")
    bg = gradient((1491, 1080), (21, 41, 64), (13, 23, 40))
    waves(bg, .69, .065)
    bg.save(HERE / "wizard-back.png")
    gradient((18, 500), (98, 227, 246), (121, 148, 255)).transpose(
        Image.Transpose.TRANSPOSE
    ).save(HERE / "progress-grad.bmp")


if __name__ == "__main__":
    main()
