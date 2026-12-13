#!/usr/bin/env python3
"""Draw what `ferrous-compat bench` prints as an animated GIF, for the README.

    cd compat
    cargo run --release -- bench --full > target/bench.md
    python3 tools/bench_gif.py target/bench.md

.github/workflows/bench.yml does it on machines of GitHub, after bench_page.py has written
../docs/bench.md, which can be read here too.

It writes ../docs/images/bench-light.gif and bench-dark.gif. The picture is made with
Remotion, in docs/promo/src/bench: races between the two logos, each with the work that
is being done on its lane, and then every operation in one chart. Who wins each race, and
by how much, comes from the file that is read.

It needs node, ffmpeg and Pillow. CHROME, if set, is the browser Remotion renders with,
instead of the one it downloads. With --stills it writes only some pictures, as PNG, to
look at before all of it is rendered.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
from datetime import date
from pathlib import Path

from PIL import Image

ROOT = Path(__file__).resolve().parents[2]
PROMO = ROOT / "docs" / "promo"
OUT = ROOT / "docs" / "images"

GROUNDS = {"light": (0xFF, 0xFF, 0xFF), "dark": (0x0D, 0x11, 0x17)}
# As `BENCH_FPS` in docs/promo/src/Root.tsx. A GIF counts in hundredths of a second.
FRAME_RATE = "25"
COLORS = 128
UNITS = {"ns": 1e-9, "µs": 1e-6, "us": 1e-6, "ms": 1e-3, "s": 1.0}
# Atkinson Hyperlegible has no micro sign (U+00B5), only the Greek mu it is drawn as.
MICRO, MU = "µ", "μ"


def seconds(text: str) -> float:
    match = re.fullmatch(r"([0-9.,]+)\s*(ns|µs|us|ms|s)", text.strip())
    if not match:
        raise ValueError(f"not a time: {text!r}")
    return float(match[1].replace(",", "")) * UNITS[match[2]]


def measure(text: str) -> dict:
    return {"text": text.replace(MICRO, MU), "seconds": seconds(text)}


def read_table(path: Path) -> list[list[str]]:
    """The cells of each line: operation, orders, SQLite, FerrousDB, ratio."""
    table = []
    for line in path.read_text(encoding="utf-8").splitlines():
        cells = [cell.strip() for cell in line.strip().strip("|").split("|")]
        if len(cells) != 5 or cells[0] == "Operation" or set(cells[0]) <= set("-:"):
            continue
        table.append(cells)
    if not table:
        sys.exit(f"{path}: no table of `ferrous-compat bench` in it")
    return table


def sizes_of(table: list[list[str]]) -> list[str]:
    return sorted({cells[1] for cells in table}, key=lambda s: int(s.replace(",", "")))


def read_rows(path: Path, orders: str | None) -> tuple[str, list[dict]]:
    table = read_table(path)
    sizes = sizes_of(table)
    orders = orders or sizes[-1]
    if orders not in sizes:
        sys.exit(f"{path}: no rows for {orders} orders; there are {', '.join(sizes)}")
    return orders, [
        {
            "operation": operation,
            "sqlite": measure(sqlite),
            "ferrous": measure(ferrous),
            "same": ratio == "1.0×",
        }
        for operation, size, sqlite, ferrous, ratio in table
        if size == orders
    ]


def processor() -> str:
    try:
        text = Path("/proc/cpuinfo").read_text(encoding="utf-8")
    except OSError:
        return ""
    name = re.search(r"model name\s*:\s*(.+)", text)
    # "AMD Ryzen 5 5600G with Radeon Graphics" is read up to the "with".
    return name[1].split(" with ")[0].strip() if name else ""


def measured(path: Path) -> str:
    """When and where: what the file says, or else its date and this processor."""
    said = re.search(r"^Measured .+$", path.read_text(encoding="utf-8"), re.MULTILINE)
    if said:
        return said[0]
    day = date.fromtimestamp(path.stat().st_mtime).isoformat()
    return ": ".join(part for part in (f"Measured on {day}", processor()) if part) + "."


def notes(path: Path, note: str | None) -> list[str]:
    """How it was measured, as the file says, and when and where."""
    head = path.read_text(encoding="utf-8").split("|")[0]
    version = re.search(r"SQLite ([0-9.]+[0-9])", head)
    runs = re.search(r"median of (\d+) runs; the load is the median of (\d+)", head)
    if note is None:
        note = measured(path)
    medians = f"Medians of {runs[1]} runs, {runs[2]} for the load. " if runs else ""
    return [
        f"SQLite {version[1] if version else ''} ran with its defaults: a rollback journal and "
        "synchronous = FULL. FerrousDB commits through its write-ahead log.".replace("  ", " "),
        f"{medians}{note}".strip(),
    ]


def run(*command: str) -> None:
    subprocess.run(command, cwd=PROMO, check=True)


def prepare() -> None:
    """What the pictures are made of, where Remotion looks for it."""
    files = {
        "fonts": [
            ROOT / "gui/assets/fonts/AtkinsonHyperlegibleNext.ttf",
            ROOT / "gui/assets/fonts/AtkinsonHyperlegibleNext-Tabular.ttf",
            ROOT / "gui/assets/fonts/AtkinsonHyperlegibleMono.ttf",
        ],
        "logos": [
            ROOT / "gui/assets/icon/ferrousdb-1024.png",
            PROMO / "logos/sqlite-mark.svg",
        ],
    }
    for folder, paths in files.items():
        target = PROMO / "public" / folder
        target.mkdir(parents=True, exist_ok=True)
        for path in paths:
            shutil.copy(path, target)
    if not (PROMO / "node_modules").is_dir():
        run("npm", "ci", "--no-audit", "--no-fund")


def remotion(command: str, output: Path, props: Path, *options: str) -> None:
    chrome = os.environ.get("CHROME")
    run(
        *("npx", "remotion", command, "src/index.ts", "Bench", str(output)),
        *(f"--props={props}", "--log=error", "--image-format=png", *options),
        *([f"--browser-executable={chrome}"] if chrome else []),
    )


def encode(pictures: Path, ground: tuple[int, int, int], path: Path) -> None:
    """One palette for all of it, with no dithering, which would move."""
    source = ["-framerate", FRAME_RATE, "-i", str(pictures / "%04d.png")]
    quiet = ["ffmpeg", "-loglevel", "error", "-y"]
    palette = pictures / "palette.png"
    choose = f"palettegen=max_colors={COLORS}:stats_mode=full:reserve_transparent=0"
    run(*quiet, *source, "-vf", choose, str(palette))
    # The background has to be the page's own, and ffmpeg gives one that is near it.
    colors = Image.open(palette).convert("RGB")
    spots = [(x, y) for y in range(colors.height) for x in range(colors.width)]

    def distance(spot: tuple[int, int]) -> int:
        return sum((a - b) ** 2 for a, b in zip(colors.getpixel(spot), ground))

    colors.putpixel(min(spots, key=distance), ground)
    colors.save(palette)
    use = "paletteuse=dither=none:diff_mode=rectangle"
    run(*quiet, *source, "-i", str(palette), "-lavfi", use, "-loop", "0", str(path))


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("bench", type=Path, help="what `ferrous-compat bench` printed")
    parser.add_argument(
        "--orders", help="the size to draw, as printed (default: the largest)"
    )
    parser.add_argument(
        "--note",
        help="when and where it was measured (default: what the file says, or else its date "
        "and this processor)",
    )
    parser.add_argument(
        "--out", type=Path, default=OUT, help=f"folder for the GIFs (default: {OUT})"
    )
    parser.add_argument(
        "--scale", type=float, default=1.5, help="pixels for each pixel of the README"
    )
    parser.add_argument(
        "--theme", choices=GROUNDS, help="only this one (default: both)"
    )
    parser.add_argument(
        "--stills", help="only these pictures, such as 0,60,120, as PNG"
    )
    args = parser.parse_args()

    orders, rows = read_rows(args.bench, args.orders)
    out = args.out.resolve()
    out.mkdir(parents=True, exist_ok=True)
    work = PROMO / "out"
    work.mkdir(exist_ok=True)
    prepare()
    for theme, ground in GROUNDS.items():
        if args.theme not in (None, theme):
            continue
        data = {"theme": theme, "orders": orders, "rows": rows}
        props = work / f"bench-{theme}.json"
        data["notes"] = notes(args.bench, args.note)
        props.write_text(json.dumps(data, ensure_ascii=False), encoding="utf-8")
        scale = f"--scale={args.scale}"
        if args.stills:
            for frame in args.stills.split(","):
                path = out / f"bench-{theme}-{int(frame):04}.png"
                remotion("still", path, props, scale, f"--frame={frame}")
            continue
        pictures = work / f"bench-{theme}"
        shutil.rmtree(pictures, ignore_errors=True)
        remotion(
            *("render", pictures, props, scale),
            *("--sequence", "--image-sequence-pattern=[frame].[ext]"),
        )
        # Remotion pads the numbers to as many figures as the last one has.
        for index, path in enumerate(sorted(pictures.glob("*.png"))):
            path.rename(pictures / f"{index:04}.png")
        path = out / f"bench-{theme}.gif"
        encode(pictures, ground, path)
        shutil.rmtree(pictures)
        print(f"{path}: {path.stat().st_size // 1024} KiB")


if __name__ == "__main__":
    main()
