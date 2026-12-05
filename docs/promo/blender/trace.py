"""Turns the app icon into outlines, one set per part, for `icon.py` to extrude.

Only numpy: it runs in Blender's Python as well as in any other. Points are in
pixels of the icon, x to the right and y down from its top left corner.
"""

import numpy as np

# The four colors of the icon, as it was drawn.
PALETTE = {
    "cream": (0.94, 0.94, 0.84),
    "plum": (0.16, 0.01, 0.18),
    "cyan": (0.0, 0.68, 0.75),
    "coral": (0.94, 0.38, 0.31),
}


def nearest(rgba):
    """For each color of the palette, the pixels nearest it, inside the tile."""
    names = list(PALETTE)
    colors = np.array([PALETTE[name] for name in names])
    distance = ((rgba[..., None, :3] - colors) ** 2).sum(-1)
    which = distance.argmin(-1)
    which[rgba[..., 3] < 0.5] = -1
    return {name: which == i for i, name in enumerate(names)}


def dilate(mask, r):
    out = mask.copy()
    for s in range(1, r + 1):
        out[s:, :] |= mask[:-s, :]
        out[:-s, :] |= mask[s:, :]
    rows = out.copy()
    for s in range(1, r + 1):
        out[:, s:] |= rows[:, :-s]
        out[:, :-s] |= rows[:, s:]
    return out


def close(mask, r):
    return ~dilate(~dilate(mask, r), r)


def blur(field, r):
    """A box blur, twice, so the outlines are smooth curves and not steps."""
    out = field.astype(np.float64)
    for _ in range(2):
        for axis in (0, 1):
            pad = [(r, r) if a == axis else (0, 0) for a in (0, 1)]
            padded = np.pad(out, pad, mode="edge")
            n = out.shape[axis]
            total = np.zeros_like(out)
            for s in range(2 * r + 1):
                total += padded[s : s + n] if axis == 0 else padded[:, s : s + n]
            out = total / (2 * r + 1)
    return out


# Marching squares. A cell's corners are top left 8, top right 4, bottom right
# 2 and bottom left 1; its edges are T, R, B and L.
SEGMENTS = {
    1: [("L", "B")],
    2: [("B", "R")],
    3: [("L", "R")],
    4: [("T", "R")],
    6: [("T", "B")],
    7: [("T", "L")],
    8: [("T", "L")],
    9: [("T", "B")],
    11: [("T", "R")],
    12: [("L", "R")],
    13: [("B", "R")],
    14: [("L", "B")],
}
# The two corners that are in touch through the middle, or not.
SADDLES = {
    5: ([("T", "L"), ("B", "R")], [("T", "R"), ("L", "B")]),
    10: ([("T", "R"), ("L", "B")], [("T", "L"), ("B", "R")]),
}


def outlines(field, level=0.5):
    """The closed lines where `field` crosses `level`."""
    f = np.pad(field.astype(np.float64), 1)
    inside = f > level
    case = (
        inside[:-1, :-1] * 8 + inside[:-1, 1:] * 4 + inside[1:, 1:] * 2 + inside[1:, :-1] * 1
    )

    def edge(i, j, side):
        return {
            "T": ("h", i, j),
            "B": ("h", i + 1, j),
            "L": ("v", i, j),
            "R": ("v", i, j + 1),
        }[side]

    def point(key):
        kind, i, j = key
        if kind == "h":
            a, b = f[i, j], f[i, j + 1]
            return (j + (level - a) / (b - a) - 1.0, i - 1.0)
        a, b = f[i, j], f[i + 1, j]
        return (j - 1.0, i + (level - a) / (b - a) - 1.0)

    links = {}
    for i, j in np.argwhere((case != 0) & (case != 15)):
        c = int(case[i, j])
        if c in SADDLES:
            middle = (f[i, j] + f[i, j + 1] + f[i + 1, j + 1] + f[i + 1, j]) / 4
            segments = SADDLES[c][0 if middle > level else 1]
        else:
            segments = SEGMENTS[c]
        for a, b in segments:
            a, b = edge(i, j, a), edge(i, j, b)
            links.setdefault(a, []).append(b)
            links.setdefault(b, []).append(a)

    loops = []
    seen = set()
    for start in links:
        if start in seen:
            continue
        loop = [start]
        seen.add(start)
        previous, current = None, start
        while True:
            options = [n for n in links[current] if n != previous]
            following = options[0] if options else links[current][0]
            if following == start or following in seen:
                break
            loop.append(following)
            seen.add(following)
            previous, current = current, following
        if len(loop) >= 8:
            loops.append(np.array([point(key) for key in loop]))
    return loops


def simplify(loop, tolerance):
    """Ramer-Douglas-Peucker, for a closed line."""
    n = len(loop)
    far = int(np.argmax(((loop - loop[0]) ** 2).sum(1)))
    keep = np.zeros(n, dtype=bool)
    keep[0] = keep[far] = True
    stack = [(0, far), (far, n)]
    while stack:
        a, b = stack.pop()
        if b - a < 2:
            continue
        end = loop[b % n]
        inner = loop[a + 1 : b]
        d = end - loop[a]
        length = np.hypot(*d)
        if length == 0:
            dist = np.hypot(*(inner - loop[a]).T)
        else:
            dist = np.abs(d[0] * (inner[:, 1] - loop[a][1]) - d[1] * (inner[:, 0] - loop[a][0]))
            dist /= length
        k = int(np.argmax(dist))
        if dist[k] > tolerance:
            mid = a + 1 + k
            keep[mid] = True
            stack += [(a, mid), (mid, b)]
    return loop[keep]


def area(loop):
    x, y = loop[:, 0], loop[:, 1]
    return 0.5 * float((x * np.roll(y, -1) - np.roll(x, -1) * y).sum())


def parts(rgba):
    """The outlines of each part of the icon, from the bottom up.

    The tile; the horse, with the holes of its eye and mouth; the blanket on its
    back, whole; the stripes across the blanket; the dot at its collar.
    """
    colors = nearest(rgba)
    cream, plum, cyan, coral = (colors[k] for k in ("cream", "plum", "cyan", "coral"))
    blanket = close(cyan, 10) & (cyan | cream)
    stripes = blanket & cream
    horse = plum | cyan | coral | blanket
    fields = {
        "tile": rgba[..., 3],
        "horse": blur(horse, 1),
        "blanket": blur(blanket, 1),
        "stripes": blur(stripes, 1),
        "dot": blur(coral, 1),
    }
    out = {}
    for name, field in fields.items():
        # The tile is seen largest, as its round corners turn to the light.
        tolerance = 0.04 if name == "tile" else 0.2
        loops = [simplify(loop, tolerance) for loop in outlines(field)]
        out[name] = [loop for loop in loops if abs(area(loop)) > 30.0]
    return out
