#!/usr/bin/env python3
"""Assemble the final single-file HTML report.

Takes:
  --title           meeting title
  --subtitle        meta line shown under the title (date, duration, platform…)
  --segments        speaker_tagged.json
  --minutes         path to a file whose contents are a chunk of trusted HTML for the
                    minutes tab body (you author this).
  --shared          one or more shared-screen JPEGs that are already referenced by the
                    minutes body as <!--SHARED:0-->, <!--SHARED:1-->, etc.  The marker
                    is replaced with an <img src="data:…"> tag.
  --speakers        comma-separated name=color pairs, e.g. 'Alice=#c05a00,Bob=#1a7a3a'; a name
                    may contain commas ('Example, Inc.=#7c3aed')
                    Colors are used both for the key and as per-turn backgrounds.
  --self            the user's display name, so the transcript can tag their turns
                    with the same color as everyone else without excluding them
  --template        path to the HTML template (defaults to assets/report_template.html
                    relative to the skill root)
  --out             output HTML file path

Produces a self-contained HTML with:
  - inline CSS, no JS
  - CSS-only tabs (radio-input :checked pattern)
  - base64-embedded shared images
  - per-turn speaker coloring driven by a generated CSS block
"""
import argparse
import base64
import json
import re
import sys
from html import escape
from pathlib import Path


# Tooltip for the ⬇︎ mark: how the speaker of a turn was decided when the video did not
# confirm it directly (assign_speakers.py speaker_basis; older carry values kept).
INFERRED_LABEL = {
    "voice": "声の特徴から判定 (この発言では映像で確認できず)",
    "video_override": "声の判定を映像で補正",
    "video_in_mixed_label": "映像で判定 (声の特徴では複数人を区別できず)",
    "video": "映像のみで判定",
    "neighbour": "前後の発言から推定",
    "intro_fallback": "冒頭の指定による",
    "sandwiched": "前後の発言から推定",
    "carry_forward": "前の発言から推定",
    "carry_back": "後の発言から推定",
    "diarization_label": "声の特徴から判定",
    "content": "発言内容から判定 (声と映像の自動判定を修正)",
}


def b64_image(path: str, mime: str = "image/jpeg") -> str:
    data = Path(path).read_bytes()
    return f"data:{mime};base64,{base64.b64encode(data).decode('ascii')}"


def mmss(sec: float) -> str:
    s = int(sec)
    return f"{s // 60:02d}:{s % 60:02d}"


def parse_speakers(spec: str) -> list[tuple[str, str]]:
    """`name=color,name=color,...`.  A name may contain commas (a company account "Example, Inc."):
    parts without `=` are the start of the next pair's name."""
    out, pending = [], []
    for part in spec.split(","):
        if "=" not in part:
            pending.append(part)
            continue
        name, _, color = part.partition("=")
        out.append((",".join(pending + [name]).strip(), color.strip() or "#6b7280"))
        pending = []
    if ",".join(pending).strip():
        out.append((",".join(pending).strip(), "#6b7280"))
    return out


def build_turn_html(segments, speaker_colors: dict[str, str]) -> str:  # noqa: ARG001
    # speaker_colors is unused here; the CSS mapping is produced by build_speaker_css
    # from the same dict, so the per-turn markup only needs the deterministic class.
    # Group adjacent segments with the same speaker (gap < 3 s, no hallucination run).
    groups = []
    cur = None
    for s in segments:
        is_hall = bool(s.get("hallucination_run"))
        if (
            cur
            and cur["speaker"] == s["speaker"]
            and cur["track"] == s["track"]
            and not is_hall
            and not cur.get("hallucination_run")
            and s["start"] - cur["end"] < 3.0
        ):
            cur["end"] = s["end"]
            cur["parts"].append(s["text"])
        else:
            if cur:
                groups.append(cur)
            cur = {
                "track": s["track"],
                "speaker": s["speaker"],
                "start": s["start"],
                "end": s["end"],
                "parts": [s["text"]],
                "inferred": s.get("speaker_inferred"),
            }
            if is_hall:
                cur["hallucination_run"] = s["hallucination_run"]
                cur["end_raw"] = s.get("end_raw", s["end"])
    if cur:
        groups.append(cur)

    def css_class(name):
        if name is None:
            return "sp-unknown"
        # Make a stable CSS-safe class based on position in the color list.
        return f"sp-{abs(hash(name)) % (1 << 32):x}"

    out = []
    for g in groups:
        name = g["speaker"]
        label = name if name else "参加者 (不明)"
        cls = css_class(name)
        tt = mmss(g["start"])
        # Parts are VAD segments, so each boundary is a real pause in speech.
        text = "　".join(g["parts"])
        inferred = g.get("inferred")
        inf_badge = (
            f'<span class="inferred" title="{escape(INFERRED_LABEL.get(inferred, str(inferred)))}">⬇︎</span>'
            if inferred else ""
        )
        out.append(
            f'<article class="turn {cls}">'
            f'<header><time>{tt}</time>'
            f'<span class="role">{escape(label)}</span>{inf_badge}</header>'
            f'<p>{escape(text)}</p>'
        )
        if g.get("hallucination_run"):
            n = g["hallucination_run"]
            dur = (g.get("end_raw", g["end"]) - g["start"])
            out.append(
                f'<p class="note">Whisper がこの行を {n} 回連続で出力 (約 {dur:.0f} 秒)。'
                f'無音区間での幻聴として圧縮。</p>'
            )
        out.append("</article>")
    return "".join(out)


def build_speaker_css(speaker_colors: dict[str, str]) -> tuple[str, str]:
    """Generate per-speaker CSS rules and a key markup block."""

    def _cls(name):
        return f"sp-{abs(hash(name)) % (1 << 32):x}"

    rules = []
    key_items = []
    for name, color in speaker_colors.items():
        c = _cls(name)
        rules.append(
            f".{c} {{ background: color-mix(in srgb, {color} 16%, var(--bg)); }}\n"
            f".{c} .role {{ color: {color}; }}\n"
            f".key-{c} {{ background: color-mix(in srgb, {color} 18%, transparent); color: {color}; }}\n"
        )
        key_items.append(f'<span class="key-{c}">{escape(name)}</span>')
    # Fallback for unknown
    rules.append(
        ".sp-unknown { background: var(--card); }\n"
        ".sp-unknown .role { color: var(--muted); }\n"
        ".key-unknown { background: var(--card); color: var(--muted); }\n"
    )
    key_items.append('<span class="key-unknown">参加者 (不明)</span>')
    return "".join(rules), '<div class="speaker-key">' + "".join(key_items) + "</div>"


def inject_shared_images(minutes_html: str, shared_paths: list[str]) -> str:
    def repl(m):
        idx = int(m.group(1))
        if idx >= len(shared_paths):
            return m.group(0)
        src = b64_image(shared_paths[idx])
        return f'<img src="{src}" alt="shared screen">'

    return re.sub(r"<!--\s*SHARED:(\d+)\s*-->", repl, minutes_html)


def main() -> int:
    sys.stdout.reconfigure(encoding="utf-8")
    ap = argparse.ArgumentParser()
    ap.add_argument("--title", required=True)
    ap.add_argument("--subtitle", default="")
    ap.add_argument("--segments", required=True)
    ap.add_argument("--minutes", required=True)
    ap.add_argument("--shared", nargs="*", default=[])
    ap.add_argument("--speakers", required=True)
    ap.add_argument("--self", required=True)
    ap.add_argument("--template", default=None,
                    help="HTML template path; defaults to <skill_root>/assets/report_template.html")
    ap.add_argument("--out", required=True)
    args = ap.parse_args()

    speaker_pairs = parse_speakers(args.speakers)
    if args.self and args.self not in dict(speaker_pairs):
        speaker_pairs.append((args.self, "#2563eb"))
    speaker_colors = dict(speaker_pairs)

    segments = json.loads(Path(args.segments).read_text(encoding="utf-8"))
    minutes_body = Path(args.minutes).read_text(encoding="utf-8")
    minutes_body = inject_shared_images(minutes_body, args.shared)

    template_path = Path(args.template) if args.template else (
        Path(__file__).resolve().parent.parent / "assets" / "report_template.html"
    )
    tpl = template_path.read_text(encoding="utf-8")

    css_rules, key_block = build_speaker_css(speaker_colors)
    turns = build_turn_html(segments, speaker_colors)

    # Substitute template tokens in one pass, so a token inside the minutes or transcript
    # stays literal instead of being replaced as part of another substitution.
    tokens = {
        "TITLE": escape(args.title),
        "SUBTITLE": escape(args.subtitle),
        "SPEAKER_CSS": css_rules,
        "SPEAKER_KEY": key_block,
        "MINUTES_BODY": minutes_body,
        "TRANSCRIPT_BODY": turns,
    }
    html = re.sub(
        r"\{\{([A-Z][A-Z0-9_]*)\}\}",
        lambda match: tokens.get(match.group(1), match.group(0)),
        tpl,
    )

    Path(args.out).write_text(html, encoding="utf-8")
    print(args.out)
    return 0


if __name__ == "__main__":
    sys.exit(main())
