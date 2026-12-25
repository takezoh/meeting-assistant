#!/usr/bin/env python3
"""Extract video frames at specified times or at a regular interval.

Two modes:
  --times "00:01:30,00:15:00"   # extract specific timestamps (ffmpeg -ss syntax)
  --every 60                    # extract one frame every N seconds across the video
"""
import argparse
import subprocess
import sys
from pathlib import Path


def extract_at(mp4: str, t: str, out_path: Path, scale_w: int | None = None, q: int = 3) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    cmd = ["ffmpeg", "-y", "-ss", t, "-i", mp4, "-frames:v", "1", "-q:v", str(q)]
    if scale_w:
        cmd += ["-vf", f"scale={scale_w}:-1"]
    cmd.append(str(out_path))
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def extract_every(mp4: str, every_sec: int, out_dir: Path, scale_w: int | None = None) -> None:
    """frame_0001.jpg at 0 s, frame_0002.jpg at every_sec, ...  Each frame is taken by seeking to
    its time instead of decoding the whole video.  Measured 2026-11-26 on a 37-minute 2880x1566
    recording: decoding everything took 65 s alone (358 s of CPU, about 5.5 cores) and more than
    600 s next to a running transcription."""
    out_dir.mkdir(parents=True, exist_ok=True)
    dur = float(subprocess.run(["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", mp4],
                               capture_output=True, text=True, check=True).stdout.strip())
    n = 0
    while n * every_sec < dur:
        extract_at(mp4, str(n * every_sec), out_dir / f"frame_{n + 1:04d}.jpg", scale_w)
        n += 1


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("mp4")
    p.add_argument("--workspace", required=True)
    p.add_argument("--times", help="comma-separated ffmpeg -ss timestamps")
    p.add_argument("--every", type=int, help="one frame every N seconds")
    p.add_argument("--subdir", default="frames")
    p.add_argument("--scale", type=int, default=None, help="downscale width in pixels")
    args = p.parse_args()

    out_dir = Path(args.workspace) / args.subdir

    if args.times:
        for t in [x.strip() for x in args.times.split(",") if x.strip()]:
            out_path = out_dir / f"frame_{t.replace(':', '')}.jpg"
            extract_at(args.mp4, t, out_path, args.scale)
            print(f"{t}\t{out_path}")
    elif args.every:
        extract_every(args.mp4, args.every, out_dir, args.scale)
        for p in sorted(out_dir.glob("frame_*.jpg")):
            print(p)
    else:
        print("specify --times or --every", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    sys.exit(main())
