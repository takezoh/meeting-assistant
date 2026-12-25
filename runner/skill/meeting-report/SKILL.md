---
name: meeting-report
description: Produce a self-contained single-file HTML report (議事録 + 文字起こし, タブ切替) from a meeting-assistant mp4 recording. Transcribes both audio tracks locally for accuracy in whatever language is spoken — Japanese, English and Chinese may be mixed (silero-VAD, speaker-change splitting with Nemotron diarization, per-piece language ID, Cohere Transcribe with re-split / repetition / noise guards), names speakers from the meeting app's active-speaker cue in the video (Google Meet and the Zoom web client), embeds shared-screen captures. Use whenever the user asks to transcribe, minute, 議事録化, or make a report from a meeting recording — even if they only hand over a path to an mp4, especially one named like `2026-01-15_10-00-00_GoogleMeet.mp4` (meeting-assistant's `<date>_<time>_<app>.mp4`), or mention "朝会録画", "会議録", "文字起こしして", "議事録作って".
---

# meeting-report

Produce a single-file HTML (議事録 + 文字起こし, tabbed) from a meeting recording made
by the `meeting-assistant` CLI. The work splits in two:

- **Transcription (steps 2–3) aims only at an accurate transcript.** Errors that later
  steps cannot repair come first: omitted speech, invented text, and two people's words
  in one chunk. Notation, punctuation, dialect, proper-noun spelling and speaker names are
  deliberately left to later steps. Audio diarisation is used here only to cut chunks
  where the speaker changes, which also makes the recogniser more complete.
- **Post-processing (steps 4–7) names speakers and writes the minutes.**
  - The voice decides which chunks belong to the same person.
  - The video decides which *account* speaks: the meeting app shows each account's name on
    its tile and marks the active speaker (Google Meet: blue dots and an outline; Zoom: a
    green outline). How each app is read lives in `scripts/screen_apps.py`; the voting and
    naming are the same for every app.
  - An account is not a person. A meeting room on one PC, or colleagues around the user's
    laptop, put several people on one tile or on the user's mic. How many people an account
    has comes from the voice, never from the picture: the camera may be off, and people may
    sit outside it. People within one account are named by content.
  - The video also corrects the voice where it clearly errs, and content is the last check.
  - Spellings are fixed in the minutes; the transcript tab stays as recognised. A name
    dictionary (`scripts/lexicon.py`) only labels where known names seem to be heard.

The skill does the deterministic work; the orchestrator (you) decides who's who and
writes the minutes narrative.

## Input assumptions

A meeting-assistant recording. Verify with `ffprobe` before trusting these:

- Container: mp4
- Streams: **two audio tracks** (track 0 = all remote participants mixed, track 2 = the
  user's mic) + one video track. Confirm track order with `ffprobe` — do not assume.
- Video: the meeting window, with a name label on each tile and the app's active-speaker
  cue. Screen readers exist for Google Meet (`app` tag `GoogleMeet`) and the Zoom web
  client (`ZoomWeb`); `assign_speakers.py` picks one from the tag.
- Format tags under `com.meeting-assistant.*` carry the meeting metadata
  (`app`, `started_at`, `meeting.meeting_code`, `meeting.page_title`).

If the file lacks two audio tracks, stop and tell the user. If the app has no screen
reader (a Slack huddle, a manual recording), the transcript and the voice labels still
work; name the labels by content and by looking at a few frames yourself, and say so in
the minutes.

## Output

A single HTML file next to the source mp4, named `<basename>.html`. It contains:

- **Tab 1 — 議事録**: meeting metadata table, participants, 要約, section-by-section
  discussion (with embedded shared-screen captures where applicable), 決定事項, アクションアイテム, オープンな問い.
- **Tab 2 — 文字起こし**: per-utterance turns, colour-coded by speaker, with a small
  carry-forward indicator (⬇︎) on segments whose speaker was inherited from neighbours.

The user should get only one file in the end. Any intermediates belong in a scratch
workspace directory under the source folder or `$TMPDIR`.

## Pipeline

Follow these steps in order. Each step references a bundled script; run the script
rather than reinventing the logic.

### 0. One-time setup (first run only)

Check for prerequisites and install what's missing. These are user-approved operations:

- `ffmpeg` / `ffprobe` — `brew install ffmpeg` if absent on macOS. On Windows,
  install them (for example with `winget install Gyan.FFmpeg`) and open a new
  terminal afterwards.
- Python 3.12+ — on macOS and Linux `setup.sh` takes mise's python if mise is
  installed, else the first suitable one on PATH. On Windows, run `setup.py` with
  Python 3.12 or later.
- A Python venv with `torch`, `silero-vad`, `transformers` (with Cohere ASR support),
  `pyannote.audio` ≥ 4, `sherpa-onnx`, `pykakasi`, `pypinyin`, `accelerate`, `librosa`,
  `soundfile`, `numpy`, `pillow`, kept in the user's cache directory (`meeting-report/venv`
  under `XDG_CACHE_HOME`, or the home cache when that is unset; `MEETING_REPORT_CACHE`
  moves it), never in the source project.
- Model weights are pulled from Hugging Face on first use into its own cache:
  - Cohere Transcribe 03-2026, the recogniser (14 languages, no automatic language ID)
  - SenseVoice Small (sherpa-onnx), for language ID per piece and the Chinese/Korean
    cross-check
  - Nemotron 3 Diarization (NVIDIA, OpenMDW licence, not gated), for speaker-change splitting
  - pyannote speaker-diarization-community-1, for voice embeddings, and for diarization above
    8 speakers
  - Granite Speech 5.0 TurboCTC, for the cross-check in en/fr/de/es/pt/it/ja
  - ReazonSpeech k2 v2, only for `--engine reazon`
- On macOS, `pyobjc-framework-Vision` lets `propose_tiles.py` use the system's text
  recognition and face detection, on the machine.
- **Two of them are gated.** The user must accept the terms on
  https://huggingface.co/CohereLabs/cohere-transcribe-03-2026 and
  https://huggingface.co/pyannote/speaker-diarization-community-1 with their own account,
  then run the venv's `hf auth login` once with `!` (a Read token is enough). For a repo not
  yet accepted, `setup.py` reports `NO ACCESS` together with the exact `hf auth login`
  command. Ask the user; never use an unofficial mirror.
- `pyannote.audio` 4 sends usage telemetry (file duration, speaker count) by default.
  `setup.py` switches it off for the venv, and `transcribe.py` also sets
  `PYANNOTE_METRICS_ENABLED=0`. All audio processing stays on the machine.

On macOS and Linux, run `scripts/setup.sh` — it finds Python 3.12+ and runs
`scripts/setup.py`, which idempotently sets up all of the above and prints the venv's
`python` path as its last stdout line. Capture it:

```bash
VENV_PY=$(bash scripts/setup.sh | tail -1)   # the venv's python
```

On Windows, run `setup.py` directly from the checkout with Python 3.12 or later; its
last stdout line is the venv's python (`venv\Scripts\python.exe`):

```
python skill\meeting-report\scripts\setup.py
```

All Python scripts that need `torch` / `transformers` / `numpy` / `PIL` (`transcribe.py`,
`propose_tiles.py`, `build_name_refs.py`, `assign_speakers.py`, `lexicon.py`,
`build_html.py`, `build_markdown.py`) must be invoked through `$VENV_PY`, not plain `python3`. `probe.py` / `extract_audio.py` / `extract_frames.py` /
`crop_shared.py` only need the standard library + ffmpeg and can use plain `python3`.

Running setup from a fresh machine takes 5–10 minutes (download-heavy); subsequent
runs are seconds.

### 1. Probe the recording

```
scripts/probe.py <mp4>
```

Prints a JSON with the stream layout, duration, metadata tags, and the expected
per-track roles (`participants`, `me`). Use its `audio_tracks` field to pick the right
`-map 0:a:N` flags in step 2 — they are _not always_ `0` and `1`; some recordings
have only one audio track and this skill doesn't apply to those.

### 2. Extract audio tracks

```
scripts/extract_audio.py <mp4> --workspace <dir>
```

Writes `participants.wav` and `me.wav` as 16 kHz mono PCM. These feed the recogniser.

### 3. Transcribe both tracks

```
$VENV_PY scripts/transcribe.py <workspace>/participants.wav --diarize --min-speakers <N> \
  --out <workspace>/asr_participants.json
$VENV_PY scripts/transcribe.py <workspace>/me.wav --diarize --gate-dbfs -58 \
  --remote <workspace>/asr_participants.json --out <workspace>/asr_me.json
```

Run them **one after the other** in the background: each loads a 2B model onto the GPU, and
the mic run reads the participants transcript. Do not run the per-minute frame extraction
next to them on a 16 GB Mac (step 6 now seeks and takes seconds; the old full decode slowed
both by several times). Do not pass a language: each piece's language is detected (see below).

`<N>` is the number of remote *accounts* seen in the video (step 4's tile names minus the
user), and it is only a minimum: one account can carry several people. The default diarizer,
Nemotron, takes no count; `<N>` only decides that pyannote takes over when it is above 8.
- With pyannote, measured 2026-11-26: on three whole recordings (Meet 37.5 and 47.7 min, Zoom
  47 min) the fixed count and the minimum gave the same labels on every frame. On 10 minutes
  where three people spoke, fixing the count at 2 put two of them into one label for good; the
  minimum 2 found all three. Omit it when unsure; pyannote then estimates the count.
- `--num-speakers` fixes pyannote's count; use it only when it is certain.

The mic track is diarized too, because people next to the user speak into the same mic:
- `--gate-dbfs -58` drops quiet remote sound that leaks into the mic; with `--remote` a quiet
  segment is dropped only while the remote side speaks (or when it is 12 dB below the gate),
  so a person farther from the mic than the user is kept. On 2026-11-26 all 7 gated mic
  segments (-67..-63 dBFS) lay inside remote speech.
- Only the kept segments are diarized. The whole mic track gave 3 labels for one person (two
  were quiet remote sound at -67 and -70 dBFS) in 258 s; the kept segments gave 1 label in
  18-32 s.
- Synthetic test (2026-11-26): another person's voice mixed into the user's mic 20 dB below
  the user, plus two quiet clips at -62 dBFS. The mic split into the user and one more voice
  (cosine 0.12). 12 of the other voice's 17 chunks went to it and 5 to the user; none of the
  user's went to it. The quiet clip during remote speech was gated, the one with the remote
  side silent was kept. Joining the kept segments with 2 s of silence instead of 0.5 s split
  the user into four labels.
- Each label's voice embedding is written to the JSON (`speakers`) for step 5.

**Time.** On a 16 GB M1 with the default float16, measured 2026-11-26 on three Meet
recordings of 32, 38 and 48 minutes, the participants track took 6.2, 6.2 and 9.6 minutes
(10.2, 10.6 and 13.3 with pyannote as the diarizer):
- diarization with voice embeddings 45-64 s (pyannote 328-432 s);
- recognition and its checks 3.3-5.4 min;
- the rest 2.0-3.2 min, mostly language ID on the CPU. It runs alongside diarization, which
  used to hide it; now it is the largest part after recognition.

The mic track took under a minute. With float32, recognition alone took 21 minutes for 47
minutes on a quiet machine; with a browser and chat apps open, it was on course for over an
hour.

**What the transcript is for.** Later steps can fix spelling, punctuation, dialect, proper
nouns and speaker names. They cannot recover speech that was dropped, see through
fluent text that was invented, or separate two people merged into one chunk. The
script therefore ranks its goals as:

1. no omissions
2. no inventions
3. one speaker per chunk

Everything else is left to post-processing.

**What it does, and the measured reason for each step.** The measurements come from a
32-minute, 4-person Google Meet, compared with 10 other recognisers. There is no ground
truth; "omission" means a ≥ 5 s segment whose output is under 0.8× the other models'
median length.

- **VAD first.** silero-VAD (≤ 25 s segments) keeps silence and mic bleed away from the
  recogniser. Decoding fixed windows had produced edge duplicates and silence
  hallucinations. The user's mic picks up the remote audio about 50 dB down, and a
  recogniser fed whole windows transcribes that bleed as the user's speech.
  `--gate-dbfs -58` on the mic track is a second guard (see above for `--remote`).
- **Split at speaker changes (`--diarize`).** One VAD segment held 2+ people in 33 % of
  speech time. The recogniser tends to stop at a change of speaker: 「…資料を送ったんですけど。」
  ended a segment and the next person's 「それで終わりだと思います」 was lost.
  - Nemotron 3 Diarization runs locally on the whole track (on the mic track, on the kept
    segments). pyannote community-1 takes over above 8 speakers (`--diarizer pyannote` forces
    it).
  - Each segment is cut at the quietest point near every speaker change, and pieces under
    0.6 s are merged into a neighbour.
  - Labels are anonymous. Naming them is step 5's job.
- **Language per piece; nothing is fixed to Japanese.** Meetings may mix Japanese,
  English and Chinese. Cohere has no language ID and needs a language for each call.
  Forced to `ja`, it *translated* English speech into fluent Japanese (「Sounds good. I
  think we should finish the API review」 → 「いいですね。新しいAPIの旅行は終わりです」),
  which no later step can detect.
  - SenseVoice Small tags each piece with ja/en/zh/ko/yue and gives a rough transcript.
  - Its tag is unreliable on ~1 s clips: in four Japanese meetings, 3–10 % of segments,
    almost all about 1 s long, came out en/zh.
  - Each speaker label therefore gets a prior: its dominant language over pieces ≥ 2 s.
  - A prior other than the track's must be confirmed: Cohere decodes the label's five longest
    pieces in it, and most must match SenseVoice's transcript (romanised similarity ≥ 0.7).
    On 2026-11-26 a Japanese speaker whose sound had changed for ten minutes got a label of
    their own that SenseVoice tagged English. Under an English prior, their speech came out as
    English inventions or was discarded. Those pieces scored 0.00-0.47 (SenseVoice's text was
    often empty), the synthetic English voice 0.92-1.00.
  - When a ≥ 1 s piece's tag disagrees with that prior, Cohere decodes it in both
    languages. The other language wins only if its output matches SenseVoice's transcript
    well (romanised similarity ≥ 0.7) and clearly better than the prior's (by ≥ 0.3).
  - With a looser "closer one wins" rule, noise in a Japanese meeting became fluent
    English (「Three million barrels were quartered in New York.」). The real switches in
    the synthetic test scored 0.80–1.00 with margins of 0.37–0.71.
  - On a synthetic ja/en/zh track with known text (macOS voices, 12 utterances,
    including code-switching), romanised CER fell from 33.0 % (forced `ja`) to 6.5 %.
  - A Japanese utterance with English words stays Japanese with the words in Latin
    letters. A Chinese utterance with an English phrase is decoded as Chinese and keeps
    the phrase.
  - `--language xx` forces one language. Use it for Cohere languages SenseVoice cannot
    identify (fr, de, es, …). `--languages` limits what detection may pick.
- **Cohere Transcribe.** Of the four multilingual candidates, it recognised ordinary
  Japanese words best (best in 16 of 30 disputed segments; Whisper large-v3 12, Qwen3-ASR
  8, Granite 8). Context of ±0.4 s is added only on a segment's outer edges, because
  context across a cut duplicates words.
- **Adaptive re-split.** Lengths are counted in romanised letters (Hepburn for Japanese,
  pinyin for Chinese) so that every language is measured alike. A piece of ≥ 3 s that
  yields under 9 letters/s is split at its quietest middle point and re-decoded. For
  Japanese, 9 letters/s matches the 4.5 chars/s the rule was first tuned with.
  - Together with the speaker split, this took long-segment omissions from 11 to 2 of
    121.
  - A re-split is kept only if it adds at least 8 letters and 20 %. A cut through
    continuous speech can break a word for a one-character gain (「作った帽子」 →
    「作って。たぼうし。」).
  - The same re-split runs when a ≥ 3 s piece comes out under 0.8× the length of the
    checker's output for it. Cohere can stop after a sentence end with no speaker change
    while staying above the rate threshold (13 s of one speaker, last third lost).
- **16-bit models, and models freed after use.** Cohere and Granite are published in 16 bit.
  - Loading them as float32 took about 10 GB, and the whole process took 14 GB. On a 16 GB
    Mac with a browser and chat apps open, swapping made decoding 4–5× slower: a 47-minute
    meeting was a third done after 30 minutes.
  - On Apple MPS (and CUDA) the default is now `--dtype float16`. On 60 pieces spread over
    that meeting, Cohere's output was identical to float32 in 60 of 60, and Granite's in 59
    of 60 (romanised CER 0.17 %). It decoded 7.2× faster than real time, against 1.1× for
    float32.
  - bfloat16 changed 6 of 60 and was slower on MPS.
  - The diarizer and SenseVoice are freed before the recogniser loads.
- **Speed.** These figures are for 10 minutes of a 3-person Zoom meeting on an M1 with
  16 GB; that run went from 202 s to 158 s.
  - Cohere decodes each piece's first pass in batches of 8 pieces of similar length. That
    took 62.5 s, against 38.3 s one at a time. 80 of 83 outputs were identical; the other
    three differed in notation or in their last few words.
  - SenseVoice tags whole VAD segments on the CPU while diarization runs on the GPU. Only the
    pieces of segments split by speaker are tagged afterwards.
  - These did not help:
    - pyannote on the CPU: over 9 minutes, against 67 s.
    - A larger pyannote embedding batch: 64 took the same time, and 128 was 3× slower.
    - Batching SenseVoice: 3× slower.
    - Batching Granite: 1.1×.
  - Nemotron 3 Diarization replaced pyannote as the diarizer (2026-11-26). On three Meet
    recordings the whole pipeline (both tracks transcribed, speakers assigned) gave the same
    transcript within about 1 % of its letters, and the speaker of 96.7-98.8 % of the time was the
    same account as with pyannote. Where the video showed one clear speaker, the account
    agreed with it 98.4-100 % of the time with Nemotron and 98.1-99.8 % with pyannote.
  - pyannote's `segmentation_step` 0.2 halved its diarization (218-350 s to 116-179 s on
    those recordings) and changed the agreement of its labels with the video by -0.1 to -2.1
    points. On a 10-minute Zoom excerpt it had moved 18 % of speech frames. Not used.
  - VibeVoice-ASR recognises and diarizes in one model (MLX 4-bit, 7B). It took 356 s for
    the same 10 minutes, and its speaker turns come in 25–30 s blocks without timestamps
    inside them.
- **Repetition guard.** A phrase repeated 5+ times (seen: 「終わりに」 ×60) is re-decoded
  in halves, else collapsed.
- **Short-clip cross-check.** Clips under 2 s are also checked against a model that
  cannot invent fluent text: Granite TurboCTC (CTC) for en/fr/de/es/pt/it/ja, and
  SenseVoice's transcript for zh/ko. Other languages get no check.
  - When the two outputs share almost nothing, the clip is moved to `discarded`.
    Examples caught: 「福島県佐々木市の拝見」, 「よろしくお願いします」 on laughter.
  - "Almost nothing" means romanised similarity under 0.5. For Japanese it also needs
    kana similarity under 0.3. Granite often answers in English letters, so 「英愛に」 vs
    「aiに」 must still count as a match.
  - Plain back-channels in ja/en/zh are exempt.
  - Measured on Japanese, it catches about 3 of 4 noise clips and wrongly drops about 2 %
    of short real utterances. Some inventions still pass (「呂首相」).
  - Granite beat SenseVoice as a checker on Japanese (29 vs 17 of 39 noise clips caught),
    so SenseVoice checks only the languages Granite lacks. The Chinese check has only been
    run on synthetic speech.
  - A loudness gate was worse, because quiet real speech exists.

Output JSON: `{engine, model, stats, languages, chunks: [{timestamp: [a, b], text,
language, level, segment, speaker_label, flags}], discarded: [{timestamp, raw_text,
check_text, similarity, language}]}`. `languages` holds the track's and each speaker
label's prior.

- One chunk is one speaker's stretch of speech.
- Chunks with the same `speaker_label` are the same voice.
- `discarded` is kept for audit. Consult it when the minutes seem to miss a word at that
  time.

Do not, without measuring first:

- Correct or punctuate the transcript (the user does not care about notation).
- Pass prompts or hotwords. A prompt made Kotoba-Whisper stop early and drop words.
- Add noise reduction (untested; denoisers can hurt recognition).
- Gate the participants track by loudness.

`--engine reazon` (ReazonSpeech k2 v2, Japanese only, no gated download) is a fallback
for Japanese-only meetings. It recognised everyday words well but was the least complete
on long segments (22 of 121 short by the proxy).

Known limits of the language handling:

- Not tested on real mixed-language meetings. No local recording had any.
- When two people speak different languages with no pause and diarization gives them one
  label, the piece is decoded in one language. Synthetic 「没问题。ありがとうございます」
  became 「めいわんち…」.
- Short (< 1 s) utterances always take the speaker's dominant language.

### 4. Identify who is in which tile

Meeting apps reorder participant tiles mid-meeting. Positions (`TL`/`TR`/`BL`/`BR` for
a 2×2 grid; extend to the grid you actually see) cannot be hard-coded.

**Google Meet on macOS: let `propose_tiles.py` propose layouts, names and the cue.**

```
python3 scripts/extract_frames.py <mp4> --workspace <dir> --every 60 --subdir mins
$VENV_PY scripts/propose_tiles.py --app meet --frames <workspace>/mins/*.jpg --self <the user's tile name> \
  --out <workspace>/tiles.json
```

It prints, per layout, a `--layout` spec, a `--mapping` and the frame to build references
from; per name, camera on or off; and the suggested `--cue`. It uses macOS Vision (text and
faces, on the machine) and the frames of one layout together.
- Measured 2026-11-26 on three Meet recordings (gallery of 3, 4 and 2×2; share strip with and
  without the user's tile; 2-over-3 gallery): every proposed tile within 1-5 px of the measured
  edges, every name right except one misread character (鈴木一郎 read as 鈴木一朗), and the
  two camera-off people (an initial and a profile-photo avatar) found, so `--cue both` was
  proposed where it had been needed. Shared-screen text was not taken for names.
- Read one frame of each layout yourself and correct the mapping: Vision misreads a character
  now and then, and small tiles cut long names (the script maps "Name Lastn..." to the full name
  it saw elsewhere).
- A name must be read as white text at least once. On 11 Meet recordings (2026-11-26) this
  dropped a Gemini tip's "Don't show again" button and a toolbar control that had been taken
  for names, and changed nothing else.
- A name seen in one layout and in under 40 % of the frames is dropped, because shared-screen
  and chat text look the same way, unless its tile has the size of another named tile in that
  layout (within 4 %) and its label sits where theirs do (within 10 px). That keeps a person
  who joined late or left early; the script lists them as `taken although seen in one layout and
  few frames`.
  - Without it, on 2026-11-24 a participant seen until minute 27 of 60 was dropped. Their voice
    had a label of its own, but with no name for their tile, the label took the name of another
    tile from a few stray samples and showed up as a second person on that account.
  - Measured 2026-11-26 on 12 Meet recordings: the rule kept that participant and the user's
    own tile twice (once misread), and still dropped all 8 shared-screen and chat texts.
- Check the printed `not taken as names` list anyway: a name there whose person spoke needs
  to be added by hand (`build_name_refs.py --append` from a frame showing their tile).
- A region whose corner name sits more than 40 px above its bottom is several tiles merged, and
  is not proposed; the script prints `not proposed: a region ...` with its frames. Tiles merge
  when the person in one of them speaks in most of a stretch's frames: Meet's faint glow around
  a speaking tile (pixel values 40-75 against a background of 19) fills the gaps next to it.
  Real tiles read 2-30 px; the merged regions on 12 Meet recordings read 44, 78 and 159, and
  dropping them changed nothing else. Measure such a stretch's layout by hand if it matters,
  and run `check_frame.py` on a frame from every stretch of the meeting.
- Camera on/off only chooses the cue. It never says how many people an account has.
- It does not read Zoom (touching tiles; the strip's labels were readable in 2 of 8) and needs
  macOS. Otherwise, or when its proposal fails `check_frame.py`, do it by hand:

1. Sample a handful of frames with
   `scripts/extract_frames.py <mp4> --workspace <dir> --times "00:01:30,00:15:00,00:30:00"`.
2. Read them with your vision. For **each sampled frame** list the name under each
   tile. Pick a frame where all participants are visible in the gallery view.
3. Pass that mapping to `scripts/build_name_refs.py` to extract pixel-template
   references for each name label (one PNG strip per name, saved to
   `<workspace>/name_refs.npz`).

Example:

```
$VENV_PY scripts/build_name_refs.py --app meet \
  --frame <workspace>/frames/frame_001500.jpg \
  --mapping 'TL=山田太郎,TR=佐藤花子,BL=鈴木一郎,BR=高橋健' \
  --out <workspace>/name_refs.npz
```

`--app` (`meet` / `zoom`, from `probe.py`'s `app`) sets the label geometry, the default
layouts and the cues; frames carry no tag, so `build_name_refs.py` and `check_frame.py`
need it explicitly.

The user's own name (the one on track 2) must be included — the detector uses it to
exclude it from participant-track labelling, because the user's utterances already come
from the me track and shouldn't be re-attributed from video noise.

**Layouts.** Apps change their layout during a meeting. Meet's only default fits its
full-window 2×2 gallery, and Zoom has no default. Look at frames across the whole meeting
(a contact sheet of the per-minute frames from step 6 shows it at a glance), and measure
every layout you see:

- **Meet screen share.** The tiles move to a strip on the right. With four remote people,
  the user's tile sits below the 2×2 strip.
- **Meet gallery of unequal rows.** For example, two tiles over three after a share.
- **Zoom.** A strip of small touching tiles above the shared screen, centred, so it moves
  when someone joins.
- **A late joiner** changes the grid in either app.

Pass each layout with `--layout` to `build_name_refs.py`, `check_frame.py` and
`assign_speakers.py`. `references/visual-cues.md` gives, per app, the spec, how to measure
and the values measured so far.

Build the references from one frame:

- Add a name that is outside that frame's grid (often the user's own tile) from another
  layout with `--append`.
- Small tiles truncate long names; use the full name seen in a bigger tile as the reference
  name.
- A label that looks different for a while (Zoom's muted-mic icon pushes the name right)
  gets a second reference `name|variant`.

Then verify the detector before step 5. Pick two or three frames where you can see who is
talking (Meet: the blue outline and sound-wave dots; Zoom: the green outline). Choose them
in different tiles and in every layout, and run:

```
$VENV_PY scripts/check_frame.py --app meet --frame <workspace>/frames/frame_000800.jpg \
  --refs <workspace>/name_refs.npz --self 高橋健 [--layout SPEC ...] [--cue CUE]
```

Every frame must report the right name in every tile and the right speaker. If not, the
tile geometry does not fit this recording — fix it (see `references/visual-cues.md`)
instead of continuing. A pipeline that runs cleanly can still attribute nearly
everything to one person. After step 5, also sanity-check the speaker counts against
what the transcript content suggests.

### 5. Assign a speaker to each participant chunk

```
$VENV_PY scripts/assign_speakers.py \
  --video <mp4> \
  --participants <workspace>/asr_participants.json \
  --me <workspace>/asr_me.json \
  --refs <workspace>/name_refs.npz \
  --self 高橋健 \
  [--layout SPEC ...] [--cue CUE] [--seen <workspace>/tiles.json] \
  --workspace <workspace> \
  --out <workspace>/speaker_tagged.json
```

The app, the video size and the default cue come from the recording. It stops rather than
guess when the `app` tag has no screen reader; `--app` overrides the tag.

**Pass `--seen` with `propose_tiles.py`'s `tiles.json`** when you used it. A name template can
match another person's video where no layout fits (a missed layout, a change of layout), and
the meeting then gets votes for someone who is not there. `--seen` ignores a name's matches
outside the minutes in which `propose_tiles.py` read that name as text anywhere in the frame,
give or take one frame interval. Names you added or renamed by hand are not limited.
- On 2026-11-24 a participant last read at minute 27 was matched at 0.31-0.39 on another
  person's tile in minutes 40-46, where no proposed layout fitted. The video moved 9 chunks
  away from their voice labels: 5 to the absent person, 4 to the name of a merged region.
  With `--seen` and the merged region dropped, all 9 followed their voice labels again.
- On 2026-11-20 the user's own name, misread as a different name, had collected votes as a
  remote person; `--seen` removed them (it was read as text in 2 minutes only). On 2026-11-26
  nothing changed.
- Raising the match threshold did not separate those matches. That participant's real
  matches scored 0.30-0.93. Ignoring frames where the layout names under half its tiles
  removed them too, but on a meeting whose layout kept changing it also dropped 45 % of all
  matches.

- Zoom's only cue is `outline`, the green outline inside the tile.
- Meet's cues are `indicator` (the blue dots, the default), `border` (the outline outside
  the tile) and `both`.

**Meet: if anyone has the camera off, pass `--cue both`** (`propose_tiles.py` suggests it).
A camera-off tile shows no blue dots, only a coloured outline (`references/visual-cues.md`). Measured on 2026-11-24 (47 min,
four remote people, two of them camera-off, a screen share for 45 min):

- With the blue indicator only, both camera-off voices were named after a third person, and 135 chunks went
  to the wrong person.
- With `--cue both`, all four voice labels were named correctly: 92–93 % purity, and 76 %
  for one person who spoke only at the end.

`--cue both` needs layout edges accurate to a few pixels. `check_frame.py` must show
`border≈0` on unlit tiles.

The speaker is decided by the voice first and named and corrected by the video. The
participants transcript must come from `transcribe.py --diarize`, which gives every chunk
an anonymous `speaker_label`.

1. **Video timeline.** The whole video is read once at 4 fps (about 70 s for 32 min).
   - Tile names are template-matched against `name_refs`. A tile counts only on a clear
     match: score ≥ 0.3, ≥ 0.15 above the runner-up, and no other tile with the same name
     scoring higher.
   - Frames whose layout is not the gallery give no evidence, rather than wrong evidence.
     Measured: in the settled gallery the right name scored 0.7–0.97. During a screen
     share or the spotlight intro, the 2×2 boxes miss the labels and scores stayed below
     ~0.4 with no clear winner.
   - A sample votes only when exactly one named tile is lit. Two lit tiles is usually a
     back-channel over the main speaker, which the indicator cannot attribute.
2. **Name each voice label** by the video votes of all its chunks over the whole meeting.
   The script prints the mapping and how pure it is (here 87–98 %). A label whose runner-up
   holds ≥ 25 % is reported as MIXED, and its chunks follow their own video evidence.
3. **Correct per chunk** (Meet only; see the Zoom note below). When a chunk's own video is
   clear (≥ 3 votes covering at least half the chunk, ≥ 80 % for one name) and names someone
   else, the video wins.
   - **Zoom: off.** Zoom's outline jumps to whoever made the latest sound, a listener's
     back-channel included, and stays there. On 2026-11-24 it was lit 97 % of the time, and
     the main speaker's label agreed with it only 75 % even on chunks of 4 s or more.
     Where they disagreed on long chunks, the content sided with the voice. So in Zoom the
     video only names whole labels, the voice decides each chunk, and a MIXED label is
     reported for a content check (`screen_apps.App.chunk_video`).
   - Diarization also gathers short fragments of several people into a minor label. On
     2026-11-24, 24 fragments of the main speaker's sentences sat in a minor speaker's label. Read a minor
     label's short chunks against their neighbours and correct them by content.
   - On 2026-11-20, the content sided with the video in every case that could be judged.
     Example: 「鈴木さん、すみません」 had been labelled as 鈴木 himself.
   - On 2026-11-24, about 26 of 44 overrides were right by content. These were fragments of
     one person's sentence that diarization gave to another voice.
   - About 13 were wrong:
     - a listener's 「うん」 while someone else held a long turn (the speaker's tile stays lit)
     - short replies right after a long turn, while the previous speaker's outline was still lit
   - Meet's cues lag the voice. Agreement with the voice labels peaked with the video read
     0.25–0.5 s later overall, and 1.25–1.5 s later just after a change of speaker. Shifting
     the video by that much fixed the late replies but moved more back-channels to the main
     speaker, so no shift is applied.
   - Short chunks at a change of speaker are where neither cue is reliable. Read the
     overrides there by content and correct them (below).
4. **Fallback.** Chunks with no label take their own video, then neighbours within 20 s.
   `--intro-fallback` is rarely needed now: the voice labels carry names through a
   spotlight intro.
5. **Accounts and people.** Steps 2-3 give each voice label an *account* (a tile name).
   Several labels on one account are compared by the voice embeddings that `transcribe.py`
   wrote. Labels at cosine ≥ 0.85 are one person; every other account with several labels is
   marked for a content check, because the voice cannot tell one person whose sound changed
   from two people.
   - Measured 2026-11-26 on six Meet recordings, where the diarizer (Nemotron and pyannote
     alike) gave one account two labels: one person whose voice changed for about ten minutes
     scored 0.50-0.54, two different people 0.20-0.54 (six pairs). Halves of one label's turns
     scored 0.85-0.99 (18 splits). Re-running pyannote on that account's audio alone split it
     the same way, so a second diarizer does not settle it.
   - A missing tile name also puts two labels on one account: the speech of a person left out
     of the mapping (step 4) is counted for whichever tile the video shows. Check the names
     first.
   - The people of a multi-person account are named `<account>・話者N` (by speaking time).
     A video override changes only the account; when that account has several people the
     chunk keeps the account name until the content decides.
   - On the user's mic the loudest voice is the user (closest to the mic); other voices are
     `<user>・話者N`. In a synthetic test the user was -35 dBFS and the other voice -55.
   - With tile names standing for two people (a test that gave two remote people's tiles one
     account name), the account kept both people apart (cosine 0.155) where the earlier code
     had merged them into one name.
   - `<workspace>/accounts.json` lists every account's people, labels, seconds and pair
     decisions; `check: true` marks a person to confirm.

Measured on the 32-minute meeting, compared with the earlier video-only assignment:

- During the screen share, where the video cannot name tiles, the 8 chunks of 佐藤's
  explanation moved from 山田 to 佐藤, which is correct by content.
- On the 303 chunks where the video shows one clear speaker, agreement rose from 96.4 % to
  98.0 %.

Each segment records `speaker` (the person's display name), `account`, and
`speaker_basis`: `voice+video`, `voice` (no clear video for this chunk), `video_override`,
`video_in_mixed_label`, `video`, `neighbour`, `intro_fallback` or `track` (the user's mic with
one voice). It also records the chunk's `video_votes`. The report marks every basis except
`voice+video` and `track` with ⬇︎ and a Japanese tooltip.

Check the printed label mapping. A MIXED label, or a name missing from the mapping, means
diarization merged or missed someone: read those chunks by content. A label named after
someone whose voice it cannot be means the cue missed a person, for example a camera-off
tile without `--cue both`.

**Name the people of a multi-person account by content.** For every account printed with
several people (or `check: true` in `accounts.json`), read its people's chunks: self
introductions, being addressed by name, what they are responsible for. Replace
`<account>・話者N` with the name in `speaker` and set `speaker_basis` and `speaker_inferred` to
`content`. If the content shows one person (the same topics and manner; a change of
microphone or room changes the voice), set `speaker` to the account name for all of them. If
the content does not name someone, ask the user once (they usually know who sat in their own
room); otherwise keep `<account>・話者N` and say so in the minutes. Never count or name people
from the picture.

**Read the short utterances at changes of speaker.** An open-weight zero-shot NLI
classifier (mDeBERTa-v3 xnli, on the machine) was tried as a pointer to them. On 24
utterances picked by hand it chose the right speaker for 17, including 3 of 4 known errors; on
the whole 2026-11-26 meeting it flagged 53 of 98 short utterances at changes of speaker,
self-introductions among them, so it is not used. Read them, and every `video_override` chunk,
against their neighbours. Where the content clearly names the speaker, set `speaker` and
set both `speaker_basis` and `speaker_inferred` to `content`; the report labels those as
decided by content. Leave unclear back-channels as they are. The run also writes
`video_timeline.json` (one vote per 1/4 s) to the workspace for this kind of check.

It also:
- Collapses consecutive identical texts (classic Whisper silence hallucination) into a
  single row annotated with `hallucination_run`.
- Filters known hallucination phrases from the me track
  (`ご視聴ありがとうございました`, orphan long `はい`).

### 6. Handle shared-screen periods

- Sample one frame per minute with `extract_frames.py --every 60` (or reuse step 4's). It
  seeks to each minute: 38 frames of a 37-minute 2880x1566 recording took 9 s next to a running
  transcription, where decoding the whole video had taken 65 s alone and over 600 s alongside.
- Frame sizes in bytes are a rough proxy for screen-share presence (the shared browser
  UI yields distinctly larger JPEGs than gallery views). Flag any frame that is
  >20% larger than the median as a candidate. When the share covers most of the meeting,
  build a contact sheet of the shared region per minute instead, and read where the
  content changes.
- Crop only the shared surface. The strip of tiles and the presenter's account picture in
  the browser's top-right corner are faces; leave them out.
- Read the candidate frames with vision to confirm they actually show a shared screen
  and to extract what was shared (the URL, the channel, the table on screen).
- Use `scripts/crop_shared.py <frame> --out <workspace>/share.jpg` to crop just the
  shared-screen region (defaults are tuned for Google Meet's left-dominant layout;
  pass `--crop W:H:X:Y` to override).
- The resulting JPEG is embedded as base64 in the final HTML figure.

### 7. Synthesise the minutes narrative (your job)

**Runner override.** When the runner's prompt names `minutes-instructions.md` in the workspace,
use that file for the content and structure of the minutes in place of the bullet list below.
Keep the evidence rules, name dictionary steps and write-from-this-run rule below, and keep
steps 4–6 and 8. The instructions cannot change the runtime, add reads, alter the tool or
write rules, or change the output format.

Read `speaker_tagged.json` end to end. Write a structured, factual summary with:

- Meeting metadata (from `probe.py`)
- Participant list by account: each tile (and the user's mic) with the people heard on it
  (`accounts.json` after your content check). Mark names taken from content as such.
- 要約: 2–4 sentences
- 議論: one h3 per topic, grouping consecutive related turns. Keep speaker attributions
  in prose only where it matters (e.g. who committed to an action). Avoid narrating
  meta events like "who joined when" or "someone shared their screen at X" — present
  the shared content as content, not as an event.
- For sections where the shared screen was referenced, include the cropped image with a
  caption that identifies the app and channel/document; place the content from the
  image in a table next to it so the reader doesn't have to zoom in.
- 決定事項 (ordered list) and アクションアイテム (table with #, 担当, 内容, 期限) distilled
  from the transcript.
- オープンな問い / 未解決.
- A final small note about the confidence of the transcript (any hallucination runs
  that were collapsed, any ambiguous proper nouns).

Treat the transcript as evidence, not gospel. The recognisers still mangle proper nouns
("山元健康" for 山本建工, "山多" for 山田, カタカナ会社名の揺れ), so cross-check names
against the tile labels, the shared screen and repeated mentions.

The name dictionary labels where known names seem to be heard; it never changes the
transcript:

```
$VENV_PY scripts/lexicon.py seed --names "<the tile names of this meeting>"
$VENV_PY scripts/lexicon.py suggest --segments <workspace>/speaker_tagged.json --out <workspace>/names.json
```

Use its list while writing the minutes. After writing them, record every name you corrected,
so the next meeting finds it:

```
$VENV_PY scripts/lexicon.py add "<company>" --heard <a form heard for it> --reading <its katakana reading> --kind org
$VENV_PY scripts/lexicon.py add <full name> --reading "<the name on the tile>" --heard <a form heard for it> --kind person
```

Give a name written in Latin letters its katakana reading (`--reading`), since the transcript
writes it in kana. Measured 2026-11-26: on the 11-26 transcript, a dictionary with the tile
names, the names corrected in the 11-24 minutes and two readings labelled 9 places, all right
(two misheard forms of a company name, a misheard surname four times, ...), and missed names
never confirmed before. On 23
corrected names of two meetings, a dictionary of tile names only labelled 1 (right); one that
had learned the other names labelled 10, all right. The dictionary lives in the cache next
to the venv and holds real names; it never goes into the repository. Attribution can also
be wrong on fast exchanges; when who-said-what matters for an action item, check the
content (e.g. dialect, who is being addressed) before assigning an owner.

Write the minutes from the transcript of *this* run, end to end. Do not reuse minutes
written from an earlier, worse transcript — that is how a whole section of a meeting
and several owners went missing once.

### 8. Build the final HTML

```
$VENV_PY scripts/build_html.py \
  --title "<meeting title>" \
  --subtitle "2026-01-15 (木) 10:00 〜 10:32 JST ・ 32分28秒 ・ Google Meet" \
  --segments <workspace>/speaker_tagged.json \
  --minutes <workspace>/minutes_body.html \
  --shared <workspace>/share.jpg \
  --speakers '山田太郎=#c05a00,佐藤花子=#1a7a3a,鈴木一郎=#7c3aed,高橋健=#2563eb' \
  --self 高橋健 \
  --out <alongside-source>/<basename>.html
```

`minutes_body.html` is the HTML chunk you authored in step 7. It is wrapped in the
template's tab panel, so start it with `<section>…</section>` blocks — no `<html>` or
`<body>`.  Reference embedded shared-screen images inside it as `<!-- SHARED:0 -->`,
`<!-- SHARED:1 -->`, in the same order as the `--shared` arguments; the script
replaces the markers with `<img src="data:image/jpeg;base64,…">`.

The output is a single file: inline CSS, inline SVG icons, base64-embedded images,
CSS-only tabs (no JavaScript). Open it in a browser to verify tab switching, dark-mode
contrast, and that every shared image rendered.

**Runner overrides.** When the runner runs this skill, its prompt names the report path and
any user files copied into the workspace. Follow these instead of the default output
above:

- **Custom HTML template:** the runner copies the template into the workspace as
  `report_template.html` and names it in the prompt. Pass
  `--template <workspace>/report_template.html` to `build_html.py`, keeping `--out` at the
  HTML report path the prompt names.
- **Markdown:** write the Step 7 narrative as Markdown to `<workspace>/minutes_body.md`.
  Do not attach shared-screen images or write raw HTML in the narrative; describe shared
  screens in text. Run `scripts/build_markdown.py` with the same inputs as `build_html.py`
  (`--title`, `--subtitle`, `--segments`, `--minutes`, `--speakers`, `--self`, `--out`)
  instead of `build_html.py`. It writes one `report.md` with an H1 title, the metadata
  line, the narrative, then `## Transcript` with every tagged turn in order. Do not pass
  `--template`; a template with Markdown is refused.

### 9. Clean up

Delete the workspace directory if the user hasn't asked to keep it. Always leave the
source mp4 and the final `.html` next to each other and nothing else.

## Communication with the user

- **Progress**: short line per step. "書き起こし中" is more useful than silence while
  the recogniser works through the audio.
- **Interrupting for the tile mapping is expected**: show the key frame with your
  identification (`TL=…, TR=…, BL=…, BR=…`) and proceed. Only ask the user if you
  genuinely cannot identify a face from the video (e.g. muted camera with just an
  initial).
- **Ask once about unnamed people on one account**: when an account (often the user's own
  mic) has a voice the content does not name, ask the user who it was; do not guess.
- **Do not surprise them with Whisper's errors**: when a proper noun appears garbled in
  the transcript, write the corrected form in the minutes and keep the raw form in the
  transcript tab (that's its job).

## Failure modes to catch

- Only one audio track: wrong input shape — explain and stop.
- An app without a screen reader (`assign_speakers.py` stops on its tag): the transcript
  and voice labels still work. Name the labels by content and a few frames you look at
  yourself, and say so in the minutes. To support the app, add its reader to
  `screen_apps.py`. Do not pass `--app` for an app it isn't: one app's cues give wrong
  answers on another.
- Model download blocked (no network / Hugging Face rate limited): stop with a clear
  message, do not fall back silently to a worse model.
- Gated model not accepted (401/403 for Cohere or pyannote): ask the user to accept the
  terms on the model page and run `hf auth login`. Offer `--engine reazon` (or dropping
  `--diarize`) only as an explicit, stated downgrade.
- First Python environment bootstrap often hits sandbox or permission issues; the
  prompt may need `/sandbox` or explicit install permission before setup can
  succeed. State this plainly rather than looping.

## Where to look next

- `references/quickstart.md`: a concrete end-to-end bash transcript of a real 32-minute
  recording. If you want a runnable template, start here.
- `references/visual-cues.md`: per app, the pixel positions and colour thresholds of the
  speaking cues and name labels, and the layouts measured so far. Open this when speaker
  detection accuracy drops or a new layout appears.
- `scripts/`: the executable pieces. Read a script before you edit it; most are short.
  - `build_markdown.py`: Markdown counterpart of `build_html.py`; takes the same meeting
    inputs and writes `report.md` (one H1 title, metadata line, minutes, `## Transcript`
    with every tagged turn in order and escaped literal text).
  - `_speaker_core.py`: app-independent layouts and name-label matching.
  - `screen_apps.py`: what each app draws (cues, label geometry, default layouts) and
    which app a recording is.
  - `build_name_refs.py`, `check_frame.py` and `assign_speakers.py` import both.
  - `propose_tiles.py`: Meet layouts, names and the cue from frames (macOS Vision).
  - `lexicon.py`: the name dictionary (labels names; never edits the transcript).
- `assets/report_template.html`: the base HTML with CSS variables and the tab
  mechanism. `build_html.py` injects content into `{{TITLE}}`, `{{SUBTITLE}}`,
  `{{SPEAKER_CSS}}`, `{{SPEAKER_KEY}}`, `{{MINUTES_BODY}}`, `{{TRANSCRIPT_BODY}}`
  markers.
