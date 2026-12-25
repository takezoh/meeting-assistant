#!/usr/bin/env python3
"""Crop the shared-screen region out of a Google-Meet-with-share frame.

Default crop is tuned for Meet's "left-dominant" layout (shared browser on the left,
participant column on the right).  Override with --crop W:H:X:Y (ffmpeg crop syntax)
when the layout differs.
"""
import argparse
import subprocess
import sys


DEFAULT_CROP = "1200:1300:50:140"  # for 2880x1566 native frame


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("frame")
    ap.add_argument("--out", required=True)
    ap.add_argument("--crop", default=DEFAULT_CROP,
                    help="ffmpeg crop=W:H:X:Y, default tuned for Meet left-share layout")
    args = ap.parse_args()

    subprocess.run(
        ["ffmpeg", "-y", "-i", args.frame, "-vf", f"crop={args.crop}",
         "-q:v", "2", args.out],
        check=True,
    )
    print(args.out)
    return 0


if __name__ == "__main__":
    sys.exit(main())
