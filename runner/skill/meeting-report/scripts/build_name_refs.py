#!/usr/bin/env python3
"""Build per-name template references from one frame where every participant's tile
is visible.

Usage:
  build_name_refs.py --app meet --frame frame.jpg \
                     --mapping 'TL=山田太郎,TR=佐藤花子,BL=鈴木一郎,BR=高橋健' \
                     [--layout SPEC] --out name_refs.npz

--app (meet / zoom) sets where the name label sits in a tile (screen_apps.py).  Without
--layout the app's default layout is used (Meet: the full-window 2x2 gallery; Zoom has
none and needs a measured layout).  The label strip has the same size in every layout of
an app, so references built in one layout match labels in another.

For 2x2 grids the keys are TL/TR/BL/BR, for other grids R1C1 / R1C2 ..., and for the
tile-by-tile form T1, T2, ...

The saved .npz contains one key per name, each a small 2D float32 feature map.  Running
it again with --append adds names from another frame (a late joiner, or the user's tile in
a layout where it is outside the grid).  A key `name|variant` adds another look of the
same person's label, e.g. `T2=山田太郎|muted` for Zoom's label with the muted-mic icon;
matching treats all of a person's keys as that person.
"""
import argparse
import re
import sys
from pathlib import Path

import numpy as np
from PIL import Image

from _speaker_core import label_box, load_refs, name_label_hash
from screen_apps import APPS


POSITION = re.compile(r"^\s*([A-Za-z]+\d*)\s*=(.*)$")


def parse_mapping(spec: str) -> dict[str, str]:
    """`POS=name,POS=name,...`.  A name may contain commas (a company account "Example, Inc."):
    a part that does not start with a position key continues the previous name."""
    m: dict[str, str] = {}
    pos = None
    for part in spec.split(","):
        hit = POSITION.match(part)
        if hit:
            pos = hit.group(1)
            m[pos] = hit.group(2)
        elif pos is not None:
            m[pos] += "," + part
        elif part.strip():
            raise SystemExit(f"--mapping: {part!r} has no position (e.g. T1=Name)")
    return {k: v.strip() for k, v in m.items()}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--app", required=True, choices=sorted(APPS), help="meeting app shown in the frame")
    ap.add_argument("--frame", required=True)
    ap.add_argument("--mapping", required=True, help="e.g. TL=A,TR=B,BL=C,BR=D or T1=A,T2=B; a name may contain commas")
    ap.add_argument("--layout", default=None,
                    help="ROWSxCOLS@x1,y1,x2,y2[@LABEL] or tiles@...[@LABEL] (native pixels)")
    ap.add_argument("--scale", type=float, default=1.0,
                    help="frame width / native width, if the frame was downscaled")
    ap.add_argument("--append", action="store_true", help="keep the names already in --out")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    app = APPS[args.app]
    layout = app.layouts([args.layout] if args.layout else None)[0]
    boxes = layout.boxes
    mapping = parse_mapping(args.mapping)
    unknown_positions = set(mapping) - set(boxes)
    if unknown_positions:
        print(f"error: unknown positions {unknown_positions}; "
              f"valid for {layout.spec} are {sorted(boxes)}", file=sys.stderr)
        return 2

    im = np.asarray(Image.open(args.frame).convert("RGB"))

    refs: dict[str, np.ndarray] = load_refs(args.out) if args.append and Path(args.out).exists() else {}
    for pos, name in mapping.items():
        lx1, ly1, lx2, ly2 = label_box(boxes[pos], args.scale, layout.label)
        region = im[ly1:ly2, lx1:lx2]
        if region.size == 0:
            print(f"error: label region for {pos} is empty — is --scale right?",
                  file=sys.stderr)
            return 2
        refs[name] = name_label_hash(region)
        print(f"  {pos} -> {name}  (ref shape {refs[name].shape})")

    np.savez(args.out, **refs)
    print(f"wrote {args.out} with {len(refs)} name templates")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
