#!/usr/bin/env python3
"""Transcribe one audio track as accurately as possible, in whatever language is spoken.
Run inside the skill venv (setup.sh).

What matters here, and what does not
------------------------------------
Later steps (minutes writing, a name dictionary, the video) can repair notation, punctuation,
dialect, proper-noun spelling and speaker *names*.  They cannot repair:
  1. omissions      - speech that never reached the transcript
  2. inventions     - text that was never said (on noise, repetition loops, or a translation
                      into the wrong language, which reads as fluent text)
  3. mixed chunks   - two people's words in one chunk; who-said-what is then lost for good
So this script optimises for those three, in that order, and leaves the rest alone.

Meetings may mix Japanese, English and Chinese, so nothing is fixed to one language.  With
`language="ja"` forced, Cohere *translated* English speech into fluent Japanese
(「Sounds good. I think we should finish the API review」 -> 「いいですね。新しいAPIの旅行は終わりです」).
Each piece is therefore decoded in the language actually spoken.

Pipeline (measured on a real 32-minute, 4-person Japanese Google Meet and on a synthetic
ja/en/zh track with known text; see the skill's SKILL.md for the numbers)
  1. silero-VAD speech segments (min silence 300 ms, <= 25 s).
  2. --diarize: every VAD segment is split where the speaker changes (Cohere tends to stop at
     a speaker change).  Pieces under 0.6 s are merged into a neighbour.  Labels are anonymous;
     names are assigned later from the video and content.
     The diarizer is NVIDIA Nemotron 3 Diarization (streaming, local, at most 8 speakers).
     Measured 2026-11-26 on three Meet recordings (32-48 min) against pyannote community-1: 19-30 s
     instead of 218-350 s, and its labels agreed with the video's clear single speaker as well
     (97.4 / 96.4 / 97.3 % against 96.9 / 94.4 / 97.6 %).  On six Meet recordings both models split
     the same voices: where one account got two labels (3 recordings) they did so alike.
     pyannote takes over when --num-speakers / --min-speakers exceed 8 or Nemotron fills all 8
     channels (--diarizer pyannote forces it).  Nemotron takes no speaker count.
     One account (a tile, or the user's mic) can carry several people, so the count of accounts
     is only a lower bound (--min-speakers).  Measured 2026-11-26 with pyannote: fixed and
     minimum counts gave identical labels on three whole recordings (Meet 37.5 and 47.7 min, Zoom
     47 min); on 10 min where three people spoke, fixing the count at 2 merged two of them, the
     minimum 2 found 3.
     With --gate-dbfs (the mic track) only the kept segments are diarized: with pyannote the
     whole mic track gave 3 labels for one person (two were quiet remote sound at -67 and -70
     dBFS) in 258 s, the kept segments 1 label in 18 s.  Each label's voice embedding (pyannote's
     WeSpeaker model; pyannote's own centroid when it diarized) is written out for the account
     check in assign_speakers.py.
     Mic gate with --remote: a segment under --gate-dbfs is dropped only while the remote side
     speaks (or when it is far below the gate).  On 2026-11-26 all 7 gated mic segments
     (-67..-63 dBFS) lay inside remote speech; a person farther from the mic than the user
     (expected about 20 dB quieter) is kept when the remote side is silent.
  3. Language per piece.  SenseVoice Small (zh/en/ja/ko/yue, non-autoregressive) gives a
     language tag and a rough transcript for every piece.  It tags whole VAD segments on the CPU
     while diarization runs, and later only the pieces of segments that were split, since an unsplit
     segment is one piece with the same clip.  Its tag is noisy on short clips
     (about 8 % of mostly ~1 s clips in a Japanese meeting came out zh/en), so each speaker
     label gets a prior = its dominant language over pieces >= 2 s.  A prior other than the
     track's must be confirmed: Cohere decodes the label's longest pieces in it and must reproduce
     SenseVoice's transcript of most of them (a Japanese speaker whose sound had changed was
     tagged English, and the English prior turned his speech into English inventions).  When the tag and the prior
     disagree on a piece >= 1 s, Cohere decodes it in both languages; the other language wins
     only if its output matches SenseVoice's text well (romanised similarity >= 0.7) and by a
     clear margin (>= 0.3).  A looser rule let noise in a Japanese meeting become fluent
     English (「Three million barrels were quartered in New York.」).  `--language` forces one language
     (needed for Cohere languages SenseVoice cannot identify, e.g. fr/de/es).  `--languages` limits
     automatic detection to the listed codes; omitting it keeps the historical default list
     (ja, en, zh, ko) and the English fallback, while an explicit list uses its first entry as the
     fallback when no tagged piece is in the list.
  4. Cohere Transcribe decodes each piece in its language.  +-0.4 s of context only on the VAD
     segment's outer edges (context across a cut duplicates words), 0.3 s silence padding.  The
     first decodes run in batches of similar length (1.6x faster on MPS); a few outputs differ from
     one-at-a-time decoding in notation or by a trailing word.
  5. Adaptive re-split: a piece >= 3 s that yields < 9 romanised letters/s, or less than 0.8 x
     the checker's output length, is split at its quietest middle point and re-decoded (up to
     2 levels).  Kept only if it adds >= 8 letters and >= 20 % (a cut through a word can win by
     one character).  Lengths are counted in romanised letters so ja/en/zh compare alike.
  6. Repetition guard: a phrase repeated 5+ times is re-decoded in halves, else collapsed.
  7. Short-clip cross-check: clips under 2 s are compared with a model that cannot invent
     fluent text - Granite TurboCTC (CTC) for the languages it knows, SenseVoice otherwise
     (Chinese, Korean).  If they share almost nothing (Japanese: kana < 0.3 and romaji < 0.5;
     others: romanised < 0.5) the clip goes to `discarded`.  Plain back-channels in ja/en/zh are
     exempt.

Output JSON:
  {audio, engine, model, elapsed_seconds, stats, languages,
   speakers:  {label: {seconds, embedding}},   (with --diarize)
   chunks:    [{timestamp: [a, b], text, language, level, segment, speaker_label, flags}],
   discarded: [{timestamp, raw_text, check_text, similarity, language, reason}]}
"""
import argparse
import difflib
import json
import os
import re
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor

os.environ.setdefault("PYTORCH_ENABLE_MPS_FALLBACK", "1")
os.environ["PYANNOTE_METRICS_ENABLED"] = "0"  # pyannote.audio 4 sends usage telemetry by default

import numpy as np
import soundfile as sf
import torch
from silero_vad import get_speech_timestamps, load_silero_vad

SR = 16000
DEVICE = "mps" if torch.backends.mps.is_available() else ("cuda" if torch.cuda.is_available() else "cpu")
COHERE_REPO = "CohereLabs/cohere-transcribe-03-2026"
GRANITE_REPO = "ibm-granite/granite-speech-5.0-470m-turboctc"
SENSEVOICE_REPO = "csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17"
REAZON_REPO = "reazon-research/reazonspeech-k2-v2"
DIAR_REPO = "pyannote/speaker-diarization-community-1"
NEMOTRON_REPO = "nvidia/Nemotron-3-Diarization"

COHERE_LANGS = {"en", "fr", "de", "it", "es", "pt", "el", "nl", "pl", "zh", "ja", "ko", "vi", "ar"}
GRANITE_LANGS = {"en", "fr", "de", "es", "pt", "it", "ja"}
SENSEVOICE_CHECK_LANGS = {"zh", "ko"}  # checker for languages Granite lacks; none for the rest
SENSEVOICE_TO_COHERE = {"ja": "ja", "en": "en", "zh": "zh", "ko": "ko", "yue": "zh"}

CONTEXT_S = 0.4
PAD_S = 0.3
DIAR_FR = 100            # diarization frames per second
MIN_RUN_S = 0.5          # speaker runs shorter than this are absorbed
CUT_SEARCH_S = 0.25      # move a speaker change to the quietest point within +- this
MIN_PIECE_S = 0.6
LID_PRIOR_MIN_S = 2.0    # pieces at least this long define a speaker's language prior
LID_TRY_MIN_S = 1.0      # pieces at least this long may switch away from the prior
LID_LABEL_PIECES = 5     # a label's prior leaves the track's language only when Cohere, decoding the label's
                         # longest pieces (up to this many) in that language, reproduces SenseVoice's transcript
                         # of most of them (romanised similarity >= SWITCH_MIN_SCORE).  Measured 2026-11-26: one
                         # Japanese speaker whose sound changed for ten minutes got a label of its own that
                         # SenseVoice tagged English; with an English prior its pieces became English inventions
                         # (「Three million barrels were quartered in New York.」) or were discarded.  Its pieces scored
                         # 0.00-0.47 (SenseVoice's text often empty); the synthetic English voice 0.92-1.00.
SWITCH_MIN_SCORE = 0.7   # leave the speaker's language only if the other output matches the
SWITCH_MIN_MARGIN = 0.3  # language-neutral transcript well, and clearly better (noise matched
                         # English loosely and Cohere invented 「Three million barrels…」)
LPS_MIN = 9.0            # adaptive re-split threshold: romanised letters per second
MIN_SPLIT_S = 3.0
MAX_DEPTH = 2
YARDSTICK_RATIO = 0.8    # re-split when shorter than this x the checker's text
MIN_GAIN_LETTERS = 8     # a re-split must add at least this many romanised letters ...
MIN_GAIN_RATIO = 0.2     # ... and this share
SHORT_CHECK_S = 2.0
GATE_FLOOR_DB = 12.0     # with --remote, a segment this far below --gate-dbfs is dropped anyway
REMOTE_OVERLAP = 0.5     # ... and one under the gate is dropped when this share of it is remote speech
REMOTE_PAD_S = 0.3
STITCH_GAP_S = 0.5       # silence between kept segments when only they are diarized (2.0 split the user into
                         # 4 labels on a synthetic two-voice mic track, against 2 labels at 0.5)
NEMOTRON_SPEAKERS = 8    # Nemotron's output channels; more people than this go to pyannote
NEMOTRON_MODE = (340, 40)  # chunk and right context in encoder frames: the model card's 30.4 s latency
NEMOTRON_MIN_S = 1.0     # a Nemotron channel with less speech than this is dropped
EMB_MIN_RUN_S = 1.5      # voice embeddings come from single-speaker runs at least this long,
EMB_MAX_RUN_S = 10.0     # cut to this length,
EMB_RUNS = 40            # at most this many per label, spread over the track
# First decodes run this many pieces of similar length at once.  On 83 pieces of a Zoom meeting
# (MPS, float16): one at a time 62.5 s, batches of 8 38.3 s (16: 39.7 s); 80 outputs identical,
# 3 differing in notation or by a trailing word.
BATCH_SIZE = 8
CHECK_KANA_MIN = 0.3     # Japanese: kana-reading similarity
CHECK_LATIN_MIN = 0.5    # romanised similarity (all languages)
REPEAT = re.compile(r"(.{2,8}?)\1{4,}")
KANJI_DIGITS = str.maketrans("〇一二三四五六七八九", "0123456789")
KANA = re.compile(r"[぀-ヿ]")
HAN = re.compile(r"[一-鿿]")
HANGUL = re.compile(r"[가-힯]")
BACKCHANNEL = {
    # ja
    "うん", "うんうん", "はい", "はいはい", "ええ", "ああ", "あ", "えっ", "え", "おお", "へえ", "なるほど",
    "なるほどなるほど", "確かに", "そうそう", "そうですね", "そうです", "すいません", "すみません",
    # en
    "yeah", "yes", "yep", "ok", "okay", "right", "uhhuh", "mhm", "mm", "hmm", "sure", "isee", "gotit",
    # zh
    "嗯", "对", "对对", "对对对", "好", "好的", "是", "是的", "哦", "啊", "行", "没问题",
}


# --- language-independent text measures --------------------------------------------------------

def norm(s: str) -> str:
    return re.sub(r"[\s。、，,．.！!？?「」『』…・ー〜\-'\"“”‘’:;：；()（）]", "", s).lower().translate(KANJI_DIGITS)


_KAKASI = None


def _kakasi():
    global _KAKASI
    if _KAKASI is None:
        import pykakasi
        _KAKASI = pykakasi.kakasi()
    return _KAKASI


def script_lang(text: str, hint: str | None = None) -> str:
    """Which romanisation to use: kana means Japanese; Han without kana follows the hint
    (Japanese kanji-only text vs Chinese); Hangul is Korean; anything else is Latin."""
    if KANA.search(text):
        return "ja"
    if HAN.search(text):
        return "ja" if hint == "ja" else "zh"
    if HANGUL.search(text):
        return "ko"
    return "latin"


def romanise(text: str, hint: str | None = None) -> str:
    """Lower-case Latin letters only: Hepburn for Japanese, pinyin for Chinese, as-is otherwise.
    Makes lengths and similarities comparable across languages and scripts."""
    t = norm(text)
    kind = script_lang(t, hint)
    if kind == "ja":
        s = "".join(x["hepburn"] for x in _kakasi().convert(t))
    elif kind == "zh":
        from pypinyin import lazy_pinyin
        s = "".join(lazy_pinyin(t))
    else:
        s = t  # Latin (Hangul has no romaniser here; it drops out, which only weakens checks)
    return re.sub(r"[^a-z]", "", s)


def kana(text: str) -> str:
    return "".join(x["hira"] for x in _kakasi().convert(norm(text)))


def nletters(text: str, lang: str | None = None) -> int:
    return len(romanise(text, lang))


def _ratio(a: str, b: str) -> float:
    return difflib.SequenceMatcher(None, a, b).ratio() if (a or b) else 1.0


def looks_invented(text: str, check: str, lang: str) -> tuple[bool, float]:
    """True when the non-inventing checker shares almost nothing with the recogniser's text."""
    if norm(text) in BACKCHANNEL:
        return False, 1.0
    r = _ratio(romanise(text, lang), romanise(check, lang))
    if lang == "ja":  # kana readings catch kanji/kana notation; romaji catches English-letter answers
        k = _ratio(kana(text), kana(check))
        return (k < CHECK_KANA_MIN and r < CHECK_LATIN_MIN), round(max(k, r), 2)
    return r < CHECK_LATIN_MIN, round(r, 2)


def level_dbfs(seg: np.ndarray) -> float:
    frame = SR // 10
    n = len(seg) // frame
    if n == 0:
        return float(20 * np.log10(np.sqrt((seg ** 2).mean()) + 1e-9))
    rms = np.sqrt((seg[: n * frame].reshape(n, frame) ** 2).mean(axis=1))
    return float(np.percentile(20 * np.log10(rms + 1e-9), 90))


def load_audio(path: str) -> np.ndarray:
    audio, sr = sf.read(path, dtype="float32")
    if audio.ndim > 1:
        audio = audio.mean(axis=1)
    if sr != SR:
        import librosa
        audio = librosa.resample(audio, orig_sr=sr, target_sr=SR)
    return audio


# --- models: decode(clip[, lang]) -> text; clips already carry context and padding --------------

DTYPES = {"float32": torch.float32, "bfloat16": torch.bfloat16, "float16": torch.float16}
# Cohere and Granite are published in 16 bit; loading them as float32 doubled their memory
# (about 10 GB together) and, on a 16 GB Mac, swapping made decoding 4-5x slower.  Measured on
# 60 pieces spread over a 47-minute meeting (Apple MPS), against float32:
#   float16:  Cohere identical 60/60, Granite 59/60 (romanised CER 0.17 %), 7.2x real time
#   bfloat16: Cohere identical 54/60 (CER 0.30 %), Granite 52/60, 1.8x real time
#   float32:  1.1x real time
# CPU has no fast float16, so it stays float32 there.
DEFAULT_DTYPE = "float16" if DEVICE in ("mps", "cuda") else "float32"


class Cohere:
    model = COHERE_REPO

    def __init__(self, dtype=torch.float32):
        from transformers import AutoProcessor, CohereAsrForConditionalGeneration
        self.proc = AutoProcessor.from_pretrained(COHERE_REPO)
        self.m = CohereAsrForConditionalGeneration.from_pretrained(COHERE_REPO, dtype=dtype).to(DEVICE).eval()

    def decode(self, clip: np.ndarray, lang: str) -> str:
        inp = self.proc(clip, sampling_rate=SR, return_tensors="pt", language=lang)
        inp.to(self.m.device, dtype=self.m.dtype)
        with torch.inference_mode():
            ids = self.m.generate(**inp, max_new_tokens=256)
        out = self.proc.decode(ids, skip_special_tokens=True)
        return (out[0] if isinstance(out, (list, tuple)) else out or "").strip()

    def decode_batch(self, clips: list[np.ndarray], lang: str) -> list[str]:
        """Several clips in one language at once; padded, so pass clips of similar length."""
        inp = self.proc(clips, sampling_rate=SR, return_tensors="pt", language=lang)
        inp.to(self.m.device, dtype=self.m.dtype)
        with torch.inference_mode():
            ids = self.m.generate(**inp, max_new_tokens=256)
        return [text.strip() for text in self.proc.batch_decode(ids, skip_special_tokens=True)]


class Reazon:
    """Japanese-only fallback (no gated download).  Ignores the language argument."""
    model = REAZON_REPO

    def __init__(self):
        import sherpa_onnx
        from huggingface_hub import snapshot_download
        d = snapshot_download(REAZON_REPO, allow_patterns=["*.onnx", "tokens.txt"], ignore_patterns=["*.int8.onnx"])
        self.rec = sherpa_onnx.OfflineRecognizer.from_transducer(
            encoder=f"{d}/encoder-epoch-99-avg-1.onnx", decoder=f"{d}/decoder-epoch-99-avg-1.onnx",
            joiner=f"{d}/joiner-epoch-99-avg-1.onnx", tokens=f"{d}/tokens.txt",
            num_threads=6, sample_rate=SR, feature_dim=80, decoding_method="greedy_search")

    def decode(self, clip: np.ndarray, lang: str = "ja") -> str:
        s = self.rec.create_stream()
        s.accept_waveform(SR, clip)
        self.rec.decode_stream(s)
        return s.result.text.strip()


class Granite:
    model = GRANITE_REPO

    def __init__(self, dtype=torch.float32):
        from transformers import AutoModelForCTC, AutoProcessor
        self.proc = AutoProcessor.from_pretrained(GRANITE_REPO)
        self.m = AutoModelForCTC.from_pretrained(GRANITE_REPO, dtype=dtype).to(DEVICE).eval()

    def decode(self, clip: np.ndarray) -> str:
        inp = self.proc([clip], sampling_rate=SR, device=self.m.device)
        inp.to(self.m.device, dtype=self.m.dtype)
        with torch.inference_mode():
            return self.proc.batch_decode(self.m.generate(**inp), skip_special_tokens=True)[0].strip()


class SenseVoice:
    """Language ID + rough non-autoregressive transcript (zh/en/ja/ko/yue), via sherpa-onnx."""
    model = SENSEVOICE_REPO

    def __init__(self):
        import sherpa_onnx
        from huggingface_hub import snapshot_download
        d = snapshot_download(SENSEVOICE_REPO, allow_patterns=["model.onnx", "tokens.txt"])
        self.rec = sherpa_onnx.OfflineRecognizer.from_sense_voice(
            model=f"{d}/model.onnx", tokens=f"{d}/tokens.txt", num_threads=6, use_itn=False, language="auto")

    def run(self, clip: np.ndarray) -> tuple[str, str | None]:
        s = self.rec.create_stream()
        s.accept_waveform(SR, clip)
        self.rec.decode_stream(s)
        lang = (s.result.lang or "").strip("<|>")
        return s.result.text.strip(), SENSEVOICE_TO_COHERE.get(lang)


# --- segmentation ------------------------------------------------------------------------------

def no_speakers(audio: np.ndarray) -> np.ndarray:
    return np.zeros((int(len(audio) / SR * DIAR_FR) + 1, 1), np.float32)


def diarize_pyannote(audio: np.ndarray, num_speakers: int | None = None,
                     min_speakers: int | None = None) -> tuple[np.ndarray, list]:
    """Per-speaker activity (T, K) at DIAR_FR frames/s from pyannote community-1 (local), and
    each speaker's voice embedding (pyannote's centroid, same order as the columns)."""
    from pyannote.audio import Pipeline
    pipe = Pipeline.from_pretrained(DIAR_REPO)
    pipe.to(torch.device(DEVICE))
    kw = {"num_speakers": num_speakers} if num_speakers else ({"min_speakers": min_speakers} if min_speakers else {})
    out = pipe({"waveform": torch.from_numpy(audio)[None], "sample_rate": SR}, **kw)
    ann = out.speaker_diarization
    labels = sorted(ann.labels())
    act = np.zeros((int(len(audio) / SR * DIAR_FR) + 1, max(len(labels), 1)), np.float32)
    for turn, _, spk in ann.itertracks(yield_label=True):
        act[int(turn.start * DIAR_FR): int(turn.end * DIAR_FR), labels.index(spk)] = 1
    emb = getattr(out, "speaker_embeddings", None)
    embeddings = [None] * len(labels)
    if emb is not None and len(emb) == len(labels):
        embeddings = [None if not np.all(np.isfinite(e)) else [round(float(v), 5) for v in e] for e in emb]
    return act, embeddings


def diarize_nemotron(audio: np.ndarray) -> tuple[np.ndarray, int]:
    """Per-speaker activity (T, K) at DIAR_FR frames/s from NVIDIA Nemotron 3 Diarization (local,
    streaming, at most NEMOTRON_SPEAKERS speakers), and how many of its channels carry speech."""
    from transformers import AutoModelForAudioFrameClassification, AutoProcessor
    proc = AutoProcessor.from_pretrained(NEMOTRON_REPO)
    proc.streaming_modes = {**proc.streaming_modes, "long_context": NEMOTRON_MODE}
    proc.set_streaming_mode("long_context")
    model = AutoModelForAudioFrameClassification.from_pretrained(NEMOTRON_REPO, dtype=torch.float32).to(DEVICE).eval()

    def chunks():
        first = proc.num_samples_first_audio_chunk
        if len(audio) <= first:
            yield proc(audio, sampling_rate=SR, is_streaming=True, is_first_audio_chunk=True, is_last_audio_chunk=True)
            return
        yield proc(audio[:first], sampling_rate=SR, is_streaming=True, is_first_audio_chunk=True)
        mel = proc.num_mel_frames_per_step
        start = proc.audio_chunk_start(mel)
        while start + proc.num_samples_per_audio_chunk <= len(audio):
            yield proc(audio[start:start + proc.num_samples_per_audio_chunk], sampling_rate=SR,
                       is_streaming=True, is_first_audio_chunk=False)
            mel += proc.num_mel_frames_per_step
            start = proc.audio_chunk_start(mel)
        yield proc(audio[start:], sampling_rate=SR, is_streaming=True, is_first_audio_chunk=False,
                   is_last_audio_chunk=True)

    cache, logits = None, []
    with torch.inference_mode():
        for inp in chunks():
            out = model(**inp.to(model.device, dtype=model.dtype), speaker_cache=cache)
            logits.append(out.logits.float().cpu())
            cache = out.speaker_cache
    del model
    release_memory()
    prob = torch.cat(logits, dim=1).sigmoid()[0].numpy()
    fr = prob.shape[0] / (len(audio) / SR)
    speech = prob > 0.5
    keep = [k for k in range(prob.shape[1]) if speech[:, k].sum() / fr >= NEMOTRON_MIN_S]
    if not keep:
        return no_speakers(audio), 0
    n = int(len(audio) / SR * DIAR_FR) + 1
    idx = np.minimum((np.arange(n) / DIAR_FR * fr).astype(int), prob.shape[0] - 1)
    return speech[idx][:, keep].astype(np.float32), len(keep)


def voice_embeddings(audio: np.ndarray, act: np.ndarray) -> list:
    """One voice embedding per activity column: the mean of pyannote's WeSpeaker embeddings over
    up to EMB_RUNS of the column's single-speaker runs, spread over the track."""
    from pyannote.audio import Inference, Model
    inf = Inference(Model.from_pretrained(DIAR_REPO, subfolder="embedding"), window="whole")
    inf.to(torch.device(DEVICE))
    solo = act.sum(axis=1) == 1
    out = []
    for k in range(act.shape[1]):
        runs, s0 = [], None
        for i, x in enumerate(np.append(act[:, k].astype(bool) & solo, False)):
            if x and s0 is None:
                s0 = i
            elif not x and s0 is not None:
                if (i - s0) / DIAR_FR >= EMB_MIN_RUN_S:
                    runs.append((s0 / DIAR_FR, min(i / DIAR_FR, s0 / DIAR_FR + EMB_MAX_RUN_S)))
                s0 = None
        if len(runs) > EMB_RUNS:
            runs = [runs[j] for j in np.linspace(0, len(runs) - 1, EMB_RUNS).astype(int)]
        vecs = []
        for a, b in runs:
            v = np.asarray(inf({"waveform": torch.from_numpy(audio[int(a * SR):int(b * SR)])[None], "sample_rate": SR}))
            if np.all(np.isfinite(v)) and np.linalg.norm(v) > 0:
                vecs.append(v / np.linalg.norm(v))
        if vecs:
            c = np.mean(vecs, axis=0)
            out.append([round(float(x), 5) for x in c / np.linalg.norm(c)])
        else:
            out.append(None)
    return out


def diarize(audio: np.ndarray, diarizer: str, num_speakers: int | None = None,
            min_speakers: int | None = None) -> tuple[np.ndarray, list, str]:
    """(activity, voice embeddings, the model used).  Nemotron unless the track may hold more
    people than it can tell apart; it takes no speaker count."""
    if diarizer == "nemotron":
        expected = num_speakers or min_speakers or 0
        if expected > NEMOTRON_SPEAKERS:
            print(f"diarization: {expected} expected speakers exceed Nemotron's {NEMOTRON_SPEAKERS}; using pyannote",
                  flush=True)
        else:
            act, used = diarize_nemotron(audio)
            if used < NEMOTRON_SPEAKERS:
                return act, voice_embeddings(audio, act) if used else [None], NEMOTRON_REPO
            print(f"diarization: Nemotron used all {NEMOTRON_SPEAKERS} speakers, so there may be more; "
                  f"using pyannote", flush=True)
    act, embeddings = diarize_pyannote(audio, num_speakers, min_speakers)
    return act, embeddings, DIAR_REPO


def diarize_kept(audio: np.ndarray, kept: list, diarizer: str,
                 min_speakers: int | None) -> tuple[np.ndarray, list, str]:
    """Diarize only the kept segments, stitched with short silences, and map the activity back
    onto the track's timeline (the mic track: quiet remote sound elsewhere became 'speakers')."""
    gap = np.zeros(int(STITCH_GAP_S * SR), np.float32)
    parts, where, t = [], [], 0
    for _si, a, b in kept:
        x = audio[int(a * SR):int(b * SR)]
        parts += [x, gap]
        where.append((a, t, len(x)))
        t += len(x) + len(gap)
    if not parts:
        return no_speakers(audio), [None], None
    small, embeddings, used = diarize(np.concatenate(parts).astype(np.float32), diarizer, min_speakers=min_speakers)
    act = np.zeros((int(len(audio) / SR * DIAR_FR) + 1, small.shape[1]), np.float32)
    for a, s0, n in where:
        f0, g0, nf = int(a * DIAR_FR), int(s0 / SR * DIAR_FR), int(n / SR * DIAR_FR)
        nf = min(nf, len(act) - f0, len(small) - g0)
        if nf > 0:
            act[f0:f0 + nf] = small[g0:g0 + nf]
    return act, embeddings, used


def remote_spans(path: str) -> list[tuple[float, float]]:
    """Where the remote side speaks: the timestamps of the participants transcript's chunks and
    discarded clips, padded and merged."""
    d = json.load(open(path, encoding="utf-8"))
    raw = sorted((c["timestamp"][0] - REMOTE_PAD_S, c["timestamp"][1] + REMOTE_PAD_S)
                 for c in d.get("chunks", []) + d.get("discarded", []))
    spans: list[list[float]] = []
    for a, b in raw:
        if spans and a <= spans[-1][1]:
            spans[-1][1] = max(spans[-1][1], b)
        else:
            spans.append([a, b])
    return [(a, b) for a, b in spans]


def overlap_share(a: float, b: float, spans: list[tuple[float, float]]) -> float:
    if b <= a:
        return 0.0
    return sum(max(0.0, min(b, e) - max(a, s)) for s, e in spans) / (b - a)


def release_memory() -> None:
    """Return memory of models that are no longer referenced.  On a 16 GB Mac the whole
    pipeline held 14 GB and swapping made decoding 4-5x slower."""
    import gc
    gc.collect()
    if DEVICE == "mps":
        torch.mps.empty_cache()
    elif DEVICE == "cuda":
        torch.cuda.empty_cache()


def quietest(audio: np.ndarray, t0: float, t1: float) -> float:
    """Centre of the quietest 50 ms frame in [t0, t1]."""
    x = audio[max(0, int(t0 * SR)): int(t1 * SR)]
    f = int(0.05 * SR)
    if len(x) <= f:
        return (t0 + t1) / 2
    rms = [np.sqrt(np.mean(x[i:i + f] ** 2)) for i in range(0, len(x) - f, f // 2)]
    return max(t0, 0) + (int(np.argmin(rms)) * (f // 2) + f // 2) / SR


def split_by_speaker(audio, act, a: float, b: float) -> list[dict]:
    """Pieces of [a, b] with one diarization speaker each (or one piece if no change)."""
    if act is None:
        return [{"start": a, "end": b, "label": None}]
    p = act[int(a * DIAR_FR): int(b * DIAR_FR)]
    lab = [int(np.argmax(r)) if r.max() > 0.5 else None for r in p]
    known = [j for j, x in enumerate(lab) if x is not None]
    if not known:
        return [{"start": a, "end": b, "label": None}]
    k = 0
    for j in range(len(lab)):  # frames without a speaker take the nearest labelled frame
        while k + 1 < len(known) and abs(known[k + 1] - j) <= abs(known[k] - j):
            k += 1
        if lab[j] is None:
            lab[j] = lab[known[k]]
    runs: list[list] = []
    for x in lab:
        if runs and runs[-1][0] == x:
            runs[-1][1] += 1
        else:
            runs.append([x, 1])
    merged: list[list] = []
    for x, n in runs:
        if merged and (n < MIN_RUN_S * DIAR_FR or merged[-1][0] == x):
            merged[-1][1] += n
        else:
            merged.append([x, n])
    pieces, t = [], a
    for x, n in merged:
        pieces.append({"start": t, "end": t + n / DIAR_FR, "label": x})
        t += n / DIAR_FR
    pieces[-1]["end"] = b
    for p_, q in zip(pieces, pieces[1:]):
        c = quietest(audio, p_["end"] - CUT_SEARCH_S, p_["end"] + CUT_SEARCH_S)
        p_["end"] = q["start"] = min(max(c, p_["start"] + 0.05), q["end"] - 0.05)
    out: list[dict] = []
    for p_ in pieces:  # slivers decode to invented words: merge them into a neighbour
        if out and p_["end"] - p_["start"] < MIN_PIECE_S:
            out[-1]["end"] = p_["end"]
        elif out and out[-1]["end"] - out[-1]["start"] < MIN_PIECE_S:
            out[-1].update(end=p_["end"], label=p_["label"])
        else:
            out.append(dict(p_))
    return out


def make_clip(audio, a, b, ctx_left, ctx_right):
    pad = np.zeros(int(PAD_S * SR), np.float32)
    x = audio[max(0, int((a - (CONTEXT_S if ctx_left else 0)) * SR)): int((b + (CONTEXT_S if ctx_right else 0)) * SR)]
    return np.concatenate([pad, x, pad]).astype(np.float32)


def decode_piece(eng, audio, a, b, cl, cr, lang, stats, depth=0, text=None):
    """Decode [a, b] in `lang`; re-split when the output is too sparse for the audio length."""
    if text is None:
        text = eng.decode(make_clip(audio, a, b, cl, cr), lang)
    if depth < MAX_DEPTH and b - a >= MIN_SPLIT_S and nletters(text, lang) / (b - a) < LPS_MIN:
        text = resplit(eng, audio, a, b, cl, cr, lang, text, stats, depth)
    return text


def resplit(eng, audio, a, b, cl, cr, lang, text, stats, depth=0, accept_any=False):
    """Split [a, b] at its quietest middle point and decode the halves.  Keep the result only
    when it adds enough text (or `accept_any`, used to break repetition loops)."""
    dur = b - a
    cut = quietest(audio, a + 0.3 * dur, a + 0.7 * dur)
    stats["resplits"] += 1
    halves = [decode_piece(eng, audio, a, cut, cl, False, lang, stats, depth + 1),
              decode_piece(eng, audio, cut, b, False, cr, lang, stats, depth + 1)]
    joined = " ".join(h for h in halves if h)
    gain = nletters(joined, lang) - nletters(text, lang)
    if accept_any or gain >= max(MIN_GAIN_LETTERS, MIN_GAIN_RATIO * nletters(text, lang)):
        return joined
    return text


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("audio")
    ap.add_argument("--out", required=True)
    ap.add_argument("--engine", choices=["cohere", "reazon"], default="cohere")
    ap.add_argument("--diarize", action="store_true",
                    help="split segments at speaker changes (use on the participants track)")
    ap.add_argument("--diarizer", choices=["nemotron", "pyannote"], default="nemotron",
                    help="speaker diarization model (default nemotron; pyannote takes over above "
                         f"{NEMOTRON_SPEAKERS} speakers)")
    ap.add_argument("--num-speakers", type=int, default=None,
                    help="exact number of people on this track, only when it is certain (pyannote only; "
                         "with nemotron it only decides whether pyannote must take over)")
    ap.add_argument("--min-speakers", type=int, default=None,
                    help="at least this many people (e.g. the remote accounts seen in the video; an "
                         "account can carry several people); same use as --num-speakers")
    ap.add_argument("--remote", default=None,
                    help="participants transcript JSON; with --gate-dbfs, a quiet segment is dropped "
                         "only while the remote side speaks (keeps a quieter person in the user's room)")
    ap.add_argument("--language", default=None,
                    help="force one Cohere language code (skips language ID); needed for languages "
                         "SenseVoice cannot identify, e.g. fr, de, es")
    ap.add_argument("--languages", default=None,
                    help="languages automatic detection may choose (comma separated; default ja,en,zh,ko)")
    ap.add_argument("--gate-dbfs", type=float, default=None,
                    help="drop VAD segments quieter than this (p90 dBFS); about -58 on the user's mic track")
    ap.add_argument("--no-check", action="store_true", help="skip the cross-checks (re-split yardstick, noise)")
    ap.add_argument("--max-segment", type=float, default=25.0)
    ap.add_argument("--dtype", choices=sorted(DTYPES), default=DEFAULT_DTYPE,
                    help=f"precision of Cohere and Granite, both published in 16 bit (default here: {DEFAULT_DTYPE})")
    args = ap.parse_args()
    if args.languages is None:
        allowed = {"ja", "en", "zh", "ko"}
        fallback_language = "en"
    else:
        explicit_languages = [x.strip() for x in args.languages.split(",") if x.strip()]
        allowed = set(explicit_languages) & COHERE_LANGS
        fallback_language = explicit_languages[0] if explicit_languages else "en"
    if args.language and args.language not in COHERE_LANGS:
        ap.error(f"Cohere does not support language {args.language!r}")

    audio = load_audio(args.audio)
    t_start = time.time()
    spans = get_speech_timestamps(torch.from_numpy(audio), load_silero_vad(), sampling_rate=SR,
                                  min_silence_duration_ms=300, speech_pad_ms=150,
                                  max_speech_duration_s=args.max_segment)
    print(f"[{args.audio}] VAD: {len(spans)} segments", flush=True)

    stats = {"vad_segments": len(spans), "gated": 0, "kept_quiet": 0, "split_segments": 0, "pieces": 0,
             "two_language_tries": 0, "resplits": 0, "yardstick_resplits": 0, "repetition_redecoded": 0,
             "repetition_collapsed": 0, "discarded_unclear": 0, "empty": 0}
    remote = remote_spans(args.remote) if args.remote else None
    kept = []
    for si, sp in enumerate(spans):
        a, b = sp["start"] / SR, sp["end"] / SR
        quiet = args.gate_dbfs is not None and level_dbfs(audio[sp["start"]:sp["end"]]) < args.gate_dbfs
        if quiet and remote is not None:
            lvl = level_dbfs(audio[sp["start"]:sp["end"]])
            if lvl >= args.gate_dbfs - GATE_FLOOR_DB and overlap_share(a, b, remote) < REMOTE_OVERLAP:
                quiet = False  # quiet but not while the remote side speaks: someone in the room
                stats["kept_quiet"] += 1
        if quiet:
            stats["gated"] += 1
        else:
            kept.append((si, a, b))

    # SenseVoice tags whole segments on the CPU while pyannote runs on the GPU.  A segment that is
    # not split by speaker is one piece with the very same clip, so its tag is used as it is.
    sv = SenseVoice()
    with ThreadPoolExecutor(max_workers=1) as pool:
        tagging = pool.submit(lambda: {si: sv.run(make_clip(audio, a, b, True, True)) for si, a, b in kept})
        act, embeddings, diar_model = None, [], None
        if args.diarize:
            t0 = time.time()
            if args.gate_dbfs is not None:
                act, embeddings, diar_model = diarize_kept(audio, kept, args.diarizer, args.min_speakers)
            else:
                act, embeddings, diar_model = diarize(audio, args.diarizer, args.num_speakers, args.min_speakers)
            release_memory()
            stats["diarization_seconds"] = round(time.time() - t0, 1)
            print(f"diarization ({diar_model}): {act.shape[1]} speakers in {time.time() - t0:.0f}s"
                  f"{' (kept segments only)' if args.gate_dbfs is not None else ''}", flush=True)
        whole = tagging.result()

    # pass 1: pieces, and SenseVoice's language tag + rough text for each
    pieces = []
    for si, a, b in kept:
        ps = split_by_speaker(audio, act, a, b)
        stats["split_segments"] += len(ps) > 1
        for j, p in enumerate(ps):
            p.update(segment=si, cl=j == 0, cr=j == len(ps) - 1)
            if len(ps) == 1:
                p["sv_text"], p["sv_lang"] = whole[si]
            else:
                p["sv_text"], p["sv_lang"] = sv.run(make_clip(audio, p["start"], p["end"], p["cl"], p["cr"]))
            pieces.append(p)
    stats["pieces"] = len(pieces)
    del sv  # pass 2 uses only its stored text; free it before the recogniser loads
    release_memory()

    # language priors: per speaker label, then the whole track, from pieces long enough to trust
    by_label: dict = {}
    track = Counter()
    for p in pieces:
        if p["end"] - p["start"] >= LID_PRIOR_MIN_S and p["sv_lang"] in allowed:
            if p["label"] is not None:  # no label = no speaker found; it is not one person's voice
                by_label.setdefault(p["label"], Counter())[p["sv_lang"]] += p["end"] - p["start"]
            track[p["sv_lang"]] += p["end"] - p["start"]
    track_prior = args.language or (track.most_common(1)[0][0] if track else fallback_language)
    label_prior = {k: v.most_common(1)[0][0] for k, v in by_label.items()}
    langs_summary = {"track_prior": track_prior, "label_priors": {str(k): v for k, v in label_prior.items()},
                     "seconds_by_language": {k: round(v, 1) for k, v in track.items()}}
    print(f"languages: {langs_summary}", flush=True)

    def candidates(p) -> list[str]:
        """The languages to decode a piece in: its speaker's, and SenseVoice's tag when that differs."""
        if args.language or args.engine == "reazon":
            return [args.language or "ja"]
        prior = label_prior.get(p["label"], track_prior)
        if p["end"] - p["start"] >= LID_TRY_MIN_S and p["sv_lang"] in allowed and p["sv_lang"] != prior:
            return [prior, p["sv_lang"]]
        return [prior]

    # pass 2: decode
    dtype = DTYPES[args.dtype]
    eng = Cohere(dtype) if args.engine == "cohere" else Reazon()
    granite = None if args.no_check else Granite(dtype)
    if not args.language and args.engine == "cohere":
        # a label leaves the track's language only when that language really reads its speech
        for k, lang in sorted(label_prior.items()):
            if lang == track_prior:
                continue
            longest = sorted((p for p in pieces if p["label"] == k and p["sv_lang"] == lang
                              and p["end"] - p["start"] >= LID_PRIOR_MIN_S),
                             key=lambda p: p["start"] - p["end"])[:LID_LABEL_PIECES]
            ok = sum(_ratio(romanise(eng.decode(make_clip(audio, p["start"], p["end"], p["cl"], p["cr"]), lang), lang),
                            romanise(p["sv_text"], lang)) >= SWITCH_MIN_SCORE for p in longest)
            if ok * 2 <= len(longest):
                label_prior[k] = track_prior
                print(f"language: speaker {k} keeps {track_prior}; {lang} read only {ok} of its "
                      f"{len(longest)} longest pieces", flush=True)
        langs_summary["label_priors"] = {str(k): v for k, v in label_prior.items()}
    chunks, discarded = [], []
    t0 = time.time()
    # first decodes of pieces in one language, in batches of similar length; the rest (two-language
    # tries, re-splits) decode one at a time below
    first: dict[int, str] = {}
    if hasattr(eng, "decode_batch"):
        by_lang: dict[str, list[int]] = {}
        for n, p in enumerate(pieces):
            cands = candidates(p)
            if len(cands) == 1:
                by_lang.setdefault(cands[0], []).append(n)
        total = sum(len(idx) for idx in by_lang.values())
        for lang, idx in by_lang.items():
            idx.sort(key=lambda n: pieces[n]["end"] - pieces[n]["start"])
            for i in range(0, len(idx), BATCH_SIZE):
                group = idx[i:i + BATCH_SIZE]
                clips = [make_clip(audio, pieces[n]["start"], pieces[n]["end"], pieces[n]["cl"], pieces[n]["cr"])
                         for n in group]
                done = len(first)
                first.update(zip(group, eng.decode_batch(clips, lang)))
                if len(first) // 50 > done // 50 or len(first) == total:
                    print(f"  first decodes {len(first)}/{total} [{lang}]", flush=True)
    for n, p in enumerate(pieces):
        pa, pb, cl, cr = p["start"], p["end"], p["cl"], p["cr"]
        clip = make_clip(audio, pa, pb, cl, cr)
        flags = []
        cands = candidates(p)
        if len(cands) == 1:
            lang, text = cands[0], first.get(n)
        else:  # decode in both; keep the one closer to SenseVoice's language-neutral transcript
            stats["two_language_tries"] += 1
            prior, alt = cands
            tries = {L: eng.decode(clip, L) for L in cands}
            ref = romanise(p["sv_text"], p["sv_lang"])
            score = {L: _ratio(romanise(t, L), ref) for L, t in tries.items()}
            switch = score[alt] >= SWITCH_MIN_SCORE and score[alt] - score[prior] >= SWITCH_MIN_MARGIN
            lang = alt if switch else prior
            text = tries[lang]
            flags.append(f"language_choice:{'/'.join(f'{L}={score[L]:.2f}' for L in cands)}")
        text = decode_piece(eng, audio, pa, pb, cl, cr, lang, stats, text=text)

        check = None
        if not args.no_check:
            if lang in GRANITE_LANGS:
                check = granite.decode(clip)
            elif lang in SENSEVOICE_CHECK_LANGS:
                check = p["sv_text"]
            # no checker knows this language: skip the yardstick and the noise check
        if check is not None:
            if pb - pa >= MIN_SPLIT_S and nletters(text, lang) < YARDSTICK_RATIO * nletters(check, lang):
                # Cohere can stop after a sentence end with no speaker change; the checker
                # rarely drops speech, so its length is a cheap yardstick.
                stats["yardstick_resplits"] += 1
                before = text
                text = resplit(eng, audio, pa, pb, cl, cr, lang, text, stats)
                if text != before:
                    flags.append("yardstick_resplit")
        if REPEAT.search(re.sub(r"\s", "", text)):
            if pb - pa >= MIN_SPLIT_S:
                stats["repetition_redecoded"] += 1
                text = resplit(eng, audio, pa, pb, cl, cr, lang, text, stats, accept_any=True)
                flags.append("repetition_redecoded")
            if REPEAT.search(re.sub(r"\s", "", text)):
                stats["repetition_collapsed"] += 1
                collapsed = REPEAT.sub(r"\1", text)  # keep word spaces (English) where possible
                if REPEAT.search(re.sub(r"\s", "", collapsed)):
                    collapsed = REPEAT.sub(r"\1", re.sub(r"\s", "", collapsed))
                text = collapsed
                flags.append("repetition_collapsed")
        if not text:
            stats["empty"] += 1
            continue
        if check is not None and pb - pa < SHORT_CHECK_S:
            invented, sim = looks_invented(text, check, lang)
            if invented:
                stats["discarded_unclear"] += 1
                discarded.append({"timestamp": [round(pa, 2), round(pb, 2)], "raw_text": text, "check_text": check,
                                  "similarity": sim, "language": lang, "reason": "unclear_short"})
                continue
        chunks.append({"timestamp": [round(pa, 2), round(pb, 2)], "text": text, "language": lang,
                       "level": round(level_dbfs(audio[int(pa * SR):int(pb * SR)]), 1),
                       "segment": p["segment"], "speaker_label": p["label"], "flags": flags})
        if n % 50 == 0:
            print(f"  {n + 1}/{len(pieces)}  {pa:7.1f}s [{lang}] {text[:40]}", flush=True)
    stats["decode_seconds"] = round(time.time() - t0, 1)
    elapsed = time.time() - t_start
    print(f"done in {elapsed:.0f}s  {stats}", flush=True)
    speakers = {}
    if act is not None:
        for k in range(act.shape[1]):
            speakers[str(k)] = {"seconds": round(float(act[:, k].sum()) / DIAR_FR, 1),
                                "embedding": embeddings[k] if k < len(embeddings) else None}
    with open(args.out, "w", encoding="utf-8") as f:
        json.dump({"audio": args.audio, "engine": args.engine, "model": eng.model, "dtype": args.dtype,
                   "language_id": SENSEVOICE_REPO, "checker": None if args.no_check else [GRANITE_REPO, SENSEVOICE_REPO],
                   "diarization": diar_model,
                   "diarization_scope": None if not args.diarize else ("kept" if args.gate_dbfs is not None else "track"),
                   "speaker_count": {"num": args.num_speakers, "min": args.min_speakers},
                   "languages": langs_summary, "elapsed_seconds": round(elapsed, 1), "stats": stats,
                   "speakers": speakers, "chunks": chunks, "discarded": discarded}, f, ensure_ascii=False, indent=1)
    print(f"wrote {args.out}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
