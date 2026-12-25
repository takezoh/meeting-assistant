"""What each meeting app shows on screen, and how to read it.

The voting and naming logic in assign_speakers.py and the label matching in
_speaker_core.py are the same for every app.  What differs per app lives here:

- the speaking cues (Meet: blue sound-wave dots and an outline drawn outside the tile;
  Zoom: a green outline drawn inside the tile);
- where the name label sits in a tile and how big it is;
- the default tile layouts and the gap between tiles.

The app is taken from the recording's `com.meeting-assistant.app` tag (see app_for_video),
so a run on a Zoom recording cannot silently use Meet's cues.

Coordinates are native pixels of the recording (Meet 2880x1566 and Zoom web 1440x782 in the
recordings measured so far).  Callers that feed downscaled frames pass a `scale`.
"""
from __future__ import annotations

import json
import subprocess
from dataclasses import dataclass, field
from typing import Callable

import numpy as np

from _speaker_core import Layout, parse_layout, read_tiles, shift_box

# ---------------------------------------------------------------- Google Meet

# Outer edges of the 2x2 Meet gallery in a 2880x1566 frame.  Re-measured 2026-11-26 on 27
# frames of the 2026-11-20 recording (pixels that are not the background in most frames): tiles
# at x 330-1427 and 1452-2551, y 130-747 and 772-1389.  The earlier value (317,151,2592,1382) was
# off by up to 41 px.  If the window size differs, run propose_tiles.py or re-measure, and verify
# with check_frame.py before trusting any attribution.
MEET_GALLERY_BOX = (330, 130, 2551, 1389)
# Name label: (inset from the tile's left, inset from its bottom, width, height).
MEET_LABEL = (25, 55, 260, 50)

# Where the blue active-speaker indicator sits inside a tile.
IND_INSET_RIGHT = 20
IND_INSET_TOP = 10
IND_W = 110
IND_H = 55
MIN_BLUE = 0.015

# A speaking tile gets a coloured outline drawn just outside its edge: blue for a camera,
# a colour taken from the avatar for a camera-off tile (orange was seen).  Camera-off tiles
# show no blue indicator at all, so only the outline finds them.  The ring sits 1-6 px
# outside the tile, so the layout's edges must be accurate to a few pixels.  Meet shifts
# tiles by ~5 px at times, which pushes one side's ring into the tile; so each side is
# measured alone and the third-best side decides (an outline lights all four).  Measured in
# a screen-share strip at 1920 px: lit tiles 0.71-1.00, all others 0.00; a shifted unlit tile
# lit one side to 0.18.
BORDER_NEAR = 1
BORDER_FAR = 6
BORDER_MARGIN = 40   # skip the rounded corners
BORDER_MIN = 0.5


def indicator_box(tile_box, scale: float = 1.0) -> tuple[int, int, int, int]:
    _x1, y1, x2, _y2 = tile_box
    right = x2 - IND_INSET_RIGHT
    left = right - IND_W
    top = y1 + IND_INSET_TOP
    bottom = top + IND_H
    return tuple(round(v * scale) for v in (left, top, right, bottom))  # type: ignore[return-value]


def blueness(region: np.ndarray) -> float:
    """Fraction of pixels matching Meet's active-speaker blue."""
    r = region[..., 0].astype(int)
    g = region[..., 1].astype(int)
    b = region[..., 2].astype(int)
    mask = (b > 200) & ((b - r) > 40) & ((b - g) > 20)
    return float(mask.mean())


def meet_indicator(im: np.ndarray, tile_box, scale: float) -> float:
    x1, y1, x2, y2 = indicator_box(tile_box, scale)
    return blueness(im[y1:y2, x1:x2])


def meet_border(im: np.ndarray, tile_box, scale: float) -> float:
    """Third-best side's fraction of non-dark pixels in a thin strip just outside the tile.
    Outside a tile is Meet's dark background unless the speaking outline is drawn."""
    x1, y1, x2, y2 = (round(v * scale) for v in tile_box)
    near = max(1, round(BORDER_NEAR * scale))
    far = max(near + 1, round(BORDER_FAR * scale))
    m = round(BORDER_MARGIN * scale)
    strips = [im[max(y1 - far, 0):max(y1 - near, 0), x1 + m:x2 - m],
              im[y2 + near:y2 + far, x1 + m:x2 - m],
              im[y1 + m:y2 - m, max(x1 - far, 0):max(x1 - near, 0)],
              im[y1 + m:y2 - m, x2 + near:x2 + far]]
    sides = sorted((float((s.reshape(-1, 3).max(axis=1) > 100).mean()) if s.size else 0.0)
                   for s in strips)
    return sides[1]


# ---------------------------------------------------------------- Zoom (web client)

# Name label: a dark plate at the tile's bottom-left, ~22 px high at 1440x782.
ZOOM_LABEL = (6, 4, 120, 22)

# Zoom marks the speaker with a ~2 px green outline drawn just inside the tile; its tiles
# touch each other, so there is no background to look at outside them.  Each side's strip
# 0-ZOOM_INNER px inside the edge is measured alone and the third-best side decides.
ZOOM_INNER = 3
ZOOM_MIN = 0.5


def greenness(region: np.ndarray) -> np.ndarray:
    """Per-pixel mask of Zoom's speaker green."""
    r = region[..., 0].astype(int)
    g = region[..., 1].astype(int)
    b = region[..., 2].astype(int)
    return (g > 150) & ((g - r) > 60) & ((g - b) > 40)


def zoom_outline(im: np.ndarray, tile_box, scale: float) -> float:
    """Third-best side's share of positions with Zoom green in a strip just inside the tile
    edge.  The tile box is the tile's own edges (x2, y2 inclusive)."""
    x1, y1, x2, y2 = (round(v * scale) for v in tile_box)
    d = max(2, round(ZOOM_INNER * scale))
    mx = max(1, (x2 - x1) // 10)
    my = max(1, (y2 - y1) // 10)
    strips = [im[y1:y1 + d, x1 + mx:x2 - mx], im[y2 + 1 - d:y2 + 1, x1 + mx:x2 - mx],
              im[y1 + my:y2 - my, x1:x1 + d], im[y1 + my:y2 - my, x2 + 1 - d:x2 + 1]]
    sides = sorted((float(greenness(s).any(axis=0 if k < 2 else 1).mean()) if s.size else 0.0)
                   for k, s in enumerate(strips))
    return sides[1]


# ---------------------------------------------------------------- apps


@dataclass(frozen=True)
class Cue:
    measure: Callable[[np.ndarray, tuple, float], float]
    threshold: float


@dataclass(frozen=True)
class App:
    key: str
    label: tuple[int, int, int, int]
    gap: int                                   # px between tiles in a grid layout
    default_layouts: tuple[str, ...]           # empty: the layout must be measured
    measures: dict[str, Cue] = field(default_factory=dict)
    cues: dict[str, tuple[str, ...]] = field(default_factory=dict)  # --cue value -> measures (any lit)
    default_cue: str = ""
    # Whether one chunk's own video may correct its voice label (override, and the per-chunk
    # vote inside a label that looks mixed).  It needs a cue that follows the voice closely.
    chunk_video: bool = True

    def layout(self, spec: str) -> Layout:
        return parse_layout(spec, self.label, self.gap)

    def layouts(self, specs: list[str] | None) -> list[Layout]:
        specs = specs or list(self.default_layouts)
        if not specs:
            raise SystemExit(f"{self.key}: no default layout; measure the tiles and pass --layout "
                             f"(see references/visual-cues.md)")
        return [self.layout(s) for s in specs]

    def check_cue(self, cue: str | None) -> str:
        cue = cue or self.default_cue
        if cue not in self.cues:
            raise SystemExit(f"{self.key}: --cue must be one of {sorted(self.cues)}")
        return cue

    def lit(self, im: np.ndarray, tile_box, scale: float, cue: str) -> bool:
        return any(self.measures[m].measure(im, tile_box, scale) >= self.measures[m].threshold
                   for m in self.cues[cue])


MEET = App(
    key="meet",
    label=MEET_LABEL,
    gap=25,
    default_layouts=(f"2x2@{','.join(map(str, MEET_GALLERY_BOX))}",),
    measures={"indicator": Cue(meet_indicator, MIN_BLUE), "border": Cue(meet_border, BORDER_MIN)},
    cues={"indicator": ("indicator",), "border": ("border",), "both": ("indicator", "border")},
    default_cue="indicator",
)

ZOOM = App(
    key="zoom",
    label=ZOOM_LABEL,
    gap=2,
    default_layouts=(),
    measures={"outline": Cue(zoom_outline, ZOOM_MIN)},
    cues={"outline": ("outline",)},
    default_cue="outline",
    # Zoom's outline jumps to whoever made the latest sound, a listener's back-channel
    # included, and stays there until someone else is heard; it is lit 97 % of the time.
    # Measured on 2026-11-24 (47 min, 3 remote): while one person spoke for 16 s it moved between
    # his tile and a listener's; his voice label agreed with the video only 75 % even in chunks of
    # 4 s and more, at any time shift; where voice and video disagreed on long chunks the
    # content sided with the voice.  So the video only names whole labels here.
    chunk_video=False,
)

APPS = {"meet": MEET, "zoom": ZOOM}
# com.meeting-assistant.app tag -> app key
APP_TAGS = {"GoogleMeet": "meet", "ZoomWeb": "zoom"}


def probe_video(path: str) -> tuple[str | None, int, int]:
    """(com.meeting-assistant.app tag, width, height) of a recording."""
    out = subprocess.run(["ffprobe", "-v", "error", "-print_format", "json", "-show_format",
                          "-show_streams", "-select_streams", "v:0", path],
                         capture_output=True, text=True, check=True).stdout
    d = json.loads(out)
    tag = (d.get("format", {}).get("tags") or {}).get("com.meeting-assistant.app")
    st = d["streams"][0]
    return tag, int(st["width"]), int(st["height"])


def app_named(key: str | None, tag: str | None = None) -> App:
    """--app if given, else the recording's tag.  An unknown app is an error: the video
    cues of one app give wrong answers on another."""
    if key:
        if key not in APPS:
            raise SystemExit(f"--app must be one of {sorted(APPS)}")
        return APPS[key]
    if tag in APP_TAGS:
        return APPS[APP_TAGS[tag]]
    raise SystemExit(f"no screen reader for app {tag!r}; pass --app {'/'.join(APPS)} if the video "
                     f"really is one of them, or name the voice labels by content")


def detect_speaker(im: np.ndarray, layout: Layout, refs: dict[str, np.ndarray], app: App,
                   cue: str, self_name: str | None, scale: float = 1.0) -> tuple[str | None, dict]:
    """What the timeline sees in one frame: confident tile names, every measure per tile,
    and the speaker when exactly one named tile other than the user's is lit (the rule
    assign_speakers uses).  The cues are read where the label match found each tile."""
    read = read_tiles(im, layout.boxes, refs, scale, label=layout.label)
    tile_name = {pos: name for pos, (name, _o) in read.items()}
    measures: dict[str, dict[str, float]] = {}
    lit = []
    for pos, box0 in layout.boxes.items():
        box = shift_box(box0, read[pos][1])
        measures[pos] = {m: c.measure(im, box, scale) for m, c in app.measures.items()}
        if app.lit(im, box, scale, cue):
            lit.append(pos)
    meta = {"tile_name": tile_name, "measures": measures, "lit": lit,
            "offset": {pos: off for pos, (_n, off) in read.items()}}
    people = [tile_name[p] for p in lit if tile_name[p] and tile_name[p] != self_name]
    if len(people) == 1 and all(tile_name[p] for p in lit):
        return people[0], meta
    return None, meta
