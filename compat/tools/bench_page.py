#!/usr/bin/env python3
"""Write docs/bench.md, and what the README says of it, from `ferrous-compat bench`.

    cd compat
    cargo run --release -- bench --full > target/bench.md
    python3 tools/bench_page.py target/bench.md
    python3 tools/bench_gif.py ../docs/bench.md

Every number in the two comes from the files that are read. Given what several machines
printed, it writes that of the one in the middle, whole, so that each line compares two
times of the same machine, and says how far apart the others were.

In the README it writes only what is between <!-- bench:start --> and <!-- bench:end -->.
"""

import argparse
import html
import statistics
import sys
import textwrap
from pathlib import Path

from bench_gif import ROOT, measured, read_rows, read_table, sizes_of

PAGE = ROOT / "docs" / "bench.md"
README = ROOT / "README.md"
START, END = "<!-- bench:start -->\n", "\n<!-- bench:end -->"


def ratio(row: dict) -> float:
    return row["ferrous"]["seconds"] / row["sqlite"]["seconds"]


def ratios(path: Path) -> dict[str, float]:
    """FerrousDB / SQLite of each operation, at the largest size."""
    return {row["operation"]: ratio(row) for row in read_rows(path, None)[1]}


def middle(paths: list[Path]) -> Path:
    """With as many on each side; of an even number, the worse for FerrousDB."""
    ordered = sorted(
        paths, key=lambda path: statistics.geometric_mean(ratios(path).values())
    )
    return ordered[len(ordered) // 2]


def listed(parts: list[str]) -> str:
    return " and ".join(filter(None, (", ".join(parts[:-1]), parts[-1])))


def page(paths: list[Path], chosen: Path, run: str | None) -> str:
    text = chosen.read_text(encoding="utf-8")
    table = "\n".join(line for line in text.splitlines() if line.startswith("|"))
    orders = read_rows(chosen, None)[0]
    blocks = [
        "# FerrousDB next to SQLite, timed",
        "<!-- Written by compat/tools/bench_page.py, which the Benchmark workflow runs. -->",
        text.split("\n\n")[0].strip(),
        "SQLite runs with its defaults, a rollback journal and `synchronous = FULL`, and "
        "with foreign keys on. FerrousDB commits through its write-ahead log. What each "
        "operation does is in [`compat/src/bench.rs`](../compat/src/bench.rs).",
        measured(chosen),
    ]
    if run:
        blocks.append(f"What it printed is in [the run]({run}) that wrote this page.")
    blocks.append(table)
    if len(paths) > 1:
        every = [ratios(path) for path in paths]
        lines = [
            f"| {operation} | {own:.2f}× | {min(one[operation] for one in every):.2f}× "
            f"| {max(one[operation] for one in every):.2f}× |"
            for operation, own in ratios(chosen).items()
        ]
        blocks += [
            "## The other machines",
            f"{len(paths)} machines ran the same program. The times above are those of the one "
            f"in the middle, by the geometric mean of FerrousDB / SQLite at {orders} orders. "
            f"This is that ratio there, and the lowest and the highest of the {len(paths)}:",
            "\n".join(
                ["| Operation | Above | Lowest | Highest |", "|---|---:|---:|---:|", *lines]
            ),
        ]
    return "\n\n".join(blocks) + "\n"


def times(row: dict) -> str:
    """As `times` in docs/promo/src/bench/data.ts, so that the words agree with the GIF."""
    return f"{max(ratio(row), 1 / ratio(row)):.1f}"


def alt(orders: str, rows: list[dict]) -> str:
    """What the GIF shows, in words."""
    ahead = sorted(
        (row for row in rows if not row["same"] and ratio(row) < 1), key=ratio
    )
    behind = sorted(
        (row for row in rows if not row["same"] and ratio(row) > 1),
        key=ratio,
        reverse=True,
    )
    same = [row for row in rows if row["same"] or ratio(row) == 1]
    said = [
        f"SQLite and FerrousDB race through the same work on {orders} orders: their logos run "
        "side by side, slowed down, each over the work it is doing. A chart then shows the "
        f"{len(rows)} operations."
    ]
    for name, won in (("FerrousDB", ahead), ("SQLite", behind)):
        if won:
            each = "; ".join(f"{row['operation']}, {times(row)} times" for row in won)
            said.append(f"{name} is faster in {len(won)}: {each}.")
    if same:
        each = "; ".join(row["operation"] for row in same)
        said.append(f"Both take the same time in {len(same)}: {each}.")
    return html.escape(" ".join(said), quote=False)


def readme(chosen: Path) -> str:
    table = read_table(chosen)
    orders, rows = read_rows(chosen, None)
    less = sum(1 for row in rows if not row["same"] and ratio(row) < 1)
    worst = max(rows, key=ratio)["operation"]
    at = [
        f"{cells[4]} at {size}"
        for size in sizes_of(table)
        for cells in table
        if cells[0] == worst and cells[1] == size
    ]
    said = (
        f"{measured(chosen)} [`docs/bench.md`](docs/bench.md) has every time. At {orders} "
        f"orders FerrousDB takes less time than SQLite in {less} of the {len(rows)} "
        f"operations. The one it does worst in is “{worst}”. There it takes this much of "
        f"SQLite's time: {listed(at)} orders."
    )
    return "\n".join(
        [
            "<picture>",
            '  <source media="(prefers-color-scheme: dark)" srcset="docs/images/bench-dark.gif">',
            f'  <img src="docs/images/bench-light.gif" width="840" alt="{alt(orders, rows)}">',
            "</picture>",
            "",
            textwrap.fill(said, 90, break_long_words=False, break_on_hyphens=False),
        ]
    )


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument(
        "bench", type=Path, nargs="+", help="what `ferrous-compat bench` printed"
    )
    parser.add_argument("--run", help="the address of the run that measured it")
    args = parser.parse_args()

    before = README.read_text(encoding="utf-8")
    head, start, rest = before.partition(START)
    _, end, tail = rest.partition(END)
    if not (start and end):
        sys.exit(f"{README}: no {START.strip()} and {END.strip()}")

    chosen = middle(args.bench)
    PAGE.write_text(page(args.bench, chosen, args.run), encoding="utf-8")
    README.write_text(head + start + readme(chosen) + end + tail, encoding="utf-8")
    print(f"{chosen}: written in {PAGE} and {README}")


if __name__ == "__main__":
    main()
