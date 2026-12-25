#!/usr/bin/env python3
"""Name the speaker of every participant chunk: the voice decides *who is the same person*,
the video decides *what that person is called* and corrects the voice where it clearly errs.

1. Voice.  transcribe.py --diarize gives each chunk an anonymous `speaker_label`.
   Chunks are already cut at speaker changes, so a label is the best per-chunk identity:
   it holds through screen shares and spotlight views, and does not lag like Meet's
   indicator.  Measured: each label matched one person's video indicator 93-95 % of the time.
2. Video timeline.  The whole video is read once at 4 fps (at most 1920 px wide).  What the
   app draws is read by screen_apps.py; the app comes from the recording's
   com.meeting-assistant.app tag (--app overrides).  Each frame's tiles are named by
   template-matching the name labels, accepted only on a clear match (see
   _speaker_core.read_tiles), so frames whose layout matches none of the --layout values
   give no evidence instead of wrong evidence.  With several layouts (the gallery, the
   screen-share strip, ...) each re-read uses the one that names the most tiles.  A sample
   votes when exactly one named tile is lit by the app's cue (--cue: Meet's blue indicator
   by default, or its outline, the only cue a camera-off Meet tile shows; Zoom's green
   outline).
3. Name each label by the duration-weighted video votes of all its chunks.  A label whose
   runner-up name holds >= 25 % of its votes is "mixed" (diarization merged two people);
   inside it each chunk follows its own video evidence.
4. Per-chunk correction: a chunk whose own video evidence is strong (>= 3 clear samples
   covering >= half the chunk, >= 80 % for one name) and names someone else is overridden by
   the video.  Measured: where the two disagreed this way, the content sided with the video
   in every case that could be judged; the voice label errs mostly on short chunks
   (「鈴木さん、すみません」 labelled as 鈴木 himself).  The voice decides where the video
   is absent or unclear: screen share, spotlight, overlaps, fast exchanges.
5. Chunks without a label or a named label fall back to their own video votes, then to
   neighbours within --inherit-sec, then to --intro-fallback.
6. --seen (propose_tiles.py's tiles.json) ignores a name's template matches outside the minutes
   in which that name was read as text.  A template can match another person's video where no
   layout fits: on 2026-11-24 a participant who had left was matched at 0.31-0.39 for six
   minutes, while their real matches scored 0.30-0.93, so no threshold separates them.

Accounts and people.  A tile name (or the user's mic) is an *account*, and one account can
carry several people: a meeting room on one PC, colleagues around the user's laptop.  The
video only tells which account speaks; how many people an account has comes from the voice,
never from the picture (the camera may be off, people may sit outside it).  So:
  - Steps 3-4 decide the account of each voice label; a video override changes only the
    account, and the person stays the voice's when the account has several.
  - Several labels on one account are compared by their voice embeddings (transcribe.py).
    Labels at cosine >= SAME_PERSON are one person.  Below that the voice cannot tell one person
    whose sound changed from two people, so every such account is reported for a content check.
    Measured 2026-11-26 on six Meet recordings, where the diarizer gave one account two labels:
    one person whose voice changed for ten minutes scored 0.50-0.54, while two different people
    scored 0.20-0.54 (six pairs).  Halves of one label's turns scored 0.85-0.99.
  - People of a multi-person account are named `<account>・話者N` (by speaking time) until
    the content decides: one person (the account name) or several (their names).  On the user's
    mic the loudest voice is the user (closest to the mic; synthetic test: user -35, other voice
    -55 dBFS); the others are `<user>・話者N`.
  - <workspace>/accounts.json lists every account's people, labels, seconds and pair
    decisions, for the content check.

Outputs a JSON list of segments:
  {track, start, end, mid, text, speaker, account, speaker_label?, speaker_basis,
   speaker_inferred?, hallucination_run?}
speaker is the person's display name, account the tile (or the user's mic).
speaker_basis: voice+video (label name, confirmed by the chunk's own video), voice (label
name, no own video evidence), video_override, video_in_mixed_label, video (no label),
neighbour, intro_fallback, track (the user's mic, one voice), none.  speaker_inferred is set for
every basis except voice+video and track, so the report marks those turns.
"""
import argparse
import json
import subprocess
from collections import Counter, defaultdict

import numpy as np

from _speaker_core import load_refs, named_count, read_tiles, shift_box
from screen_apps import APPS, app_named, probe_video

HALLU_ME = {"ご視聴ありがとうございました", "ご清聴ありがとうございました"}
FPS = 4
MAX_SCALE_W = 1920          # read frames at most this wide (speed)
RENAME_EVERY = 4            # re-read tile names every N samples (1 s)
LABEL_MIN_VOTES = 8         # samples (2 s of evidence) before a label gets a name
MIXED_SHARE = 0.25          # runner-up share that marks a label as two people
OVERRIDE_MIN_VOTES = 3      # clear video samples (0.75 s) needed to correct the voice label
OVERRIDE_SHARE = 0.8
OVERRIDE_MIN_COVER = 0.5    # share of the chunk's samples that must carry a vote
SAME_PERSON = 0.85          # voice-embedding cosine at or above which two labels are one person;
                            # below it the voice cannot tell (see the docstring), so the content decides


def cosine(a, b) -> float | None:
    if a is None or b is None:
        return None
    a, b = np.asarray(a, np.float32), np.asarray(b, np.float32)
    return float(a @ b / max(float(np.linalg.norm(a) * np.linalg.norm(b)), 1e-9))


def group_people(labels: list, emb: dict, seconds: dict) -> tuple[list[list], list[dict]]:
    """Group one account's voice labels into people: labels at or above SAME_PERSON are one
    person.  Returns (people as label lists, longest speaker first; pair decisions)."""
    parent = {lab: lab for lab in labels}

    def root(x):
        while parent[x] != x:
            x = parent[x]
        return x
    pairs = []
    for i, a in enumerate(labels):
        for b in labels[i + 1:]:
            c = cosine(emb.get(a), emb.get(b))
            if c is not None and c >= SAME_PERSON:
                decision = "same"
                parent[root(a)] = root(b)
            else:
                decision = "check"
            pairs.append({"labels": [a, b], "cosine": None if c is None else round(c, 3), "decision": decision})
    groups: dict = defaultdict(list)
    for lab in labels:
        groups[root(lab)].append(lab)
    people = sorted(groups.values(), key=lambda g: -sum(seconds.get(x, 0.0) for x in g))
    return people, pairs


def video_timeline(video, app, layouts, refs, self_name, scale_w, native_w, native_h, cue,
                   seen=None, margin=60.0):
    """[(t, voter_name or None)] at FPS; None when no clear single named speaker.
    With several layouts, each re-read uses the one whose labels name the most tiles.
    `seen` {name: (first, last) s} drops a name's matches outside [first - margin, last + margin]:
    the span in which propose_tiles.py read that name as text."""
    h = round(native_h * scale_w / native_w / 2) * 2
    scale = scale_w / native_w
    p = subprocess.Popen(["ffmpeg", "-v", "error", "-i", video, "-map", "0:v:0", "-vf",
                          f"fps={FPS},scale={scale_w}:{h}", "-f", "rawvideo", "-pix_fmt", "rgb24", "-"],
                         stdout=subprocess.PIPE)
    size = scale_w * h * 3
    out, names, i = [], {}, 0
    boxes = dict(layouts[0].boxes)
    used, absent = Counter(), Counter()

    def present(name, t):
        span = (seen or {}).get(name)
        return span is None or span[0] - margin <= t <= span[1] + margin
    while True:
        buf = p.stdout.read(size)
        if len(buf) < size:
            break
        im = np.frombuffer(buf, np.uint8).reshape(h, scale_w, 3)
        if i % RENAME_EVERY == 0:
            reads = []
            for lo in layouts:
                read = {}
                for pos, (n, off) in read_tiles(im, lo.boxes, refs, scale, label=lo.label).items():
                    if n and not present(n, i / FPS):
                        absent[n] += 1
                        n = None
                    read[pos] = (n, off)
                reads.append((lo, read))
            layout, read = max(reads, key=lambda lr: named_count(lr[1]))
            names = {pos: n for pos, (n, _o) in read.items()}
            boxes = {pos: shift_box(layout.boxes[pos], off) for pos, (_n, off) in read.items()}
            if any(names.values()):
                used[layout.spec] += 1
        lit = []
        for pos, box in boxes.items():
            if app.lit(im, box, scale, cue):
                lit.append(names.get(pos))
        lit_people = [n for n in lit if n and n != self_name]
        # one named non-self tile lit, and no unnamed tile lit that could be the real speaker
        vote = lit_people[0] if len(lit_people) == 1 and all(n for n in lit) else None
        out.append((i / FPS, vote))
        i += 1
        if i % (FPS * 300) == 0:
            print(f"  video {i / FPS / 60:.0f} min", flush=True)
    p.wait()
    if len(layouts) > 1:
        print(f"  layouts used (seconds with a named tile): {dict(used)}", flush=True)
    if absent:
        print(f"  matches ignored outside the minutes a name was read as text (--seen): {dict(absent)}", flush=True)
    return out


def chunk_votes(timeline, a, b):
    samples = timeline[int(a * FPS): int(b * FPS) + 1]
    return Counter(v for _, v in samples if v), max(len(samples), 1)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--video", required=True)
    ap.add_argument("--participants", required=True, help="transcribe.py JSON for the participants track")
    ap.add_argument("--me", required=True, help="transcribe.py JSON for the user's mic track")
    ap.add_argument("--refs", required=True, help="name_refs.npz from build_name_refs")
    ap.add_argument("--self", required=True, help="the user's own display name")
    ap.add_argument("--app", choices=sorted(APPS), default=None,
                    help="meeting app in the video (default: the recording's com.meeting-assistant.app tag)")
    ap.add_argument("--layout", action="append", default=None,
                    help="ROWSxCOLS@x1,y1,x2,y2[@LABEL] or tiles@...[@LABEL] in native pixels, "
                         "repeatable; default: the app's default layouts (Meet's full-window 2x2 gallery)")
    ap.add_argument("--cue", default=None,
                    help="the app's speaking cue. Meet: indicator (blue dots, default), border "
                         "(outline outside the tile; also finds camera-off tiles, needs edges "
                         "accurate to a few px), both. Zoom: outline (green, inside the tile)")
    ap.add_argument("--seen", default=None,
                    help="propose_tiles.py's tiles.json: ignore a name's matches outside the minutes it was "
                         "read as text, give or take one frame interval (a person who had left was matched "
                         "on another person's video)")
    ap.add_argument("--workspace", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--inherit-sec", type=float, default=20.0)
    ap.add_argument("--intro-fallback", default="", help="name for still-unnamed chunks before --intro-sec")
    ap.add_argument("--intro-sec", type=float, default=0.0)
    args = ap.parse_args()

    tag, native_w, native_h = probe_video(args.video)
    app = app_named(args.app, tag)
    layouts = app.layouts(args.layout)
    cue = app.check_cue(args.cue)
    scale_w = min(MAX_SCALE_W, native_w)
    print(f"app {app.key} (tag {tag}), video {native_w}x{native_h} read at {scale_w} px, cue {cue}", flush=True)
    refs = load_refs(args.refs)
    pd = json.load(open(args.participants))
    md = json.load(open(args.me))

    seen, margin = None, 60.0
    if args.seen:
        tiles = json.load(open(args.seen, encoding="utf-8"))
        seen = {n: tuple(v) for n, v in (tiles.get("seen") or {}).items()}
        margin = float(tiles.get("every", 60))
    timeline = video_timeline(args.video, app, layouts, refs, args.self, scale_w, native_w, native_h, cue,
                              seen, margin)
    print(f"video timeline: {len(timeline)} samples, {sum(1 for _, v in timeline if v)} with a clear speaker", flush=True)
    with open(f"{args.workspace}/video_timeline.json", "w", encoding="utf-8") as f:
        json.dump({"fps": FPS, "app": app.key, "cue": cue, "votes": [v for _, v in timeline]}, f,
                  ensure_ascii=False)

    chunks = [c for c in pd["chunks"] if c["text"].strip()]
    ev = [chunk_votes(timeline, c["timestamp"][0], c["timestamp"][1]) for c in chunks]

    # the account of every voice label: the video votes of all its chunks
    label_votes: dict = defaultdict(Counter)
    for c, (v, _) in zip(chunks, ev):
        if c.get("speaker_label") is not None:
            label_votes[c["speaker_label"]].update(v)
    label_account, mixed = {}, set()
    for lab, v in label_votes.items():
        tot = sum(v.values())
        if tot < LABEL_MIN_VOTES:
            continue
        (top, n1), *rest = v.most_common()
        label_account[lab] = top
        if rest and rest[0][1] / tot >= MIXED_SHARE and rest[0][1] >= LABEL_MIN_VOTES:
            mixed.add(lab)
        print(f"  voice label {lab} -> {top} ({n1 / tot:.0%} of {tot} video samples)"
              f"{'  MIXED: ' + str(rest[:2]) if lab in mixed else ''}", flush=True)

    # the people of every account: its labels grouped by voice (never by the picture)
    p_spk = {int(k): s for k, s in (pd.get("speakers") or {}).items()}
    p_emb = {k: s.get("embedding") for k, s in p_spk.items()}
    p_sec = {k: float(s.get("seconds") or 0.0) for k, s in p_spk.items()}
    by_account: dict = defaultdict(list)
    for lab, acc in label_account.items():
        by_account[acc].append(lab)
    label_person: dict = {}
    account_people: dict[str, list[str]] = {}
    report: dict = {}
    for acc, labs in sorted(by_account.items()):
        people, pairs = group_people(sorted(labs), p_emb, p_sec)
        names = [acc] if len(people) == 1 else [f"{acc}・話者{n + 1}" for n in range(len(people))]
        account_people[acc] = names
        report[acc] = {"track": "participants", "people": [], "pairs": pairs}
        for name, g in zip(names, people):
            for lab in g:
                label_person[lab] = name
            sec = round(sum(p_sec.get(x, 0.0) for x in g), 1)
            report[acc]["people"].append({"name": name, "labels": g, "seconds": sec, "check": len(people) > 1})

    def person_of_account(acc):
        """A video vote names an account; it names a person only when the account has one."""
        names = account_people.get(acc)
        return names[0] if names and len(names) == 1 else acc
    if not app.chunk_video:
        # the app's cue cannot judge one chunk (screen_apps.App.chunk_video): the voice decides
        # every labelled chunk; a mixed-looking label is reported for a content check only
        if mixed:
            print(f"  {app.key}: per-chunk video corrections off; labels {sorted(mixed)} need a content check",
                  flush=True)
        mixed = set()

    segments = []
    for c, (v, n_samples) in zip(chunks, ev):
        a, b = c["timestamp"]
        lab = c.get("speaker_label")
        vtot = sum(v.values())
        vtop, vtop_n = v.most_common(1)[0] if v else (None, 0)
        strong = (app.chunk_video and vtot >= max(OVERRIDE_MIN_VOTES, OVERRIDE_MIN_COVER * n_samples)
                  and vtop_n / max(vtot, 1) >= OVERRIDE_SHARE)
        acc = label_account.get(lab)
        name = label_person.get(lab)
        if acc and lab in mixed:
            if vtot >= 2 and vtop_n / vtot >= 0.6:
                account, basis = vtop, "video_in_mixed_label"
                speaker = name if vtop == acc else person_of_account(vtop)
            else:
                speaker, account, basis = name, acc, "voice"
        elif acc:
            if strong and vtop != acc:  # the video corrects the account; a person only if it has one
                speaker, account, basis = person_of_account(vtop), vtop, "video_override"
            else:
                speaker, account, basis = name, acc, ("voice+video" if vtop == acc else "voice")
        elif vtop:
            speaker, account, basis = person_of_account(vtop), vtop, "video"
        else:
            speaker, account, basis = None, None, "none"
        seg = {"track": "participants", "start": a, "end": b, "mid": (a + b) / 2, "text": c["text"].strip(),
               "speaker": speaker, "account": account, "speaker_label": lab, "speaker_basis": basis,
               "video_votes": dict(v), "video_samples": n_samples}
        if c.get("language"):
            seg["language"] = c["language"]
        segments.append(seg)

    # the user's mic is the user's account; several voices on it are the user (the loudest,
    # closest to the mic) and people in the same room
    me_chunks = [ch for ch in md["chunks"] if ch["text"].strip() and ch["text"].strip() not in HALLU_ME]
    m_spk = {int(k): s for k, s in (md.get("speakers") or {}).items()}
    me_labels = sorted({ch["speaker_label"] for ch in me_chunks if ch.get("speaker_label") is not None})
    me_person: dict = {}
    if len(me_labels) > 1:
        m_sec = {k: float(s.get("seconds") or 0.0) for k, s in m_spk.items()}
        people, pairs = group_people(me_labels, {k: s.get("embedding") for k, s in m_spk.items()}, m_sec)
        level = {lab: float(np.median([ch["level"] for ch in me_chunks
                                       if ch.get("speaker_label") == lab and ch.get("level") is not None] or [-120.0]))
                 for lab in me_labels}
        people.sort(key=lambda g: max(level[x] for x in g), reverse=True)
        names = [args.self] + [f"{args.self}・話者{n + 2}" for n in range(len(people) - 1)]
        report[args.self] = {"track": "me", "people": [], "pairs": pairs}
        for name, g in zip(names, people):
            for lab in g:
                me_person[lab] = name
            sec = round(sum(m_sec.get(x, 0.0) for x in g), 1)
            report[args.self]["people"].append({"name": name, "labels": g, "seconds": sec,
                                                "level_dbfs": round(max(level[x] for x in g), 1),
                                                "check": len(people) > 1})
    else:
        report[args.self] = {"track": "me", "people": [{"name": args.self, "labels": me_labels, "check": False}],
                             "pairs": []}
    several_on_mic = len(set(me_person.values())) > 1
    for ch in me_chunks:
        a, b = ch["timestamp"]
        lab = ch.get("speaker_label")
        seg = {"track": "me", "start": a, "end": b, "mid": (a + b) / 2, "text": ch["text"].strip(),
               "speaker": me_person.get(lab, args.self), "account": args.self, "speaker_label": lab,
               "speaker_basis": "voice" if several_on_mic and lab in me_person else "track"}
        if ch.get("language"):
            seg["language"] = ch["language"]
        segments.append(seg)

    with open(f"{args.workspace}/accounts.json", "w", encoding="utf-8") as f:
        json.dump(report, f, ensure_ascii=False, indent=1)
    for acc, r in report.items():
        if len(r["people"]) > 1 or r["pairs"]:
            print(f"  account {acc} ({r['track']}): " + "; ".join(
                f"{p['name']} {p.get('seconds', '?')}s{' CHECK' if p['check'] else ''}" for p in r["people"])
                  + f"  pairs {[(p['labels'], p['cosine'], p['decision']) for p in r['pairs']]}", flush=True)
    segments.sort(key=lambda s: (s["start"], 0 if s["track"] == "participants" else 1))

    # still unnamed: neighbours, then the intro fallback
    for i, s in enumerate(segments):
        if s["track"] != "participants" or s["speaker"] is not None:
            continue
        prev = nxt = None
        for j in range(i - 1, -1, -1):
            q = segments[j]
            if q["track"] == "participants" and q["speaker"] is not None:
                prev = q if s["start"] - q["end"] < args.inherit_sec else None
                break
        for j in range(i + 1, len(segments)):
            q = segments[j]
            if q["track"] == "participants" and q["speaker"] is not None:
                nxt = q if q["start"] - s["end"] < args.inherit_sec else None
                break
        if prev or nxt:
            src = prev or nxt
            s["speaker"], s["account"], s["speaker_basis"] = src["speaker"], src["account"], "neighbour"
        elif args.intro_fallback and s["start"] < args.intro_sec:
            s["speaker"], s["account"], s["speaker_basis"] = args.intro_fallback, args.intro_fallback, "intro_fallback"
    for s in segments:
        if s["speaker_basis"] not in ("voice+video", "track"):
            s["speaker_inferred"] = s["speaker_basis"]

    # collapse runs of identical texts (a recogniser's silence loop)
    merged, i = [], 0
    while i < len(segments):
        s = segments[i]
        j = i
        while (s["track"] == "participants" and j + 1 < len(segments)
               and segments[j + 1]["track"] == "participants" and segments[j + 1]["text"] == s["text"]):
            j += 1
        if j - i >= 2:
            first = dict(s)
            first["hallucination_run"] = j - i + 1
            first["end_raw"] = segments[j]["end"]
            merged.append(first)
        else:
            merged.extend(segments[i: j + 1])
        i = j + 1

    with open(args.out, "w", encoding="utf-8") as f:
        json.dump(merged, f, ensure_ascii=False, indent=2)
    print(f"wrote {args.out}: {len(merged)} segments")
    part = [s for s in merged if s["track"] == "participants"]
    print("participants speaker counts:", dict(Counter(s["speaker"] for s in part)))
    print("speaker basis:", dict(Counter(s["speaker_basis"] for s in part)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
