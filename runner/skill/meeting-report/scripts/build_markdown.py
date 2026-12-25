#!/usr/bin/env python3
"""Assemble the final single-file Markdown report.

Takes the same meeting inputs as build_html.py (without an HTML template):
  --title           meeting title
  --subtitle        meta line shown under the title (date, duration, platform…)
  --segments        speaker_tagged.json
  --minutes         path to a file whose contents are the Step 7 Markdown narrative
                    (you author this)
  --shared          accepted for parity with build_html.py; shared screens are described
                    in the narrative as text, not attached
  --speakers        accepted for parity with build_html.py; Markdown does not colour turns
  --self            the user's display name, accepted for parity with build_html.py
  --out             output Markdown file path

Produces one UTF-8 LF file with:
  - exactly one H1 title
  - the metadata line
  - the minutes narrative
  - a `## Transcript` section with every tagged turn in order, timestamp, speaker
    (a neutral label when unknown) and escaped literal text
"""
import argparse
import json
import re
import sys
from html import escape
from pathlib import Path


UNKNOWN_SPEAKER = "参加者 (不明)"


def mmss(sec: float) -> str:
    s = int(sec)
    return f"{s // 60:02d}:{s % 60:02d}"


def collapse_lines(text: str) -> str:
    """Keep one line of literal text, collapsing embedded line breaks and surrounding spaces."""
    return re.sub(r"[ \t]*(?:\r\n|\r|\n)+[ \t]*", " ", str(text)).strip()


def escape_inline(text: str) -> str:
    """Escape literal Markdown and HTML so user or meeting text stays text."""
    text = escape(collapse_lines(text), quote=False)
    return re.sub(r"([\\`*_\[\]~])", r"\\\1", text)


def escape_metadata(text: str) -> str:
    """Keep the metadata line literal, including Markdown block starts."""
    text = escape_inline(text)
    text = re.sub(r"^(#{1,6}|[-+]) ", lambda match: "\\" + match.group(1) + " ", text)
    return re.sub(r"^(\d+)([.)]) ", r"\1\\\2 ", text)


def render(title: str, subtitle: str, minutes: str, segments: list[dict]) -> str:
    """Return the Markdown report: one H1 title, metadata, narrative and every turn."""
    lines = [f"# {escape_inline(title)}", ""]
    metadata = escape_metadata(subtitle)
    if metadata:
        lines.extend([metadata, ""])
    narrative = minutes.replace("\r\n", "\n").replace("\r", "\n").strip()
    if narrative:
        lines.extend([narrative, ""])
    lines.extend(["## Transcript", ""])
    for segment in segments:
        speaker = segment.get("speaker") or UNKNOWN_SPEAKER
        start = float(segment.get("start", 0))
        text = escape_inline(segment.get("text", ""))
        lines.append(f"- {mmss(start)} **{escape_inline(speaker)}**: {text}")
    return "\n".join(lines) + "\n"


def main() -> int:
    sys.stdout.reconfigure(encoding="utf-8")
    ap = argparse.ArgumentParser()
    ap.add_argument("--title", required=True)
    ap.add_argument("--subtitle", default="")
    ap.add_argument("--segments", required=True)
    ap.add_argument("--minutes", required=True)
    ap.add_argument("--shared", nargs="*", default=[])
    ap.add_argument("--speakers", default="")
    ap.add_argument("--self", default="")
    ap.add_argument("--template", default=None,
                    help="not supported for Markdown; use build_html.py for HTML templates")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()
    if args.template is not None:
        ap.error("--template is only supported with build_html.py")

    segments = json.loads(Path(args.segments).read_text(encoding="utf-8"))
    minutes = Path(args.minutes).read_text(encoding="utf-8")
    output = render(args.title, args.subtitle, minutes, segments)
    Path(args.out).write_text(output, encoding="utf-8", newline="\n")
    print(args.out)
    return 0


if __name__ == "__main__":
    sys.exit(main())
