#!/usr/bin/env python3
"""Regenerate every icon file from the master, resources/icons/png/icon-1024.png.

The bundle scripts do not need this: they use the committed files as they are
when MASTER.sha256 matches the master, and otherwise resize the master
themselves. Run it by hand after replacing the master:

    python3 -m venv /tmp/icon-venv
    /tmp/icon-venv/bin/pip install pillow
    /tmp/icon-venv/bin/python script/lib/make-icons.py [master.png]

A master given on the command line is copied over icon-1024.png first; it
should be a square PNG of at least 1024 pixels with transparency.

Writes resources/icons/png/icon-<size>.png, resources/icons/icon.ico,
resources/icons/icon.icns, extension/icons/icon-<size>.png and
resources/icons/MASTER.sha256, the SHA-256 of the master that the bundle
scripts compare against.
"""
import hashlib
import pathlib
import sys

from PIL import Image

PNG_SIZES = [16, 24, 32, 48, 64, 128, 256, 512]
ICO_SIZES = [16, 24, 32, 48, 64, 128, 256]
EXTENSION_SIZES = [16, 32, 48, 128]


def main() -> int:
    root = pathlib.Path(__file__).resolve().parents[2]
    icons = root / "resources" / "icons"
    master = icons / "png" / "icon-1024.png"
    big = Image.open(sys.argv[1] if len(sys.argv) > 1 else master).convert("RGBA")
    if big.width != big.height or big.width < 1024:
        print(f"the master must be square and at least 1024 pixels, not {big.width}x{big.height}", file=sys.stderr)
        return 1
    if len(sys.argv) > 1 or big.size != (1024, 1024):
        big = big.resize((1024, 1024), Image.LANCZOS)
        big.save(master, optimize=True)

    def sized(size: int) -> Image.Image:
        return big.resize((size, size), Image.LANCZOS)

    for size in PNG_SIZES:
        sized(size).save(icons / "png" / f"icon-{size}.png", optimize=True)
    for size in EXTENSION_SIZES:
        sized(size).save(root / "extension" / "icons" / f"icon-{size}.png", optimize=True)
    big.save(icons / "icon.ico", sizes=[(s, s) for s in ICO_SIZES])
    big.save(icons / "icon.icns")
    digest = hashlib.sha256(master.read_bytes()).hexdigest()
    (icons / "MASTER.sha256").write_text(digest + "\n", encoding="ascii", newline="\n")
    print(f"wrote icons from {master}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
