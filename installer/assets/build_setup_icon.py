#!/usr/bin/env python3
"""Build the Windows setup icon from the application’s five-bar mark."""

from __future__ import annotations

import struct
from pathlib import Path

from PIL import Image, ImageDraw

from build_neon_art import mark


HERE = Path(__file__).resolve().parent
OUT = HERE / "voxflow-setup.ico"
SIZES = [256, 128, 64, 48, 32, 24, 16]


def make_icon(size: int) -> Image.Image:
    icon = Image.new("RGBA", (256, 256))
    ImageDraw.Draw(icon).rounded_rectangle((0, 0, 255, 255), 60, fill="#152941")
    icon.alpha_composite(mark(216), (20, 20))
    return icon.resize((size, size), Image.Resampling.LANCZOS)


def write_ico(path: Path, frames: list[Image.Image]) -> None:
    blobs = []
    for frame in frames:
        blobs.append((frame.size[0], frame.size[1], dib_frame(frame)))

    header = struct.pack("<HHH", 0, 1, len(blobs))
    entries = b""
    offset = 6 + 16 * len(blobs)
    for width, height, data in blobs:
        entries += struct.pack(
            "<BBBBHHII",
            0 if width >= 256 else width,
            0 if height >= 256 else height,
            0,
            0,
            1,
            32,
            len(data),
            offset,
        )
        offset += len(data)
    path.write_bytes(header + entries + b"".join(data for _, _, data in blobs))


def dib_frame(frame: Image.Image) -> bytes:
    frame = frame.convert("RGBA")
    width, height = frame.size

    # ICO stores DIB rows bottom-up. For 32-bit icons, BGRA alpha is understood by
    # Win32 and Delphi/VCL code that may not load PNG-compressed ICO frames.
    bgra_rows = []
    for y in range(height - 1, -1, -1):
        row = frame.crop((0, y, width, y + 1)).tobytes("raw", "BGRA")
        bgra_rows.append(row)
    xor_bitmap = b"".join(bgra_rows)

    # 1-bit AND mask, padded to 32-bit row boundaries. Alpha already carries
    # transparency, so the mask is fully opaque.
    mask_row_bytes = ((width + 31) // 32) * 4
    and_mask = b"\x00" * (mask_row_bytes * height)

    header = struct.pack(
        "<IIIHHIIIIII",
        40,  # BITMAPINFOHEADER size
        width,
        height * 2,  # XOR + AND mask height
        1,  # planes
        32,  # bit count
        0,  # BI_RGB
        len(xor_bitmap),
        0,
        0,
        0,
        0,
    )
    return header + xor_bitmap + and_mask


def main() -> None:
    frames = [make_icon(size) for size in SIZES]
    write_ico(OUT, frames)
    print(f"wrote {OUT.name} ({OUT.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
