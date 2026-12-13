# FerrousDB desktop app: promotional video

What the README shows as `docs/images/gui-promo.gif`; `out/ferrousdb-gui.mp4` is the same at full size.
`make.sh` makes both again.

- Every picture of the app is the real window: `gui/examples/promo.rs` drives it with the keyboard
  and the mouse, as a person would, and keeps one frame every thirtieth of a second, at twice the
  size of the window.
- The icon is the app's own, in 3D: `blender/trace.py` traces each color of
  `gui/assets/icon/ferrousdb-1024.png`, and `blender/icon.py` extrudes the parts into an enamel badge
  on steel, animates it and renders it (EEVEE, with motion blur) on a clear background.
- The motion around them (camera, titles, the passage from one scene to the next) is composed with
  Remotion, in `src/`.

## What it has to do

It sits at the top of a README, where most people see it once, small, without sound, and it loops.

- The first picture is the last one, held: the icon, the name, what it is and where to get it. It is
  what shows while the GIF loads, and when motion is turned off, and the loop has no seam.
- Most of the time goes to the app working. What sets it apart, edits that wait as SQL you can read,
  comes first, and ends on the save.
- Every shot frames the window close enough that its text can be read at 800 pixels wide, and a
  caption is one line, placed where the window has nothing to read.
- One way from a scene to the next: the new one rises from below and pushes the old one up.
- Nothing is said that the picture does not show.

## Look

- Ground: the dark chrome of the app, `#14191d`, flat. No gradients, no glows.
- Type: Atkinson Hyperlegible Next for words, Atkinson Hyperlegible Mono for labels and addresses,
  the fonts of the app.
- Color means state, as in the app: Prussian blue `#7cb7de` for actions, ochre `#e3b85b` for an
  edit, hematite `#f0998e` for a deletion or an error, green earth `#88c7a3` for something new.
- Motion: the window moves as a solid object in 3D, and holds still while something happens in
  it; words come in one by one, with springs that settle without bouncing.

## Scenes, at 30 frames a second

| # | Time | On screen | Words |
|---|------|-----------|-------|
| 1 | 0.0–1.5 s | The icon, the name, what it is, where to get it: the last picture of the video | **FerrousDB** · An embedded SQL database, and a window onto it. · Desktop app for Linux, macOS and Windows |
| 2 | 1.0–6.5 s | Close on the grid: a city turns ochre, a row hematite; the camera goes down to the new row in green and the review, three statements of SQL; saved, and the window says so | **Edit** · Edits wait as SQL you can read. |
| 3 | 6.1–10.2 s | A query typed; the editor offers the name of a table, and it is taken; run, the rows and how long it took | **Query** · Write SQL, with completion. |
| 4 | 9.7–11.9 s | Close on an error; a ring is drawn around the word it is about, over its message | **Errors** · Errors point at the word. |
| 5 | 11.5–13.3 s | The diagram of the four tables, close enough to read the columns | **Schema** · See how your tables connect. |
| 6 | 12.9–14.9 s | The same window twice, light and in English, dark and in Portuguese | Light or dark. English or Português. |
| 7 | 14.5–19.8 s | The tile comes forward from the dark, the horse, its blanket, the stripes and the dot land on it; the words come, and it holds | as 1 |

# The benchmark, as races

What the README shows as `docs/images/bench-light.gif` and `bench-dark.gif`. `src/bench/` draws them
and `compat/tools/bench_gif.py` renders them from what `ferrous-compat bench` printed: the times, who
wins and by how much are never written here.

- The two logos are the runners. They leave the chart to race and come back to it, and are never
  cut. Both are on a tile of the same size: the mark of the SQLite logo, from `art/sqlite370.svg` of its
  source tree, and the icon of the app.
- A runner is as far along as the share of its own time that has passed, and both are slowed down
  alike, as the corner of the picture says. A mark stays where the slower one was when the other
  was done: that distance is the result.
- A lane shows the work, and only what was seen to happen: the orders that fall in their groups, the
  `fsync`s that are waited for, the pages of an index or the count that is kept, the rows written.
- The races are four that differ in why, the load among them, which SQLite won until the prepared
  inserts were made faster. The chart has every operation that was measured, whoever wins it.
- Blue is SQLite and coral is FerrousDB, from their logos. Words are in the ink of the page, on the
  page's own background.
- The first picture is the last one, the chart: it is what shows while the GIF loads and where
  motion is turned off.
- On its way back to the start a runner sweeps its lane, the old race before it and the new one
  behind. It reads better than a fade, and a GIF pays for every step of a fade.

| Time | On screen |
|------|-----------|
| 0.0–1.3 s | The chart |
| 1.3–5.3 s | `GROUP BY`: grey squares, mixed, become four rows of one tint each |
| 5.3–9.3 s | One `INSERT`: the disks to wait for, and a ring around the tile that waits |
| 9.3–13.3 s | Open and `count(*)`: the pages of an index, against one number |
| 13.3–17.3 s | The load: rows laid where there was nothing |
| 17.3–22.5 s | The chart again: the bars grow from the axis, and it holds |
