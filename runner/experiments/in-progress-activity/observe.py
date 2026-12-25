#!/usr/bin/env python3
"""Watch a recordings folder's in-progress folder and measure how often each file in it is written.

The runner is to treat a recording as running while a file in `in-progress/` was written recently. This measures
the longest gap between two writes of the same file, and how long a file stays unchanged before it leaves the folder,
so that the threshold can be chosen from data.

It samples every --interval seconds and exits once it has seen files appear in `in-progress/` and the folder has
then stayed empty (or absent) for --settle seconds, or after --timeout seconds.

Usage: observe.py <recordings-folder> <results-file> [--interval 0.5] [--settle 30] [--timeout 28800]
"""

from __future__ import annotations

import argparse
import os
import sys
import time
from dataclasses import dataclass, field


@dataclass
class FileTrack:
    first_seen: float
    last_mtime: float
    last_size: int
    writes: int = 0
    gaps: list[float] = field(default_factory=list)
    last_seen: float = 0.0


def snapshot(folder: str) -> dict[str, os.stat_result]:
    try:
        names = os.listdir(folder)
    except FileNotFoundError:
        return {}
    result = {}
    for name in names:
        try:
            result[name] = os.stat(os.path.join(folder, name))
        except FileNotFoundError:
            continue
    return result


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("recordings")
    parser.add_argument("results")
    parser.add_argument("--interval", type=float, default=0.5)
    parser.add_argument("--settle", type=float, default=30.0)
    parser.add_argument("--timeout", type=float, default=8 * 3600.0)
    args = parser.parse_args()

    folder = os.path.join(args.recordings, "in-progress")
    tracks: dict[str, FileTrack] = {}
    log: list[str] = []
    started = time.time()
    empty_since: float | None = None
    folder_present = os.path.isdir(folder)
    # No user name in the results.
    shown = folder.replace(os.path.expanduser("~"), "~", 1)
    log.append(f"{started:.3f} observe {shown} present={folder_present}")

    while True:
        now = time.time()
        present = os.path.isdir(folder)
        if present != folder_present:
            log.append(f"{now:.3f} folder {'created' if present else 'removed'}")
            folder_present = present
        files = snapshot(folder)
        for name, st in files.items():
            track = tracks.get(name)
            if track is None:
                tracks[name] = FileTrack(first_seen=now, last_mtime=st.st_mtime, last_size=st.st_size, last_seen=now)
                log.append(f"{now:.3f} appeared {name} size={st.st_size} mtime_age={now - st.st_mtime:.1f}s")
                continue
            track.last_seen = now
            if st.st_mtime != track.last_mtime:
                track.gaps.append(st.st_mtime - track.last_mtime)
                track.writes += 1
                track.last_mtime = st.st_mtime
                track.last_size = st.st_size
        for name, track in tracks.items():
            if name not in files and track.last_seen and track.last_seen < now and not getattr(track, "gone", False):
                track.gone = True  # type: ignore[attr-defined]
                log.append(
                    f"{now:.3f} left {name}: unchanged for {now - track.last_mtime:.1f}s before leaving, "
                    f"{track.writes} writes, longest gap {max(track.gaps, default=0):.2f}s"
                )
        if files:
            empty_since = None
        elif tracks:
            empty_since = empty_since or now
            if now - empty_since >= args.settle:
                break
        if now - started >= args.timeout:
            log.append(f"{now:.3f} timeout")
            break
        time.sleep(args.interval)

    lines = [f"# in-progress activity, sampled every {args.interval}s; columns: unix time, event"]
    lines += log
    lines.append("# per file: writes, longest gap between writes (s), gaps over 3 s, over 10 s")
    for name, track in tracks.items():
        over3 = sum(1 for g in track.gaps if g > 3)
        over10 = sum(1 for g in track.gaps if g > 10)
        lines.append(f"{name}\t{track.writes}\t{max(track.gaps, default=0):.2f}\t{over3}\t{over10}")
    os.makedirs(os.path.dirname(os.path.abspath(args.results)), exist_ok=True)
    with open(args.results, "w", encoding="utf-8") as out:
        out.write("\n".join(lines) + "\n")
    print(f"results: {args.results}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
