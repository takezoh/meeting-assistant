"""Run the skill's two-track ASR and write the public v1 transcript."""
import json
from pathlib import Path
import subprocess
import sys

from protocol import StageError, absolute_path, invalid_request, run


ASR = Path(__file__).resolve().parents[1] / "scripts" / "transcribe.py"
TRACKS = (("remote", "asr_participants.json"), ("microphone", "asr_me.json"))
ENGINES = {"cohere", "reazon"}
DIARIZERS = {"nemotron", "pyannote"}
COHERE_LANGUAGES = {
    "en", "fr", "de", "it", "es", "pt", "el", "nl", "pl", "zh", "ja", "ko", "vi", "ar",
}
SENSEVOICE_LANGUAGES = {"ja", "en", "zh", "ko"}


def transcription_options(settings):
    if not isinstance(settings, dict):
        raise invalid_request("settings must be an object")
    for key in settings:
        if key not in ("engine", "diarizer", "languages"):
            raise invalid_request(f"unknown transcription setting {key!r}")
    engine = settings.get("engine")
    if engine is not None and engine not in ENGINES:
        raise invalid_request(f"unknown transcription engine {engine!r}")
    diarizer = settings.get("diarizer")
    if diarizer is not None and diarizer not in DIARIZERS:
        raise invalid_request(f"unknown diarizer {diarizer!r}")
    languages = settings.get("languages")
    if languages is not None:
        if (not isinstance(languages, list) or not languages
                or not all(isinstance(language, str) for language in languages)):
            raise invalid_request("languages must be a nonempty list of strings")
        if len(set(languages)) != len(languages):
            raise invalid_request("languages must be unique")
        if engine == "reazon":
            if languages != ["ja"]:
                raise invalid_request("Reazon is Japanese-only; languages must be [\"ja\"] or omitted")
        elif len(languages) == 1:
            if languages[0] not in COHERE_LANGUAGES:
                raise invalid_request(f"Cohere does not support language {languages[0]!r}")
        elif not set(languages) <= SENSEVOICE_LANGUAGES:
            raise invalid_request("multiple languages must use ja, en, zh or ko")
    options = []
    if engine is not None:
        options += ["--engine", engine]
    if diarizer is not None:
        options += ["--diarizer", diarizer]
    if languages is not None and engine != "reazon":
        if len(languages) == 1:
            options += ["--language", languages[0]]
        else:
            options += ["--languages", ",".join(languages)]
    return options


def write_json(path, data):
    path.write_text(json.dumps(data, ensure_ascii=False, allow_nan=False) + "\n", encoding="utf-8")


def normalize(tracks):
    speakers = {}
    segments = []
    languages = set()
    for source, data in tracks:
        def speaker(label):
            label_id = f"{source}:{'unknown' if label is None else label}"
            speakers.setdefault(label_id, {"id": label_id, "source": source})
            return label_id

        for label in (data.get("speakers") or {}):
            speaker(label)
        for chunk in data["chunks"]:
            start, end = (round(seconds * 1000) for seconds in chunk["timestamp"])
            text = chunk["text"]
            if not isinstance(text, str) or not 0 <= start <= end:
                raise ValueError("invalid ASR chunk")
            language = chunk.get("language")
            languages.add(language if isinstance(language, str) and language.strip() else None)
            segments.append({
                "start_ms": start, "end_ms": end, "source": source,
                "speaker": speaker(chunk.get("speaker_label")), "text": text,
            })
    segments.sort(key=lambda segment: segment["start_ms"])
    for index, segment in enumerate(segments, 1):
        segment["id"] = str(index)
    language = next(iter(languages)) if len(languages) == 1 else None
    return {"version": 1, "language": language, "speakers": list(speakers.values()), "segments": segments}


def transcribe(request):
    audio = request["audio"]
    paths = {item["role"]: absolute_path(item["path"]) for item in audio}
    if len(audio) != 2 or paths.keys() != {"remote", "microphone"}:
        raise invalid_request("expected one remote track and one microphone track")
    output = absolute_path(request["output_dir"])
    extra = transcription_options(request.get("settings", {}))

    remote = output / TRACKS[0][1]
    tracks = []
    for role, filename in TRACKS:
        target = output / filename
        options = [*extra, *(["--gate-dbfs", "-58", "--remote", remote] if role == "microphone" else [])]
        completed = subprocess.run(
            [sys.executable, ASR, paths[role], "--diarize", *options, "--out", target],
            stdin=subprocess.DEVNULL, stdout=sys.stderr,
        )
        if completed.returncode:
            raise StageError("transcription_failed", f"ASR for {role} exited with {completed.returncode}", True)
        try:
            data = json.loads(target.read_text(encoding="utf-8"))
            sidecar = {"chunks": data["chunks"], "speakers": data.get("speakers") or {}}
        except (KeyError, TypeError, ValueError) as error:
            raise StageError("transcription_failed", f"invalid ASR output for {role}: {error}", True) from error
        tracks.append((role, sidecar))

    try:
        # The microphone ASR also needs the remote track's discarded intervals. Strip
        # diagnostics and the WAV paths only after it runs, keeping what speaker assignment uses.
        for (_, filename), (_, sidecar) in zip(TRACKS, tracks):
            write_json(output / filename, sidecar)
        write_json(output / "transcript.json", normalize(tracks))
    except (KeyError, TypeError, ValueError, OverflowError) as error:
        raise StageError("transcription_failed", f"cannot normalize ASR output: {error}", True) from error
    return {"transcript": "transcript.json"}


if __name__ == "__main__":
    raise SystemExit(run("transcribe", transcribe))
