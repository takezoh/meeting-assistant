#!/usr/bin/env python3
"""Show what the speaker detector sees in one frame: which name it matches in each tile,
every speaking measure of the app per tile, and the speaker that assign_speakers.py would
count for this frame.

Run this on two or three frames where you can see who is talking before trusting
assign_speakers.py.  If the tile names or the speaker are wrong, the layout does not
match this recording.

  check_frame.py --app meet|zoom --frame frame.jpg --refs name_refs.npz \
                 [--layout SPEC ...] [--cue CUE] [--self NAME]

Pass the same --layout and --cue values as assign_speakers.py.  With several layouts the
one that names the most tiles is used, as in assign_speakers.py.
"""
import argparse

import numpy as np
from PIL import Image

from _speaker_core import load_refs, named_count, read_tiles
from screen_apps import APPS, detect_speaker


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--app", required=True, choices=sorted(APPS), help="meeting app shown in the frame")
    ap.add_argument("--frame", required=True)
    ap.add_argument("--refs", required=True)
    ap.add_argument("--layout", action="append", default=None,
                    help="ROWSxCOLS@x1,y1,x2,y2[@LABEL] or tiles@...[@LABEL], repeatable; "
                         "default: the app's default layouts")
    ap.add_argument("--cue", default=None, help="the app's speaking cue (default: the app's default)")
    ap.add_argument("--self", default=None)
    ap.add_argument("--native-w", type=int, default=None,
                    help="native video width, if the frame was downscaled (default: the frame's width)")
    args = ap.parse_args()

    app = APPS[args.app]
    layouts = app.layouts(args.layout)
    cue = app.check_cue(args.cue)
    refs = load_refs(args.refs)
    im = np.asarray(Image.open(args.frame).convert("RGB"))
    scale = im.shape[1] / args.native_w if args.native_w else 1.0
    layout = max(layouts, key=lambda lo: named_count(read_tiles(im, lo.boxes, refs, scale, label=lo.label)))
    speaker, meta = detect_speaker(im, layout, refs, app, cue, args.self, scale)
    print(f"app {app.key}, cue {cue}, layout {layout.spec}")
    for pos in layout.boxes:
        name = meta["tile_name"][pos] or "-"
        ms = " ".join(f"{m}={v:.2f}" for m, v in meta["measures"][pos].items())
        print(f"  {pos}: {name:18s} {ms}{'  LIT' if pos in meta['lit'] else ''}")
    print(f"speaker = {speaker}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
