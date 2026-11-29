#!/usr/bin/env python3
"""Export the desktop window icon from the 1024 px master."""
from pathlib import Path

from PIL import Image

icons = Path(__file__).resolve().parents[1] / "assets" / "icon"
with Image.open(icons / "ferrousdb-1024.png") as master:
    master.resize((256, 256), Image.Resampling.LANCZOS).save(icons / "ferrousdb-256.png")
