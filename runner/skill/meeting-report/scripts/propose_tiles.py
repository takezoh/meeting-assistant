#!/usr/bin/env python3
"""Propose tile layouts, the tile-name mapping and the speaking cue from frames, with the macOS
Vision framework (text recognition and face detection, on the machine).

Usage:
  propose_tiles.py --app meet --frames <workspace>/mins/*.jpg [--self NAME] --out <workspace>/tiles.json

Steps
  1. Vision reads every frame's text (ja/en) and finds faces.
  2. Frames are grouped by layout: frames whose background mask looks the same.
  3. In each group, tiles are the areas that are not the app's background in most of the
     group's frames.  One frame is not enough: dark video looks like the background
     (measured 2026-11-26: single-frame segmentation was off by 10-123 px on 3 of 5 frames, and
     merged the tiles on another).  Each edge is then moved inward past a speaking outline,
     which is drawn only while that tile is lit.
  4. A tile is named by the short text in its bottom-left corner; a name must be read in at
     least two of the group's frames (shared-screen text moves, labels stay) and as white text
     at least once (a button or a toolbar control there is not).  A name read in one layout and
     few frames is kept only when its tile looks like the other people's (someone who joined
     late or left early); shared-screen and chat text sit on far bigger regions.
  5. Camera on/off per name: a camera tile shows a face in some frames, an avatar or an initial
     never.  Measured 2026-11-26 on 28 Meet tiles: 28/28 right, profile-photo avatars included;
     Meet's camera-off tiles show no blue dots, so a camera-off remote person makes the
     suggested cue `both` (it also needs the edges accurate to a few px: run check_frame.py).

It also writes, per name, the first and last frame time at which the name was read as text
(`seen`, from the frame numbers and --every); assign_speakers.py --seen uses it.

The number of people of an account is never taken from the picture: the camera may be off or
people may sit outside it.  This script only proposes; check every layout with check_frame.py.

Measured 2026-11-26 (macOS Vision, accurate level): Meet labels read on 26 of 29 tiles (three
misreadings were one character each), 0.1-1.7 s per frame; Zoom's 1440x782 strip labels only
2 of 8, also at 2x upscale, so on Zoom the layout and names still come from reading a frame.
"""
import argparse
import difflib
import json
import re
import sys
import unicodedata
from collections import Counter, defaultdict

import numpy as np
from PIL import Image
from scipy import ndimage

from screen_apps import APPS

BG_DIFF = 14            # max channel difference from the background colour still counted as background
TILE_SHARE = 0.6        # a pixel is tile when it is not background in this share of the group's frames
EDGE_SHARE = 0.85       # an edge line must be tile in this share of frames (an outline is lit less often)
EDGE_SEARCH = 12        # px an edge may move inward past an outline
MIN_TILE_H = 0.10       # tiles are at least this share of the frame height (bars and buttons are not)
MIN_TILE_W = 0.05
MIN_GROUP = 3           # tiles are proposed only from layouts seen in at least this many frames
CAMERA_ON_SHARE = 0.2   # a tile with a face in at least this share of its frames has a camera
NAME_MAX = 48
RECUR_SHARE = 0.2       # texts in at least this share of frames are used to tell layouts apart
SAME_LAYOUT_SHARE = 0.6 # ... and this share of the shared ones must not have moved
NAME_SHARE = 0.4        # a name is read in at least two layouts or in this share of all frames,
SAME_SIZE = 0.04        # or its tile is within this share of another named tile's width and height
INSET_TOL = 10          # and its label sits within this many px of the layout's usual label inset
# A region whose name sits more than this far above its bottom is several tiles merged: the name
# belongs to the bottom-left one.  Real tiles read 2-30 px on 12 Meet recordings; merged regions
# 44, 78 and 159.  They merge when one person speaks in most of a stretch's frames: Meet's faint
# glow around a speaking tile (40-75 against a background of 19) fills the gaps next to it.
INSET_MAX = 40
# Meet draws a name as white text, so a name must be read as white at least once.  Measured
# 2026-11-26 on 11 recordings: the brightest 2 % of a real name's text box reached 248-255 in some
# read of every name, but fell to 176 while the whole window was dimmed, and to 112 for a name on
# a light avatar; texts taken for names that were not names never got above 204 (a Gemini tip's
# "Don't show again" button, dark text on light blue), 149 (a toolbar control) and 170 (a garbled
# read).
WHITE_TEXT = 235


def vision_read(path: str) -> dict:
    """Text lines (with boxes in pixels, top-left origin) and face boxes from macOS Vision."""
    import Vision
    from Foundation import NSURL
    w, h = Image.open(path).size
    handler = Vision.VNImageRequestHandler.alloc().initWithURL_options_(NSURL.fileURLWithPath_(path), {})
    text = Vision.VNRecognizeTextRequest.alloc().init()
    text.setRecognitionLevel_(Vision.VNRequestTextRecognitionLevelAccurate)
    text.setRecognitionLanguages_(["ja-JP", "en-US"])
    text.setUsesLanguageCorrection_(False)
    faces = Vision.VNDetectFaceRectanglesRequest.alloc().init()
    handler.performRequests_error_([text, faces], None)

    def box(o):
        bb = o.boundingBox()
        return [bb.origin.x * w, (1 - bb.origin.y - bb.size.height) * h,
                (bb.origin.x + bb.size.width) * w, (1 - bb.origin.y) * h]
    lines = []
    for o in text.results() or []:
        cands = o.topCandidates_(1)
        if cands:
            lines.append({"text": str(cands[0].string()), "box": box(o)})
    return {"w": w, "h": h, "texts": lines, "faces": [box(o) for o in faces.results() or []]}


def background(im: np.ndarray) -> np.ndarray:
    """The app's flat background: the median colour of the frame's outer border."""
    border = np.concatenate([im[:4].reshape(-1, 3), im[-4:].reshape(-1, 3), im[:, :4].reshape(-1, 3),
                             im[:, -4:].reshape(-1, 3)])
    return np.median(border, axis=0)


def not_background(im: np.ndarray, bg: np.ndarray) -> np.ndarray:
    return np.abs(im.astype(np.int16) - bg.astype(np.int16)).max(axis=2) > BG_DIFF


def middle_texts(read: dict) -> dict[str, tuple[float, float]]:
    """Short texts outside the app's top bar and toolbar: {text: (left, bottom)}.  Name labels
    are among them; when the layout changes, they move."""
    out = {}
    for t in read["texts"]:
        s = norm_name(t["text"])
        x1, _y1, _x2, y2 = t["box"]
        if s and len(s) <= NAME_MAX and 0.07 * read["h"] < y2 < 0.9 * read["h"]:
            out[s] = (x1, y2)
    return out


def same_layout(a: dict, b: dict, keep: set, tol: float = 16) -> bool:
    """Two frames show the same layout when at least two recurring texts (name labels, fixed
    parts of a shared screen) appear in both and most of them have not moved.  Video content
    and speaking outlines do not move text; a scrolled shared screen moves only some of it."""
    common = [k for k in a if k in b and k in keep]
    if len(common) < 2:
        return False
    still = sum(abs(a[k][0] - b[k][0]) <= tol and abs(a[k][1] - b[k][1]) <= tol for k in common)
    return still >= SAME_LAYOUT_SHARE * len(common)


def refine(share: np.ndarray, box: list[int]) -> list[int]:
    """Move each edge inward past lines that are tile only part of the time (an outline)."""
    x1, y1, x2, y2 = box

    def line_ok(vals):
        n = len(vals)
        mid = vals[n // 10: n - n // 10] if n > 10 else vals
        return np.median(mid) >= EDGE_SHARE if len(mid) else False
    for d in range(EDGE_SEARCH + 1):
        if line_ok(share[y1 + d, x1:x2 + 1]):
            y1 += d
            break
    for d in range(EDGE_SEARCH + 1):
        if line_ok(share[y2 - d, x1:x2 + 1]):
            y2 -= d
            break
    for d in range(EDGE_SEARCH + 1):
        if line_ok(share[y1:y2 + 1, x1 + d]):
            x1 += d
            break
    for d in range(EDGE_SEARCH + 1):
        if line_ok(share[y1:y2 + 1, x2 - d]):
            x2 -= d
            break
    return [x1, y1, x2, y2]


def snap_rows(tiles: list[list[int]], tol: int = 8) -> list[list[int]]:
    """Tiles in one row share their top and bottom.  A tile whose video is dark along an edge
    loses that edge to the background (measured: a dark shirt cut 163 px off a tile's bottom and
    its name label with it), and a speaking outline can push an edge out by a few px; so each
    top and bottom is set to the row's median."""
    out = [list(t) for t in tiles]
    for t in out:
        row = [u for u in tiles if abs(u[1] - t[1]) <= tol or abs(u[3] - t[3]) <= tol]
        if len(row) > 2:
            t[1] = int(np.median([u[1] for u in row]))
            t[3] = int(np.median([u[3] for u in row]))
        elif len(row) == 2:
            t[1] = min(u[1] for u in row) if abs(row[0][1] - row[1][1]) > tol else t[1]
            t[3] = max(u[3] for u in row) if abs(row[0][3] - row[1][3]) > tol else t[3]
    # tiles of one row have one width and one gap: a wider tile with a narrow gap on one side
    # took a speaking outline (or the gap) for its edge on that side
    rows: dict = defaultdict(list)
    for t in out:
        rows[(t[1], t[3])].append(t)
    for row in rows.values():
        if len(row) < 3:
            continue
        row.sort(key=lambda t: t[0])
        width = np.median([t[2] - t[0] for t in row])
        for k, t in enumerate(row):
            excess = int(t[2] - t[0] - width)
            if excess <= 4:
                continue
            left_gap = t[0] - row[k - 1][2] if k > 0 else None
            right_gap = row[k + 1][0] - t[2] if k + 1 < len(row) else None
            if right_gap is None or (left_gap is not None and left_gap < right_gap):
                t[0] += excess      # the narrower gap is on the left: that edge took the outline
            else:
                t[2] -= excess
    return out


def canonical_names(reads: Counter) -> dict[str, str]:
    """{name as read: the name to use}.  A name cut short with an ellipsis maps to the full name it
    begins; names that differ by about one character map to the one read most often."""

    strip = {n: re.sub(r"[.…]+$", "", n).strip() for n in reads}
    canon = {}
    for n in reads:
        if strip[n] != n and len(strip[n]) >= 4:
            longer = [m for m in reads if m != n and strip[m] == m and m.startswith(strip[n])]
            if longer:
                canon[n] = max(longer, key=lambda m: reads[m])
                continue
        canon[n] = n
    full = sorted({canon[n] for n in reads}, key=lambda m: -reads[m])
    for i, m in enumerate(full):
        for k in full[:i]:
            if canon.get(k, k) == k and difflib.SequenceMatcher(None, strip[m], strip[k]).ratio() >= 0.75 \
                    and abs(len(strip[m]) - len(strip[k])) <= 1:
                for n in reads:
                    if canon[n] == m:
                        canon[n] = k
                break
    return canon


def norm_name(s: str) -> str:
    return re.sub(r"\s+", " ", unicodedata.normalize("NFKC", s)).strip()


def frame_time(path: str, every: int) -> float | None:
    """extract_frames.py --every writes frame_0001.jpg at 0 s, frame_0002.jpg at `every` s, ..."""
    m = re.search(r"frame_(\d+)\.\w+$", path)
    return (int(m.group(1)) - 1) * every if m else None


def mark_white(read: dict, gray: np.ndarray) -> None:
    """Mark the text lines drawn in white (Meet's name labels) in place."""
    for t in read["texts"]:
        x1, y1, x2, y2 = (int(round(v)) for v in t["box"])
        crop = gray[max(y1, 0):max(y2, 0), max(x1, 0):max(x2, 0)]
        t["white"] = bool(crop.size) and float(np.percentile(crop, 98)) >= WHITE_TEXT


def corner_text(texts: list[dict], tile: list[int]) -> dict | None:
    """The short text whose box starts in the tile's bottom-left corner."""
    x1, y1, x2, y2 = tile
    w, h = x2 - x1, y2 - y1
    best = None
    for t in texts:
        bx1, by1, bx2, by2 = t["box"]
        s = norm_name(t["text"])
        if not s or len(s) > NAME_MAX:
            continue
        if x1 <= bx1 <= x1 + max(0.25 * w, 40) and y2 - max(0.25 * h, 40) <= by2 <= y2 + 4 and bx2 <= x2:
            if best is None or by2 > best["box"][3]:
                best = {"text": s, "box": t["box"], "white": t.get("white", True)}
    return best


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--app", required=True, choices=sorted(APPS))
    ap.add_argument("--frames", nargs="+", required=True, help="frames at native size, e.g. one per minute")
    ap.add_argument("--self", default=None, help="the user's display name (camera state is not needed for it)")
    ap.add_argument("--every", type=int, default=60,
                    help="seconds between the frames (extract_frames.py --every): frame_N is at (N-1)*every s")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()
    if sys.platform != "darwin":
        raise SystemExit("propose_tiles.py needs macOS (Vision); read a frame and measure the tiles instead "
                         "(references/visual-cues.md)")
    if args.app != "meet":
        # Measured 2026-11-24 Zoom web (1440x782): the strip's tiles touch each other, so they come
        # out as one region, and Vision read 2 of 8 strip labels.  A wrong proposal is worse than none.
        raise SystemExit(f"propose_tiles.py reads Google Meet only; for {args.app}, read a frame and measure "
                         f"the tiles (references/visual-cues.md)")
    app = APPS[args.app]
    _inset_left, _inset_bottom, _lw, label_h = app.label

    frames = []
    for path in sorted(args.frames):
        im = np.asarray(Image.open(path).convert("RGB"))
        bg = background(im)
        mask = not_background(im, bg)
        read = vision_read(path)
        mark_white(read, np.asarray(Image.open(path).convert("L")))
        frames.append({"path": path, "mask": mask, "texts": middle_texts(read), "read": read})
    print(f"read {len(frames)} frames", flush=True)

    # group frames by layout
    seen = Counter(k for f in frames for k in f["texts"])
    keep = {k for k, n in seen.items() if n >= max(2, RECUR_SHARE * len(frames))}
    groups: list[list[dict]] = []
    for f in frames:
        for g in groups:
            if sum(same_layout(f["texts"], o["texts"], keep) for o in g) * 2 > len(g):
                g.append(f)
                break
        else:
            groups.append([f])

    layouts, camera_votes, merged = [], defaultdict(lambda: [0, 0]), []
    print(f"layout groups (frames each): {[len(g) for g in groups]}", flush=True)
    for gi, g in enumerate(groups):
        if len(g) < MIN_GROUP:
            continue
        share = np.mean([f["mask"] for f in g], axis=0)
        h, w = share.shape
        lab, _n = ndimage.label(share >= TILE_SHARE)
        tiles = []
        for sl in ndimage.find_objects(lab):
            ys, xs = sl
            if ys.stop - ys.start < MIN_TILE_H * h or xs.stop - xs.start < MIN_TILE_W * w:
                continue
            tiles.append(refine(share, [xs.start, ys.start, xs.stop - 1, ys.stop - 1]))
        tiles = snap_rows(tiles)
        # a tile that contains another tile's centre is a merged region, not a tile
        tiles = [t for t in tiles if not any(u is not t and t[0] < (u[0] + u[2]) / 2 < t[2] and
                                             t[1] < (u[1] + u[3]) / 2 < t[3] for u in tiles)]
        named = []
        for tile in sorted(tiles, key=lambda b: (b[1] // 40, b[0])):
            reads = [corner_text(f["read"]["texts"], tile) for f in g]
            names = Counter(r["text"] for r in reads if r)
            if not names:
                continue
            name, n = None, 0
            for cand, _c in names.most_common():  # the most read text that was white at least once
                same = [(f, r) for f, r in zip(g, reads) if r and (r["text"] == cand or (
                    abs(len(r["text"]) - len(cand)) <= 1
                    and difflib.SequenceMatcher(None, r["text"], cand).ratio() >= 0.75))]
                if any(r["white"] for _f, r in same):  # never white: a button or a control
                    name, n = cand, len(same)
                    break
            if name is None or n < 2:
                continue
            boxes = [r["box"] for r in reads if r and r["text"] == name]
            cy = float(np.median([(b[1] + b[3]) / 2 for b in boxes]))
            inset = round(tile[3] - (cy + label_h / 2))
            if inset > INSET_MAX:
                merged.append((tile, name, [f["path"] for f in g]))
                continue
            named.append({"tile": tile, "name": name, "reads": n, "frames": len(g),
                          "label_inset": inset})
            for f in g:
                faces = sum(1 for fb in f["read"]["faces"]
                            if tile[0] <= (fb[0] + fb[2]) / 2 <= tile[2] and tile[1] <= (fb[1] + fb[3]) / 2 <= tile[3])
                camera_votes[name][0] += faces > 0
                camera_votes[name][1] += 1
        if named:
            layouts.append({"group": gi, "g": g, "tiles": named})

    # one person, one name: a small tile cuts a long name ("Takafusa Yamam..."), and Vision misreads
    # a character now and then (鈴木一郎 read as 鈴木一朗 and 鈴木一部)
    reads = Counter()
    for lo in layouts:
        for t in lo["tiles"]:
            reads[t["name"]] += t["reads"]
    canon = canonical_names(reads)
    for lo in layouts:
        for t in lo["tiles"]:
            t["read_as"], t["name"] = t["name"], canon[t["name"]]
    merged_votes = defaultdict(lambda: [0, 0])
    for n, (a, b) in camera_votes.items():
        merged_votes[canon.get(n, n)][0] += a
        merged_votes[canon.get(n, n)][1] += b
    camera_votes = merged_votes

    # a name stays only when it is read in two layouts or in a good share of all frames: a shared
    # screen's corner text ("Approach Routes", "MDKPI", ...) changes with its content
    in_groups = Counter(n for lo in layouts for n in {t["name"] for t in lo["tiles"]})
    in_frames = Counter()
    for lo in layouts:
        for t in lo["tiles"]:
            in_frames[t["name"]] += t["reads"]
    rejected = sorted(n for n in in_groups if in_groups[n] < 2 and in_frames[n] < NAME_SHARE * len(frames))
    # ... but a person who joined late or left early is also read in one layout and few frames.
    # Their tile has the size of the other people's tiles and their label sits where the others'
    # do; the shared screen and the chat panel are far bigger.  Measured 2026-11-26 on 12 Meet
    # recordings: the rule kept a participant seen until minute 27 of 60 (and the user's own tile
    # twice, once misread), and still dropped 8 shared-screen and chat texts (one of them on a
    # tile-sized region, with its text 10 px below the tile's bottom).
    def like_people(t, lo) -> bool:
        peers = [u for u in lo["tiles"] if u is not t and u["name"] not in rejected]
        if not peers:
            return False
        w, h = t["tile"][2] - t["tile"][0], t["tile"][3] - t["tile"][1]
        same_size = any(abs(w - (u["tile"][2] - u["tile"][0])) <= SAME_SIZE * w and
                        abs(h - (u["tile"][3] - u["tile"][1])) <= SAME_SIZE * h for u in peers)
        return same_size and abs(t["label_inset"] - np.median([u["label_inset"] for u in peers])) <= INSET_TOL
    brief = sorted({t["name"] for lo in layouts for t in lo["tiles"] if t["name"] in rejected and like_people(t, lo)})
    rejected = [n for n in rejected if n not in brief]
    for lo in layouts:
        lo["tiles"] = [t for t in lo["tiles"] if t["name"] not in rejected]
        g = lo.pop("g")
        named = lo["tiles"]
        if not named:
            continue
        inset = int(np.median([t["label_inset"] for t in named]))
        lo["spec"] = "tiles@" + ";".join(",".join(str(v) for v in t["tile"]) for t in named) + f"@{inset}"
        lo["mapping"] = ",".join(f"T{k + 1}={t['name']}" for k, t in enumerate(named))
        lo["frames"] = [f["path"] for f in g]
        lo["ref_frame"] = max(g, key=lambda f: sum(1 for t in named if corner_text(f["read"]["texts"], t["tile"])))["path"]
    layouts = [lo for lo in layouts if lo["tiles"]]
    for n in rejected:
        camera_votes.pop(n, None)
    # when each name was read as text: assign_speakers.py --seen ignores a name's template matches
    # well outside this span (a template can match another person's video where a layout no longer
    # fits; measured 2026-11-26: a participant who had left was "read" at 0.31-0.39 for minutes)
    # (anywhere in the frame: a tile the layout missed still shows its label)
    text_span: dict = {}
    kept = {t["name"] for lo in layouts for t in lo["tiles"]}
    forms = defaultdict(set)
    for read_as, name in canon.items():
        forms[name].add(read_as)
    for lo in layouts:
        for t in lo["tiles"]:
            forms[t["name"]].add(t["name"])
    for f in frames:
        at = frame_time(f["path"], args.every)
        if at is None:
            continue
        texts = {norm_name(x["text"]) for x in f["read"]["texts"]}
        for name, fs in forms.items():
            if name in kept and fs & texts:
                lo_s, hi_s = text_span.get(name, (at, at))
                text_span[name] = (min(lo_s, at), max(hi_s, at))

    camera = {}
    for name, (with_face, seen) in camera_votes.items():
        camera[name] = "on" if seen and with_face / seen >= CAMERA_ON_SHARE else "off"
    off_remote = [n for n, c in camera.items() if c == "off" and n != args.self]
    cue = "both" if off_remote else "indicator"
    out = {"app": args.app, "layouts": layouts, "camera": camera,
           "camera_faces": {n: v for n, v in camera_votes.items()}, "cue": cue, "rejected_names": rejected,
           "brief_names": brief, "merged_regions": [{"tile": t, "name": n, "frames": p} for t, n, p in merged],
           "every": args.every, "seen": {n: list(v) for n, v in text_span.items()}}
    with open(args.out, "w", encoding="utf-8") as fh:
        json.dump(out, fh, ensure_ascii=False, indent=1)

    for lo in sorted(layouts, key=lambda lo: -len(lo["frames"])):
        print(f"layout ({len(lo['frames'])} frames, refs from {lo['ref_frame']}):\n  --layout '{lo['spec']}'\n"
              f"  --mapping '{lo['mapping']}'")
    print("camera: " + ", ".join(f"{n} {c} ({camera_votes[n][0]}/{camera_votes[n][1]} frames with a face)"
                                 for n, c in camera.items()))
    print(f"suggested --cue {cue}" + (f" (camera off: {', '.join(off_remote)})" if off_remote else ""))
    print("names read as text (minutes): " + ", ".join(f"{n} {a / 60:.0f}-{b / 60:.0f}" for n, (a, b) in text_span.items()))
    for tile, name, paths in merged:
        print(f"not proposed: a region {tile} whose corner text ({name}) sits far above its bottom (tiles "
              f"merged, or a shared screen), in {len(paths)} frames ({paths[0].rsplit('/', 1)[-1]} .. {paths[-1].rsplit('/', 1)[-1]}); "
              f"measure that layout by hand")
    if brief:
        print(f"taken although seen in one layout and few frames (a tile like the others'; joined late or "
              f"left early?): {brief}")
    if rejected:
        print(f"not taken as names (one layout, few frames; shared-screen text?): {rejected}")
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
