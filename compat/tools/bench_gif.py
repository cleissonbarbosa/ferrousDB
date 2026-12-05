#!/usr/bin/env python3
"""Draw what `ferrous-compat bench` prints as an animated GIF, for the README.

    cd compat
    cargo run --release -- bench --full > target/bench.md
    python3 tools/bench_gif.py target/bench.md --note "2026-12-04, commit 4f871be, Ryzen 5 5600G, NVMe SSD."

It writes ../docs/images/bench-light.gif and bench-dark.gif. It needs Pillow and numpy.

Each row is a race that starts with the clock: both bars grow at the same speed and
stop at their own time, so the side that took less time stops first and the slower
side fills the row. Rows are scaled one by one, as their times differ by thousands.
"""

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFont

ROOT = Path(__file__).resolve().parents[2]
FONTS = ROOT / "gui" / "assets" / "fonts"
OUT = ROOT / "docs" / "images"

# The GUI's colors (gui/src/theme.rs), on GitHub's own backgrounds.
THEMES = {
    "light": {
        "background": (0xFF, 0xFF, 0xFF),
        "ink": (0x16, 0x1C, 0x20),
        "muted": (0x50, 0x5D, 0x66),
        "line": (0xD6, 0xDD, 0xE2),
        "sqlite": (0xA3, 0xAE, 0xB6),
        "ferrous": (0x0E, 0x4D, 0x78),
        "slower": (0x9B, 0x2C, 0x22),
    },
    "dark": {
        "background": (0x0D, 0x11, 0x17),
        "ink": (0xE6, 0xED, 0xF1),
        "muted": (0xA3, 0xB1, 0xBA),
        "line": (0x2D, 0x37, 0x3F),
        "sqlite": (0x5B, 0x68, 0x72),
        "ferrous": (0x7C, 0xB7, 0xDE),
        "slower": (0xF0, 0x99, 0x8E),
    },
}

WIDTH = 840
SCALE = 3
MARGIN = 32
ROW = 46
BAR = 10
GROW_FRAMES = 40
FRAME_MS = 40
START_MS = 800
END_MS = 5000

UNITS = {"ns": 1e-9, "µs": 1e-6, "us": 1e-6, "ms": 1e-3, "s": 1.0}
WRITE_MARK = ", outside a transaction"
# Atkinson Hyperlegible has no micro sign (U+00B5), only the Greek mu it is drawn as.
MICRO, MU = "µ", "μ"


@dataclass
class Row:
    label: str
    sqlite_text: str
    ferrous_text: str
    sqlite: float
    ferrous: float
    same: bool

    @property
    def verdict(self) -> str:
        if self.same:
            return "same"
        if self.ferrous < self.sqlite:
            return f"{self.sqlite / self.ferrous:.1f}× faster"
        return f"{self.ferrous / self.sqlite:.1f}× slower"


def seconds(text: str) -> float:
    match = re.fullmatch(
        r"([0-9.,]+)\s*(ns|µs|us|ms|s)", text.strip().replace(MU, MICRO)
    )
    if not match:
        raise ValueError(f"not a time: {text!r}")
    return float(match[1].replace(",", "")) * UNITS[match[2]]


def read_rows(path: Path, orders: str | None) -> tuple[str, list[Row]]:
    table = []
    for line in path.read_text(encoding="utf-8").splitlines():
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        if len(cells) != 5 or cells[0] == "Operation" or set(cells[0]) <= set("-:"):
            continue
        table.append(cells)
    if not table:
        sys.exit(f"{path}: no table of `ferrous-compat bench` in it")
    sizes = sorted({cells[1] for cells in table}, key=lambda s: int(s.replace(",", "")))
    orders = orders or sizes[-1]
    if orders not in sizes:
        sys.exit(f"{path}: no rows for {orders} orders; there are {', '.join(sizes)}")
    rows = []
    for operation, size, sqlite, ferrous, ratio in table:
        if size != orders:
            continue
        label = operation.replace(WRITE_MARK, " *")
        rows.append(
            Row(
                label,
                sqlite.replace(MICRO, MU),
                ferrous.replace(MICRO, MU),
                seconds(sqlite),
                seconds(ferrous),
                ratio == "1.0×",
            )
        )
    return orders, rows


def font(size: int, weight: str = "Regular") -> ImageFont.FreeTypeFont:
    loaded = ImageFont.truetype(str(FONTS / "AtkinsonHyperlegibleNext.ttf"), size)
    try:
        loaded.set_variation_by_name(weight)
    except (OSError, ValueError):
        pass
    return loaded


def frames(orders: str, rows: list[Row], note: str, colors: dict) -> list[Image.Image]:
    # Drawn at SCALE times the size and shrunk after: at 13 to 16 pixels, glyphs placed
    # on whole pixels leave uneven gaps between letters.
    def u(value: float) -> float:
        return value * SCALE

    title = font(u(24), "Bold")
    body = font(u(16))
    small = font(u(13))
    verdicts = font(u(16), "SemiBold")

    label_w = max(body.getlength(row.label) for row in rows)
    time_w = max(
        small.getlength(t) for row in rows for t in (row.sqlite_text, row.ferrous_text)
    )
    verdict_w = max(verdicts.getlength(row.verdict) for row in rows)
    bar_x = u(MARGIN + 24) + label_w
    bar_w = u(WIDTH - MARGIN - 24 - 8) - verdict_w - time_w - bar_x
    if bar_w < u(160):
        sys.exit("the labels leave too little room for the bars")

    notes = [
        "* Outside a transaction. SQLite ran with its defaults (rollback journal, synchronous = FULL),",
        "   FerrousDB commits through its write-ahead log.",
        f"Medians of 21 runs, 3 for the load. {note}".strip(),
    ]
    top = MARGIN + 104
    height = top + ROW * len(rows) + 16 + 20 * len(notes) + MARGIN
    left, right = u(MARGIN), u(WIDTH - MARGIN)

    def draw(t: float) -> Image.Image:
        image = Image.new("RGB", (u(WIDTH), u(height)), colors["background"])
        pen = ImageDraw.Draw(image)
        pen.text(
            (left, u(MARGIN)),
            "SQLite and FerrousDB, doing the same work",
            font=title,
            fill=colors["ink"],
        )
        pen.text(
            (left, u(MARGIN + 38)),
            f"{orders} orders, on files. Both bars start together; each row is scaled to its slower side.",
            font=small,
            fill=colors["muted"],
        )
        x = left
        for name, key in (("SQLite", "sqlite"), ("FerrousDB", "ferrous")):
            pen.rectangle(
                (x, u(MARGIN + 70), x + u(14), u(MARGIN + 80)), fill=colors[key]
            )
            pen.text(
                (x + u(22), u(MARGIN + 75)),
                name,
                font=body,
                fill=colors["ink"],
                anchor="lm",
            )
            x += u(22 + 28) + body.getlength(name)

        for i, row in enumerate(rows):
            y = top + i * ROW
            pen.line((left, u(y), right, u(y)), fill=colors["line"], width=SCALE)
            pen.text(
                (left, u(y + ROW / 2)),
                row.label,
                font=body,
                fill=colors["ink"],
                anchor="lm",
            )
            slowest = max(row.sqlite, row.ferrous)
            for j, (key, value, text) in enumerate(
                (
                    ("sqlite", row.sqlite, row.sqlite_text),
                    ("ferrous", row.ferrous, row.ferrous_text),
                )
            ):
                share = value / slowest
                length = bar_w * min(t, share)
                bar_y = y + 12 + j * (BAR + 4)
                if length >= SCALE:
                    pen.rectangle(
                        (bar_x, u(bar_y), bar_x + length, u(bar_y + BAR) - 1),
                        fill=colors[key],
                    )
                if t >= share:
                    pen.text(
                        (bar_x + length + u(8), u(bar_y + BAR / 2)),
                        text,
                        font=small,
                        fill=colors["muted"],
                        anchor="lm",
                    )
            if t >= 1:
                fill = (
                    colors["muted"]
                    if row.same
                    else colors["ferrous"]
                    if row.ferrous < row.sqlite
                    else colors["slower"]
                )
                pen.text(
                    (right, u(y + ROW / 2)),
                    row.verdict,
                    font=verdicts,
                    fill=fill,
                    anchor="rm",
                )
        y = top + ROW * len(rows)
        pen.line((left, u(y), right, u(y)), fill=colors["line"], width=SCALE)
        for k, line in enumerate(notes):
            pen.text((left, u(y + 16 + 20 * k)), line, font=small, fill=colors["muted"])
        return image.resize((WIDTH, height), Image.Resampling.LANCZOS)

    return [draw(k / GROW_FRAMES) for k in range(GROW_FRAMES + 1)]


def palette_for(colors: dict) -> np.ndarray:
    # Nothing is drawn over anything but the background, so every pixel is a color of
    # the theme or a blend of one with the background. A palette of exactly those keeps
    # the colors and the background as they are, which a computed palette does not.
    background = np.array(colors["background"], dtype=np.int32)
    entries = [background]
    for name, color in colors.items():
        if name != "background":
            for step in range(1, 33):
                entries.append(
                    np.rint(background + (np.array(color) - background) * step / 32)
                )
    return np.array(entries[:256], dtype=np.int32)


def indexed(image: Image.Image, palette: np.ndarray) -> Image.Image:
    # Pillow's own conversion to a palette matches colors at a lower precision, which
    # turns GitHub's white into (251, 252, 252).
    pixels = np.asarray(image, dtype=np.int32).reshape(-1, 3)
    unique, inverse = np.unique(pixels, axis=0, return_inverse=True)
    distance = ((unique[:, None, :] - palette[None, :, :]) ** 2).sum(axis=2)
    nearest = distance.argmin(axis=1).astype(np.uint8)
    result = Image.fromarray(
        nearest[inverse.reshape(-1)].reshape(image.height, image.width)
    )
    result.putpalette(palette.astype(np.uint8).flatten().tolist())
    return result


def save(images: list[Image.Image], colors: dict, path: Path) -> None:
    palette = palette_for(colors)
    indexed_images = [indexed(image, palette) for image in images]
    durations = [START_MS] + [FRAME_MS] * (len(images) - 2) + [END_MS]
    indexed_images[0].save(
        path,
        save_all=True,
        append_images=indexed_images[1:],
        duration=durations,
        loop=0,
        optimize=True,
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("bench", type=Path, help="what `ferrous-compat bench` printed")
    parser.add_argument(
        "--orders", help="the size to draw, as printed (default: the largest)"
    )
    parser.add_argument("--note", default="", help="when and where it was measured")
    parser.add_argument(
        "--out", type=Path, default=OUT, help=f"folder for the GIFs (default: {OUT})"
    )
    args = parser.parse_args()

    orders, rows = read_rows(args.bench, args.orders)
    args.out.mkdir(parents=True, exist_ok=True)
    for theme, colors in THEMES.items():
        path = args.out / f"bench-{theme}.gif"
        save(frames(orders, rows, args.note, colors), colors, path)
        print(f"{path}: {path.stat().st_size // 1024} KiB")


if __name__ == "__main__":
    main()
