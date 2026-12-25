#!/usr/bin/env python3
"""Extract the two audio tracks from a meeting-assistant recording as 16 kHz mono WAV."""
import argparse
import subprocess
import sys
from pathlib import Path


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("mp4")
    p.add_argument("--workspace", required=True, help="output directory")
    p.add_argument("--participants-index", type=int, default=0,
                   help="ffmpeg -map 0:a:N for the participants track (default 0)")
    p.add_argument("--me-index", type=int, default=1,
                   help="ffmpeg -map 0:a:N for the user mic track (default 1)")
    args = p.parse_args()

    ws = Path(args.workspace)
    ws.mkdir(parents=True, exist_ok=True)

    cmd = [
        "ffmpeg", "-y", "-i", args.mp4,
        "-map", f"0:a:{args.participants_index}", "-ac", "1", "-ar", "16000",
        "-c:a", "pcm_s16le", str(ws / "participants.wav"),
        "-map", f"0:a:{args.me_index}", "-ac", "1", "-ar", "16000",
        "-c:a", "pcm_s16le", str(ws / "me.wav"),
    ]
    subprocess.run(cmd, check=True)
    print(f"participants={ws / 'participants.wav'}")
    print(f"me={ws / 'me.wav'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
