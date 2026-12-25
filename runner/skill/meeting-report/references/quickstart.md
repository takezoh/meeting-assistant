# Quickstart: end-to-end run on a meeting-assistant recording

A concrete worked example for one 32-minute Google Meet recording with 4 participants.
Adapt paths and names to the recording at hand. Every command runs in the user's shell;
no interactive prompts are involved (except `--mapping`, which you fill in after
looking at a frame).

## Inputs assumed

- Source mp4 `2026-01-15_10-00-00_GoogleMeet.mp4`, the path the user handed over
  (589 MB, two audio tracks, 2880×1566 video).
- Participants (identified by reading a gallery-view frame):
  - TL 山田太郎 / TR 佐藤花子 / BL 鈴木一郎 / BR 高橋健 (= the user, me track).
- Expected output: `2026-01-15_10-00-00_GoogleMeet.html` in the same folder as the mp4.

## Shell

```bash
SRC="<the recording the user gave>.mp4"
BASE=$(basename "$SRC" .mp4)
OUT_DIR=$(dirname "$SRC")
WS=$(mktemp -d)   # under $TMPDIR; delete it in step 9
SKILL="<the skill's base directory>"   # shown when the skill loads, e.g. <plugin>/skills/meeting-report

# 0. one-time env + model (idempotent)
VENV_PY=$(bash "$SKILL/scripts/setup.sh" | tail -1)
# On Windows, from the checkout: python skill\meeting-report\scripts\setup.py
# Its last stdout line is the venv's python (venv\Scripts\python.exe on Windows).

# 1. probe (persists metadata for later use in the subtitle)
"$SKILL/scripts/probe.py" "$SRC" > "$WS/metadata.json"
cat "$WS/metadata.json" | python3 -c "import sys, json; m=json.load(sys.stdin); \
  print(m['meeting_assistant'])"

# 2. audio
"$SKILL/scripts/extract_audio.py" "$SRC" --workspace "$WS"

# 3. frames first (seeking, seconds), then the tiles: how many remote accounts there are
"$SKILL/scripts/extract_frames.py" "$SRC" --workspace "$WS" --every 60 --subdir mins
"$VENV_PY" "$SKILL/scripts/propose_tiles.py" --app meet --frames "$WS"/mins/*.jpg \
  --self 高橋健 --out "$WS/tiles.json"     # macOS, Meet only: layouts, mapping, camera, --cue
# ... YOU read one frame per proposed layout and correct the mapping (a misread character,
#     a cut name) and its "not taken as names" list (someone seen briefly whose tile did not
#     look like the others' lands there).  For this recording: TL=山田太郎,TR=佐藤花子,BL=鈴木一郎,BR=高橋健

#    Transcribe, one track after the other (each loads a 2B model on the GPU).
#    Participants: VAD + speaker-change split (Nemotron; pyannote above 8 speakers) + per-piece
#    language ID + Cohere + guards; 3 remote accounts, a minimum (an account can carry several
#    people; with Nemotron the count only decides whether pyannote must take over).
#    Mic: VAD + gate against remote bleed (only while the remote side speaks) + speaker split of
#    the kept segments + language ID + Cohere + guards.
#    No language is passed: ja/en/zh are detected per piece (--language xx forces one).
"$VENV_PY" "$SKILL/scripts/transcribe.py" "$WS/participants.wav" --diarize --min-speakers 3 \
  --out "$WS/asr_participants.json" > "$WS/asr_participants.log" 2>&1
"$VENV_PY" "$SKILL/scripts/transcribe.py" "$WS/me.wav" --diarize --gate-dbfs -58 \
  --remote "$WS/asr_participants.json" --out "$WS/asr_me.json" > "$WS/asr_me.log" 2>&1

# 4. name references from the proposed (or hand-measured) layout

#    --app is probe.py's app (GoogleMeet -> meet, ZoomWeb -> zoom); the default layout is
#    Meet's 2x2 gallery.  Other layouts: --layout SPEC (references/visual-cues.md).
"$VENV_PY" "$SKILL/scripts/build_name_refs.py" --app meet \
  --frame "$WS/mins/frame_0016.jpg" \
  --mapping 'TL=山田太郎,TR=佐藤花子,BL=鈴木一郎,BR=高橋健' \
  --out "$WS/name_refs.npz"
"$VENV_PY" "$SKILL/scripts/check_frame.py" --app meet \
  --frame "$WS/mins/frame_0026.jpg" --refs "$WS/name_refs.npz" --self 高橋健

# 5. per-chunk speakers: voice labels from step 3, named and corrected by the video
#    (the app and video size come from the recording; pass the same --layout / --cue as above;
#     the spotlight intro is covered by the voice labels; intro-fallback is a last resort)
"$VENV_PY" "$SKILL/scripts/assign_speakers.py" \
  --video "$SRC" \
  --participants "$WS/asr_participants.json" \
  --me "$WS/asr_me.json" \
  --refs "$WS/name_refs.npz" \
  --self 高橋健 \
  --seen "$WS/tiles.json" \
  --workspace "$WS" \
  --out "$WS/speaker_tagged.json"
# Read the printed "voice label N -> name (purity)" lines; a MIXED label needs a content check.
# An "account ...: name・話者1; name・話者2" line means several people on one account:
# name them by content (accounts.json), or ask the user.

# 6. find shared-screen frames among the per-minute frames of step 3 (pick large ones)
# ... YOU look at the outliers by size (ls -lS) and pick the real shares.
# Then crop the shared region:
"$SKILL/scripts/crop_shared.py" "$WS/mins/frame_0006.jpg" --out "$WS/share0.jpg"

# 7. YOU author minutes_body.html by reading speaker_tagged.json.  Start each
#    section with <section>…</section>; refer to shared images as <!-- SHARED:0 -->.
"$VENV_PY" "$SKILL/scripts/lexicon.py" seed --names "山田太郎,佐藤花子,鈴木一郎,高橋健"
"$VENV_PY" "$SKILL/scripts/lexicon.py" suggest --segments "$WS/speaker_tagged.json"
# ... after writing, record each name you corrected: lexicon.py add NAME --heard FORM [--reading KANA]

# 8. final HTML
"$VENV_PY" "$SKILL/scripts/build_html.py" \
  --title "ExampleCo_定例会" \
  --subtitle "2026-01-15 (木) 10:00:00 〜 10:32:28 JST ・ 32分28秒 ・ Google Meet" \
  --segments "$WS/speaker_tagged.json" \
  --minutes "$WS/minutes_body.html" \
  --shared "$WS/share0.jpg" \
  --speakers '山田太郎=#c05a00,佐藤花子=#1a7a3a,鈴木一郎=#7c3aed,高橋健=#2563eb' \
  --self 高橋健 \
  --out "$OUT_DIR/$BASE.html"

# 9. cleanup
rm -rf "$WS"
```

## Typical timings on an M-series Mac

| Step | Time |
| --- | --- |
| setup (first run, incl. torch and model downloads) | 5–10 min |
| setup (warm) | 1–2 s |
| extract_audio (32 min recording) | 2 s |
| transcribe.py, participants track, 32 / 38 / 48 min, 16 GB M1 (Nemotron 45-64 s + recognition 3.3-5.4 min + language ID and loading 2-3 min) | 6.2 / 6.2 / 9.6 min |
| the same with `--diarizer pyannote` (diarization 5.5-7.2 min) | 10.2 / 10.6 / 13.3 min |
| transcribe.py, mic track | < 1 min |
| extract_frames (`--times`, or `--every 60` seeking: 38 frames of 37 min) | ~10 s |
| propose_tiles (38 frames, macOS Vision) | ~15 s |
| assign_speakers (one 4 fps pass over the video) | 1.5-2 min for 32-38 min, 2.5-4.5 min for 48 min |
| build_html | <1 s |

## Known pitfalls

- **Wrong tile mapping**: if `build_name_refs.py` is handed a frame where the active
  tile is widened (Meet does this), the label box will miss and the reference will be
  garbage. Pick a frame where the layout is clean 2×2 (e.g. 15:00).
- **Participants reordered mid-meeting**: the detector re-matches labels per frame, so
  mid-meeting reorderings are fine. It is the *set* of people that needs to stay the
  same; a late joiner isn't handled by the current references.
- **Shared screen cropping**: the default `crop=1200:1300:50:140` fits Meet's
  "left-dominant" share. If the user resized the window or Meet switched to a
  different share layout, override `--crop W:H:X:Y` on `crop_shared.py`.
- **Mic-track bleed**: the user's mic carries the remote audio ~50 dB down. Any decoder
  fed whole windows of that track will "hear" other people and attribute their words to
  the user. Keep VAD segmentation and `--gate-dbfs -58` on that track.
- **Spotlight intro / screen share**: the 2×2 detector reads no names in these layouts, so
  the video gives no evidence there and the voice labels carry the names (measured: the
  intro and a 2-minute share were named correctly). `--intro-fallback NAME --intro-sec N`
  is a last resort for chunks that have neither a voice label nor video.
