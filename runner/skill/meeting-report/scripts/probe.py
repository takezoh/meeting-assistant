#!/usr/bin/env python3
"""Probe a meeting recording: streams, duration, meta tags, expected track roles.

Writes JSON to stdout.
"""
import argparse
import json
import subprocess
import sys


def ffprobe(mp4: str) -> dict:
    out = subprocess.check_output(
        [
            "ffprobe", "-v", "error",
            "-print_format", "json",
            "-show_streams",
            "-show_format",
            mp4,
        ]
    )
    return json.loads(out)


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("mp4")
    args = p.parse_args()

    data = ffprobe(args.mp4)
    audios = [s for s in data["streams"] if s["codec_type"] == "audio"]
    video = next((s for s in data["streams"] if s["codec_type"] == "video"), None)
    fmt = data.get("format", {})
    tags = fmt.get("tags", {})

    # meeting-assistant convention: track 0 = participants, track 1 = me.
    # Validate by count — we need both to be present for this skill to apply.
    audio_tracks = []
    for i, s in enumerate(audios):
        role = "participants" if i == 0 else ("me" if i == 1 else f"extra_{i}")
        audio_tracks.append({
            "ffmpeg_index": f"0:a:{i}",
            "stream_index": s["index"],
            "codec": s.get("codec_name"),
            "channels": s.get("channels"),
            "sample_rate": s.get("sample_rate"),
            "role": role,
        })

    summary = {
        "file": args.mp4,
        "duration_sec": float(fmt.get("duration", 0)),
        "size_bytes": int(fmt.get("size", 0)),
        "video": None if not video else {
            "codec": video.get("codec_name"),
            "width": video.get("width"),
            "height": video.get("height"),
        },
        "audio_tracks": audio_tracks,
        "tags": {k: v for k, v in tags.items() if k.startswith("com.meeting-assistant.") or k in ("creation_time",)},
        "meeting_assistant": {
            "app": tags.get("com.meeting-assistant.app"),
            "started_at": tags.get("com.meeting-assistant.started_at"),
            "meeting_code": tags.get("com.meeting-assistant.meeting.meeting_code"),
            "page_title": tags.get("com.meeting-assistant.meeting.page_title"),
        },
        "is_meeting_assistant_recording": len(audio_tracks) >= 2 and any(
            k.startswith("com.meeting-assistant.") for k in tags
        ),
    }
    json.dump(summary, sys.stdout, ensure_ascii=False, indent=2)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
