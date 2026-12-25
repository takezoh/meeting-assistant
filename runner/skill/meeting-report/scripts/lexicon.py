#!/usr/bin/env python3
"""A name dictionary that labels names in the transcript for the minutes.  The transcript itself
is never changed: this only lists, for each place a known name seems to be heard, which name it
probably is.

Usage:
  lexicon.py add "<company>" --heard <a form heard for it> [--reading <katakana reading>] [--kind org]
  lexicon.py seed --names "<tile name>,<tile name>,..."             # tile names of this meeting
  lexicon.py suggest --segments <workspace>/speaker_tagged.json [--out <workspace>/names.json]
  lexicon.py list

The dictionary lives next to the skill's venv: <cache>/lexicon.json, where <cache> is
MEETING_REPORT_CACHE, else $XDG_CACHE_HOME/meeting-report, else the home cache directory's
meeting-report.  It holds names of real people and companies, so it stays on the machine and out of
the skill's repository.

How a name is matched
  - A form heard before (`--heard`, added when the minutes corrected it) matches exactly.
  - Otherwise candidate spans of the transcript (katakana runs, Latin words, kanji or kana
    before さん/君/くん/様/氏, kanji followed by Latin letters) are compared with every reading in
    romaji: Hepburn from pykakasi, lower case, long vowels and v/b, l/r merged.  A score of at
    least --min (0.8) is listed.
  - Readings come from `--reading`, from the romaji of each heard form, from the name itself when
    it is written in Latin letters (its words of four letters or more are matched alone, so a
    surname is found), and from pykakasi for a name in kanji (often wrong for names; add the
    reading).
Measured 2026-11-26 on 23 proper nouns from two meetings (18 known, 5 unknown), labelling at a
score of 0.8 or more:
  - with only the meeting's tile names: 1 labelled, right (a surname misheard by one sound);
  - after learning the other 22 names as heard forms: 10 labelled, all right;
  - with readings written for every name: 16 labelled, all right (optimistic: written after
    seeing the items).
On the 11-26 transcript, tile names plus the 11-24 corrections and two readings labelled 9
places, all right.  Specialised open-weight classifiers did much worse on these misheard names
(cross-encoders 3-7 of 23, NLI 2), since they compare meaning, not sound.
"""
import argparse
import datetime
import difflib
import json
import os
import re
import unicodedata
from collections import defaultdict
from pathlib import Path

HONORIFIC = r"(?:さん|君|くん|様|氏|ちゃん)"
SPANS = [re.compile(r"[ァ-ヴー]{3,}"),                                   # katakana run
         re.compile(r"[A-Za-z][A-Za-z0-9\-]{2,}(?: [A-Z][A-Za-z0-9\-]+)*"),  # Latin words
         re.compile(r"([一-龥々ぁ-んァ-ヴー]{1,6})" + HONORIFIC),            # name before an honorific
         re.compile(r"[一-龥々]{1,3}[A-Za-z]{2,}")]                          # kanji followed by Latin letters


def cache_dir() -> Path:
    if os.environ.get("MEETING_REPORT_CACHE"):
        return Path(os.environ["MEETING_REPORT_CACHE"])
    return Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "meeting-report"


def load(path: Path) -> dict:
    return json.loads(path.read_text(encoding="utf-8")) if path.exists() else {"entries": []}


def save(path: Path, lex: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    tmp.write_text(json.dumps(lex, ensure_ascii=False, indent=1), encoding="utf-8")
    tmp.replace(path)


_KKS = None


def romaji(text: str) -> str:
    """Comparable romaji: Hepburn for Japanese, letters only, long vowels and v/b, l/r merged."""
    global _KKS
    t = unicodedata.normalize("NFKC", text).lower()
    if re.search(r"[぀-ヿ一-龥々]", t):
        if _KKS is None:
            import pykakasi
            _KKS = pykakasi.kakasi()
        t = "".join(x["hepburn"] for x in _KKS.convert(t))
    t = re.sub(r"[^a-z]", "", t)
    t = t.replace("v", "b").replace("l", "r").replace("th", "s")
    t = re.sub(r"ou", "o", t)
    t = re.sub(r"oh(?=[^aeiou]|$)", "o", t)
    t = re.sub(r"([aeiou])\1+", r"\1", t)
    return t


def readings(entry: dict) -> set[str]:
    """Every romaji form a name may be heard as.  A reading in Latin letters (the name itself, a
    tile name such as "Taro Yamada") also gives its words of four letters or more, so a
    surname alone is found."""
    forms = [entry["name"], *entry.get("readings", []), *entry.get("heard", [])]
    out = {romaji(f) for f in forms}
    for f in forms:
        if re.fullmatch(r"[A-Za-z0-9 .\-'&()]+", f):
            out |= {romaji(w) for w in re.split(r"[ \-]", f) if len(w) >= 4}
    return {r for r in out if len(r) >= 3}


def score(span: str, entry: dict) -> float:
    s = romaji(span)
    if len(s) < 3:
        return 0.0
    return max((difflib.SequenceMatcher(None, s, r).ratio() for r in readings(entry)), default=0.0)


def match(span: str, lex: dict, minimum: float) -> tuple[str | None, float]:
    """The best entry for one heard span: an exact heard form, or the closest reading."""
    norm = unicodedata.normalize("NFKC", span)
    for e in lex["entries"]:
        if norm in (unicodedata.normalize("NFKC", h) for h in e.get("heard", [])) or norm == e["name"]:
            return e["name"], 1.0
    best = max(((score(span, e), e["name"]) for e in lex["entries"]), default=(0.0, None))
    return (best[1], best[0]) if best[0] >= minimum else (None, best[0])


def add(lex: dict, name: str, heard=(), reading=(), kind=None) -> dict:
    for e in lex["entries"]:
        if e["name"] == name:
            break
    else:
        e = {"name": name, "heard": [], "readings": [], "kind": kind or "", "added": str(datetime.date.today())}
        lex["entries"].append(e)
    e["heard"] = sorted(set(e["heard"]) | set(heard))
    e["readings"] = sorted(set(e["readings"]) | set(reading))
    if kind:
        e["kind"] = kind
    return e


def spans_of(text: str) -> list[str]:
    out = []
    for rx in SPANS:
        for m in rx.finditer(text):
            out.append(m.group(1) if m.groups() else m.group(0))
    return out


def mmss(sec: float) -> str:
    sec = int(sec)
    return f"{sec // 60:02d}:{sec % 60:02d}"


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--lexicon", default=None, help="dictionary file (default: <cache>/lexicon.json)")
    sub = ap.add_subparsers(dest="cmd", required=True)
    a = sub.add_parser("add", help="add a name, or forms heard for it")
    a.add_argument("name")
    a.add_argument("--heard", action="append", default=[])
    a.add_argument("--reading", action="append", default=[])
    a.add_argument("--kind", default=None, help="person / org / product ...")
    s = sub.add_parser("seed", help="add the tile names of this meeting as people")
    s.add_argument("--names", required=True, help="comma separated")
    g = sub.add_parser("suggest", help="list where known names seem to be heard")
    g.add_argument("--segments", required=True)
    g.add_argument("--min", type=float, default=0.8)
    g.add_argument("--out", default=None)
    sub.add_parser("list")
    args = ap.parse_args()
    path = Path(args.lexicon) if args.lexicon else cache_dir() / "lexicon.json"
    lex = load(path)

    if args.cmd == "add":
        e = add(lex, args.name, args.heard, args.reading, args.kind)
        save(path, lex)
        print(f"{path}: {e['name']} heard={e['heard']} readings={e['readings']}")
    elif args.cmd == "seed":
        for n in (x.strip() for x in args.names.split(",")):
            if n:
                add(lex, n, kind="person")
        save(path, lex)
        print(f"{path}: {len(lex['entries'])} names")
    elif args.cmd == "list":
        for e in sorted(lex["entries"], key=lambda e: e["name"]):
            print(f"{e['name']}\t{e.get('kind', '')}\theard: {', '.join(e['heard'])}\treadings: {', '.join(e['readings'])}")
    else:
        segs = json.load(open(args.segments, encoding="utf-8"))
        found: dict = defaultdict(lambda: {"count": 0, "times": [], "score": 0.0, "name": None})
        for sg in segs:
            for sp in spans_of(sg["text"]):
                name, sc = match(sp, lex, args.min)
                if not name or sp == name:
                    continue
                f = found[(sp, name)]
                f.update(name=name, score=max(f["score"], sc))
                f["count"] += 1
                if len(f["times"]) < 5:
                    f["times"].append(mmss(sg["start"]))
        rows = sorted(({"heard": k[0], **v} for k, v in found.items()), key=lambda r: (-r["score"], -r["count"]))
        for r in rows:
            r["score"] = round(r["score"], 2)
            print(f"{r['heard']}\t-> {r['name']}\t{r['score']:.2f}\t×{r['count']}\t{' '.join(r['times'])}")
        if args.out:
            with open(args.out, "w", encoding="utf-8") as fh:
                json.dump(rows, fh, ensure_ascii=False, indent=1)
        print(f"{len(rows)} names to check (the transcript is unchanged)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
