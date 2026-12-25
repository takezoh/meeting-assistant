"""App-independent helpers for reading meeting tiles: layouts and name-label matching.

What a meeting app draws (speaking cues, label size, default layouts) lives in
screen_apps.py.  Everything here works the same for Google Meet and Zoom.

A layout is written `ROWSxCOLS@x1,y1,x2,y2@LABEL` (an even grid: outer edges of all
tiles) or `tiles@x1,y1,x2,y2;...@LABEL` (tile by tile); see parse_layout.  All
coordinates are native pixels of the recording; callers that feed downscaled frames pass
a `scale` factor.
"""
from __future__ import annotations

from dataclasses import dataclass

import numpy as np
from PIL import Image

Box = tuple[int, int, int, int]
# Name label geometry: (inset from the tile's left, inset from its bottom, width, height).
LabelGeom = tuple[int, int, int, int]


def tile_boxes(rows: int, cols: int, gallery: Box, gap: int) -> dict[str, Box]:
    """Return {position_label: (x1, y1, x2, y2)} for each tile.

    Position labels for 2x2 are TL/TR/BL/BR.  For other grids they are R<r>C<c>
    (1-indexed), e.g. R1C1 / R1C2 / R2C1 ...
    """
    x1, y1, x2, y2 = gallery
    tile_w = (x2 - x1 - gap * (cols - 1)) // cols
    tile_h = (y2 - y1 - gap * (rows - 1)) // rows
    boxes: dict[str, Box] = {}
    for r in range(rows):
        for c in range(cols):
            tx1 = x1 + c * (tile_w + gap)
            ty1 = y1 + r * (tile_h + gap)
            pos = ["TL", "TR", "BL", "BR"][r * cols + c] if (rows, cols) == (2, 2) else f"R{r + 1}C{c + 1}"
            boxes[pos] = (tx1, ty1, tx1 + tile_w, ty1 + tile_h)
    return boxes


@dataclass
class Layout:
    spec: str
    boxes: dict[str, Box]
    label: LabelGeom


def parse_label(s: str, default: LabelGeom) -> LabelGeom:
    """`BOTTOM` or `BOTTOM,LEFT,W,H` (native px); missing parts keep the app's default."""
    if not s:
        return default
    v = [int(x) for x in s.split(",")]
    if len(v) == 1:
        return (default[0], v[0], default[2], default[3])
    if len(v) == 4:
        return (v[1], v[0], v[2], v[3])
    raise ValueError(f"label {s!r}: give BOTTOM or BOTTOM,LEFT,W,H")


def parse_layout(spec: str, default_label: LabelGeom, gap: int) -> Layout:
    """`ROWSxCOLS@x1,y1,x2,y2[@LABEL]` or `tiles@x1,y1,x2,y2;x1,y1,x2,y2;...[@LABEL]`, in
    native pixels.  The tile-by-tile form is for rows of unequal tiles (a centred short row,
    Zoom's strip); its positions are T1, T2, ...  LABEL is `BOTTOM` (the label's inset from
    the tile bottom) or `BOTTOM,LEFT,W,H`; omitted, the app's label geometry is used.
    `gap` is the app's spacing between tiles in the grid form."""
    grid, _, rest = spec.partition("@")
    box_s, _, lb_s = rest.partition("@")
    label = parse_label(lb_s, default_label)
    if grid.lower() == "tiles":
        boxes: dict[str, Box] = {}
        for k, item in enumerate(t for t in box_s.split(";") if t.strip()):
            b = tuple(int(v) for v in item.split(","))
            if len(b) != 4:
                raise ValueError(f"layout {spec!r}: tile {k + 1} needs four numbers x1,y1,x2,y2")
            boxes[f"T{k + 1}"] = b  # type: ignore[assignment]
        return Layout(spec, boxes, label)
    rows, _, cols = grid.lower().partition("x")
    gallery = tuple(int(v) for v in box_s.split(",")) if box_s else ()
    if len(gallery) != 4:
        raise ValueError(f"layout {spec!r}: the tile area needs four numbers x1,y1,x2,y2")
    return Layout(spec, tile_boxes(int(rows), int(cols), gallery, gap), label)  # type: ignore[arg-type]


def label_box(tile_box: Box, scale: float, label: LabelGeom) -> Box:
    x1, _y1, _x2, y2 = tile_box
    inset_left, inset_bottom, w, h = label
    left = x1 + inset_left
    bottom = y2 - inset_bottom
    return tuple(round(v * scale) for v in (left, bottom - h, left + w, bottom))  # type: ignore[return-value]


def name_label_hash(region: np.ndarray, size: tuple[int, int] = (25, 130)) -> np.ndarray:
    """Compact 2D feature map of a name-label region (white text, dark plate)."""
    gray = region.mean(axis=-1)
    mask = (gray > 180).astype(np.uint8) * 255
    pil = Image.fromarray(mask).resize((size[1], size[0]))
    return np.asarray(pil, dtype=np.float32)


def person(ref_key: str) -> str:
    """A reference key is a name, or `name|variant` for another look of the same label
    (Zoom puts a red muted-mic icon before the name and shifts the text ~16 px)."""
    return ref_key.split("|", 1)[0]


# Apps move tiles by a few pixels (Meet: +5 px when the outline of a speaking tile is drawn
# in the screen-share strip), and a 3 px shift halved the score of the right name.  So the
# label is compared at every offset within +-SHIFT_CELLS_X / +-SHIFT_CELLS_Y hash cells
# (for Meet's 260x50 label a cell is 2 px: +-12 / +-6 px), and the best offset counts.
SHIFT_CELLS_X = 6
SHIFT_CELLS_Y = 3


def label_matches(im: np.ndarray, tile_box: Box, refs: dict[str, np.ndarray], scale: float,
                  label: LabelGeom) -> dict[str, tuple[float, tuple[int, int]]]:
    """{person: (best similarity over their references and the shifts, (dx, dy) native px
    where it was found)}.  The offset of the matching person is how far the tile has moved."""
    ref_h, ref_w = next(iter(refs.values())).shape
    _l, _b, w, h = label
    cx, cy = SHIFT_CELLS_X, SHIFT_CELLS_Y
    px, py = cx * w / ref_w, cy * h / ref_h          # the same shift in native px
    lx1, ly1, lx2, ly2 = label_box(tile_box, 1.0, label)
    x1, y1, x2, y2 = (max(0, round(v * scale)) for v in (lx1 - px, ly1 - py, lx2 + px, ly2 + py))
    big = name_label_hash(im[y1:y2, x1:x2], size=(ref_h + 2 * cy, ref_w + 2 * cx))
    win = np.lib.stride_tricks.sliding_window_view(big, (ref_h, ref_w)).reshape(-1, ref_h * ref_w)
    win = win - win.mean(axis=1, keepdims=True)
    win /= np.maximum(np.linalg.norm(win, axis=1, keepdims=True), 1e-6)
    keys = list(refs)
    r = np.stack([refs[k].reshape(-1) for k in keys]).astype(np.float32)
    r = r - r.mean(axis=1, keepdims=True)
    r /= np.maximum(np.linalg.norm(r, axis=1, keepdims=True), 1e-6)
    sims = win @ r.T                      # (windows, references)
    arg = sims.argmax(axis=0)
    out: dict[str, tuple[float, tuple[int, int]]] = {}
    for k, key in enumerate(keys):
        iy, ix = divmod(int(arg[k]), 2 * cx + 1)
        score = float(sims[arg[k], k])
        who = person(key)
        if who not in out or score > out[who][0]:
            out[who] = (score, (round((ix - cx) * w / ref_w), round((iy - cy) * h / ref_h)))
    return out


def shift_box(box: Box, offset: tuple[int, int]) -> Box:
    dx, dy = offset
    x1, y1, x2, y2 = box
    return (x1 + dx, y1 + dy, x2 + dx, y2 + dy)


def read_tiles(
    im: np.ndarray,
    boxes: dict[str, Box],
    refs: dict[str, np.ndarray],
    scale: float,
    min_score: float = 0.3,
    min_margin: float = 0.15,
    *,
    label: LabelGeom,
) -> dict[str, tuple[str | None, tuple[int, int]]]:
    """{pos: (name or None, (dx, dy) by which the tile has moved)}.  A tile is named only
    when its label clearly matches one person: best score >= min_score and >= min_margin
    above the runner-up, and no other tile claims the same person with a higher score.
    Frames whose layout matches none of the given ones give no names instead of wrong ones.

    Measured: in Meet's settled 2x2 gallery the right name scored 0.7-0.97; with the boxes
    off (screen share, spotlight) scores stayed below ~0.4 with no clear winner; one tile was
    once read as a second 鈴木 (0.69 vs 0.50).  In Meet's screen-share strip with the shift
    search: right name 0.84-1.00, runner-up <= 0.54."""
    best: dict[str, tuple[str, float, tuple[int, int]]] = {}
    for pos, box in boxes.items():
        m = label_matches(im, box, refs, scale, label)
        scores = sorted(((s, n) for n, (s, _o) in m.items()), reverse=True)
        top = scores[0]
        second = scores[1][0] if len(scores) > 1 else -1.0
        if top[0] >= min_score and top[0] - second >= min_margin:
            best[pos] = (top[1], top[0], m[top[1]][1])
    out: dict[str, tuple[str | None, tuple[int, int]]] = {pos: (None, (0, 0)) for pos in boxes}
    for pos, (name, score, off) in best.items():
        rivals = [s for p, (n, s, _o) in best.items() if n == name and p != pos]
        if all(score > s for s in rivals):
            out[pos] = (name, off)
    return out


def named_count(read: dict[str, tuple[str | None, tuple[int, int]]]) -> int:
    return sum(1 for n, _o in read.values() if n)


def load_refs(path: str) -> dict[str, np.ndarray]:
    data = np.load(path)
    return {k: data[k] for k in data.files}
