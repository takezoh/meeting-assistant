#!/usr/bin/env python3
"""Check probe.py, extract_audio.py and extract_frames.py with a real ffmpeg.

Makes a synthetic 130 s recording in a new temporary folder, runs the three
media scripts the runner runs, and checks their output. Uses only the standard
library, needs no model or network, and leaves no files behind.
"""
from __future__ import annotations

import argparse
import array
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import tempfile
import wave


ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / "skill/meeting-report/scripts"
RECORDING_NAME = "2026-01-02_11-00-00_会議.mp4"
APP = "GoogleMeet"
STARTED_AT = "2026-01-02T11:00:00Z"
PAGE_TITLE = "定例ミーティング"
DURATION_SEC = 130.0
DURATION_TOLERANCE_SEC = 1.0
FREQUENCY_TOLERANCE_HZ = 10.0
FRAME_SUBDIR = "minutes"
FRAME_COUNT = 3
TEMP_PREFIX = "verify media 会議 "


def find_program(folder: Path, name: str) -> Path | None:
    if sys.platform == "win32":
        candidates = (folder / f"{name}.exe", folder / name)
    else:
        candidates = (folder / name, folder / f"{name}.exe")
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return None


def resolve_programs(value: str) -> tuple[Path | None, Path | None, Path | None, str | None]:
    path = Path(value)
    if path.is_dir():
        missing = [name for name in ("ffmpeg", "ffprobe") if find_program(path, name) is None]
        if missing:
            names = " and ".join(missing)
            return None, None, None, f"{names} not found in the folder given by --ffmpeg"
        return path, find_program(path, "ffmpeg"), find_program(path, "ffprobe"), None
    if path.is_file():
        ffprobe = find_program(path.parent, "ffprobe")
        if ffprobe is None:
            return (
                None, None, None,
                "ffprobe was not found beside the ffmpeg program given by --ffmpeg",
            )
        return path.parent, path, ffprobe, None
    return None, None, None, "the path given by --ffmpeg does not exist or is not a file or folder"


def subprocess_env(folder: Path) -> dict[str, str]:
    env = dict(os.environ)
    path_key = next((key for key in env if key.upper() == "PATH"), "PATH")
    env[path_key] = str(folder) + os.pathsep + env.get(path_key, "")
    env["PYTHONUTF8"] = "1"
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    return env


def path_replacements(temp_dir: Path, ffmpeg_folder: Path | None = None) -> list[tuple[str, str]]:
    replacements: list[tuple[str, str]] = []
    paths = [(temp_dir, "<temp>"), (ROOT, "<repo>"), (Path.home(), "~")]
    if ffmpeg_folder is not None:
        paths.append((ffmpeg_folder, "<ffmpeg>"))
    for path, label in paths:
        for base in (str(path), str(path.resolve())):
            variants = (base, base.replace("\\", "\\\\"), base.replace("\\", "/"))
            for variant in variants:
                if variant and (variant, label) not in replacements:
                    replacements.append((variant, label))
    replacements.sort(key=lambda pair: len(pair[0]), reverse=True)
    return replacements


def clean_text(text: str, replacements: list[tuple[str, str]]) -> str:
    for old, new in replacements:
        text = text.replace(old, new)
    return text


def last_lines(text: str, count: int = 5) -> list[str]:
    lines = [line for line in text.splitlines() if line.strip()]
    return lines[-count:]


def run_program(args: list, env: dict[str, str]) -> tuple[int | None, str, str]:
    try:
        result = subprocess.run(
            [str(arg) for arg in args],
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
        )
    except OSError as error:
        return None, "", str(error)
    return result.returncode, result.stdout, result.stderr


def record(results: list[bool], passed: bool, message: str) -> None:
    results.append(passed)
    print(("ok      " if passed else "FAILED  ") + message)


def describe_failure(label: str, code: int | None) -> str:
    if code is None:
        return f"{label}: could not start"
    return f"{label}: exited with code {code}"


def show_stderr(stderr: str, replacements: list[tuple[str, str]]) -> None:
    for line in last_lines(clean_text(stderr, replacements)):
        print("    " + line)


def finish(results: list[bool]) -> int:
    failed = sum(1 for passed in results if not passed)
    if failed:
        print(f"FAILED: {failed} of {len(results)} checks failed")
        return 1
    print(f"all checks passed ({len(results)})")
    return 0


def make_recording(
    ffmpeg: Path,
    recording: Path,
    env: dict[str, str],
    replacements: list[tuple[str, str]],
    results: list[bool],
) -> bool:
    command = [
        ffmpeg,
        "-hide_banner", "-loglevel", "error", "-y",
        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
        "-f", "lavfi", "-i", "testsrc=size=320x180:rate=5",
        "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000",
        "-map", "0:a", "-map", "1:v", "-map", "2:a",
        "-t", str(int(DURATION_SEC)),
        "-c:a", "aac",
        "-c:v", "mpeg4",
        "-pix_fmt", "yuv420p",
        "-movflags", "use_metadata_tags",
        "-metadata", f"com.meeting-assistant.app={APP}",
        "-metadata", f"com.meeting-assistant.started_at={STARTED_AT}",
        "-metadata", f"com.meeting-assistant.meeting.page_title={PAGE_TITLE}",
        str(recording),
    ]
    code, _, stderr = run_program(command, env)
    if code != 0:
        record(results, False, describe_failure("ffmpeg synthetic recording", code))
        show_stderr(stderr, replacements)
        return False
    if not recording.is_file():
        record(results, False, f"recording made: {RECORDING_NAME} missing after ffmpeg succeeded")
        return False
    record(results, True, f"recording made: {RECORDING_NAME}")
    return True


def file_fingerprint(path: Path) -> tuple[str, int, int]:
    stat = path.stat()
    data = path.read_bytes()
    return hashlib.sha256(data).hexdigest(), stat.st_size, stat.st_mtime_ns


def read_wav(path: Path) -> dict:
    with wave.open(str(path), "rb") as file:
        channels = file.getnchannels()
        sample_width = file.getsampwidth()
        rate = file.getframerate()
        frames = file.getnframes()
        data = file.readframes(frames)
    return {
        "channels": channels,
        "sample_width": sample_width,
        "rate": rate,
        "duration": frames / rate if rate else 0.0,
        "data": data,
    }


def pcm16_samples(data: bytes) -> array.array:
    samples = array.array("h")
    samples.frombytes(data)
    if sys.byteorder == "big":
        samples.byteswap()
    return samples


def count_zero_crossings(samples) -> int:
    if len(samples) < 2:
        return 0
    crossings = 0
    previous = samples[0]
    for sample in samples[1:]:
        if (previous < 0) != (sample < 0):
            crossings += 1
        previous = sample
    return crossings


def sine_frequency(samples, sample_rate: int) -> float:
    if len(samples) < 2 or sample_rate <= 0:
        return 0.0
    duration = len(samples) / sample_rate
    return count_zero_crossings(samples) / (2.0 * duration)


def check_wav(
    path: Path,
    name: str,
    expected_hz: float,
    replacements: list[tuple[str, str]],
    results: list[bool],
) -> None:
    try:
        info = read_wav(path)
    except (OSError, EOFError, wave.Error) as error:
        record(results, False, f"{name} format: could not read ({clean_text(str(error), replacements)})")
        return
    duration = info["duration"]
    detail = (
        f"{info['rate']} Hz, {info['channels']} channel(s), "
        f"{info['sample_width'] * 8} bit, {duration:.2f} s"
    )
    format_ok = (
        info["rate"] == 16000
        and info["channels"] == 1
        and info["sample_width"] == 2
        and abs(duration - DURATION_SEC) <= DURATION_TOLERANCE_SEC
    )
    if format_ok:
        record(results, True, f"{name} format: {detail}")
    else:
        record(
            results,
            False,
            f"{name} format: found {detail}; "
            "expected 16000 Hz, 1 channel, 16 bit, about 130 s",
        )
    if info["sample_width"] != 2 or info["rate"] <= 0 or info["channels"] <= 0:
        return
    raw = info["data"][: len(info["data"]) // 2 * 2]
    samples = pcm16_samples(raw)[:: info["channels"]]
    frequency = sine_frequency(samples, info["rate"])
    if abs(frequency - expected_hz) <= FREQUENCY_TOLERANCE_HZ:
        record(
            results,
            True,
            f"{name} pitch: {frequency:.1f} Hz (expected {expected_hz:.0f} Hz)",
        )
    else:
        record(
            results,
            False,
            f"{name} pitch: found {frequency:.1f} Hz, expected {expected_hz:.0f} Hz",
        )


def run_probe(
    recording: Path,
    env: dict[str, str],
    replacements: list[tuple[str, str]],
    results: list[bool],
) -> dict | None:
    command = [sys.executable, "-E", "-s"]
    if sys.platform == "win32":
        command += ["-X", "utf8"]
    command += [str(SCRIPTS / "probe.py"), str(recording)]
    code, stdout, stderr = run_program(command, env)
    if code != 0:
        record(results, False, describe_failure("probe.py", code))
        show_stderr(stderr, replacements)
        return None
    try:
        probe = json.loads(stdout)
    except json.JSONDecodeError as error:
        record(results, False, f"probe.py output: invalid JSON ({error})")
        show_stderr(stderr, replacements)
        return None
    if not isinstance(probe, dict):
        record(results, False, f"probe.py output: expected a JSON object, found {type(probe).__name__}")
        return None
    record(results, True, "probe.py: valid JSON")
    return probe


def check_probe(probe: dict, results: list[bool]) -> dict[str, int]:
    assistant = probe.get("meeting_assistant")
    if not isinstance(assistant, dict):
        assistant = {}
    for field, expected in (
        ("app", APP),
        ("started_at", STARTED_AT),
        ("page_title", PAGE_TITLE),
    ):
        found = assistant.get(field)
        if found == expected:
            record(results, True, f"{field}: {found!r}")
        else:
            record(results, False, f"{field}: expected {expected!r}, found {found!r}")

    tracks = probe.get("audio_tracks")
    if not isinstance(tracks, list):
        tracks = []
    roles = []
    indices: dict[str, int] = {}
    for track in tracks:
        if not isinstance(track, dict):
            continue
        role = track.get("role")
        roles.append(role)
        index = track.get("ffmpeg_index")
        if role in ("participants", "me") and isinstance(index, str) and ":" in index:
            number = index.rsplit(":", 1)[1]
            if number.isdigit():
                indices[role] = int(number)
    if set(indices) == {"participants", "me"}:
        record(
            results,
            True,
            f"roles: participants index {indices['participants']}, me index {indices['me']}",
        )
    else:
        record(results, False, f"roles: expected participants and me with stream numbers, found {roles}")
        indices = {}

    duration = probe.get("duration_sec")
    duration_ok = (
        isinstance(duration, (int, float))
        and not isinstance(duration, bool)
        and abs(duration - DURATION_SEC) <= DURATION_TOLERANCE_SEC
    )
    if duration_ok:
        record(results, True, f"duration: {duration:.2f} s (expected about 130 s)")
    else:
        record(results, False, f"duration: expected about 130 s, found {duration!r}")
    return indices


def run_extract_audio(
    recording: Path,
    workspace: Path,
    indices: dict[str, int],
    env: dict[str, str],
    replacements: list[tuple[str, str]],
    results: list[bool],
) -> None:
    command = [
        sys.executable,
        str(SCRIPTS / "extract_audio.py"),
        str(recording),
        "--workspace", str(workspace),
        "--participants-index", str(indices["participants"]),
        "--me-index", str(indices["me"]),
    ]
    code, _, stderr = run_program(command, env)
    if code != 0:
        record(results, False, describe_failure("extract_audio.py", code))
        show_stderr(stderr, replacements)
        return
    record(results, True, "extract_audio.py: exited with code 0")
    check_wav(workspace / "participants.wav", "participants.wav", 440.0, replacements, results)
    check_wav(workspace / "me.wav", "me.wav", 880.0, replacements, results)


def check_frame(path: Path, label: str, replacements: list[tuple[str, str]], results: list[bool]) -> None:
    if not path.is_file():
        record(results, False, f"{label}: missing")
        return
    try:
        with path.open("rb") as file:
            header = file.read(2)
    except OSError as error:
        record(results, False, f"{label}: could not read ({clean_text(str(error), replacements)})")
        return
    if header == b"\xff\xd8":
        record(results, True, f"{label}: exists, starts with JPEG marker ff d8")
    else:
        found = header.hex() if header else "(empty)"
        record(results, False, f"{label}: found bytes {found}, expected JPEG marker ff d8")


def run_extract_frames(
    recording: Path,
    workspace: Path,
    env: dict[str, str],
    replacements: list[tuple[str, str]],
    results: list[bool],
) -> None:
    command = [
        sys.executable,
        str(SCRIPTS / "extract_frames.py"),
        str(recording),
        "--workspace", str(workspace),
        "--every", "60",
        "--subdir", FRAME_SUBDIR,
    ]
    code, _, stderr = run_program(command, env)
    if code != 0:
        record(results, False, describe_failure("extract_frames.py", code))
        show_stderr(stderr, replacements)
    else:
        record(results, True, "extract_frames.py: exited with code 0")
    for number in range(1, FRAME_COUNT + 1):
        name = f"frame_{number:04d}.jpg"
        check_frame(
            workspace / FRAME_SUBDIR / name,
            f"{FRAME_SUBDIR}/{name}",
            replacements,
            results,
        )


def check_unchanged(
    recording: Path,
    before: tuple[str, int, int],
    replacements: list[tuple[str, str]],
    results: list[bool],
) -> None:
    try:
        after = file_fingerprint(recording)
    except OSError as error:
        record(
            results,
            False,
            f"recording sha256: could not read after checks ({clean_text(str(error), replacements)})",
        )
        return
    before_hash, before_size, before_mtime = before
    after_hash, after_size, after_mtime = after
    if after_hash == before_hash:
        record(results, True, f"recording sha256 unchanged: {after_hash}")
    else:
        record(results, False, f"recording sha256 changed: before {before_hash}, after {after_hash}")
    if after_size == before_size:
        record(results, True, f"recording size unchanged: {after_size} bytes")
    else:
        record(results, False, f"recording size changed: before {before_size}, after {after_size} bytes")
    if after_mtime == before_mtime:
        record(results, True, f"recording mtime unchanged: {after_mtime} ns")
    else:
        record(results, False, f"recording mtime changed: before {before_mtime}, after {after_mtime} ns")


def run_checks(
    folder: Path,
    ffmpeg: Path,
    temp_dir: Path,
    replacements: list[tuple[str, str]],
) -> int:
    results: list[bool] = []
    env = subprocess_env(folder)

    version_code, version_out, version_err = run_program([ffmpeg, "-version"], env)
    if version_code != 0:
        record(results, False, describe_failure("ffmpeg -version", version_code))
        show_stderr(version_err, replacements)
        return finish(results)
    version_line = next((line.strip() for line in version_out.splitlines() if line.strip()), "")
    if not version_line:
        record(results, False, "ffmpeg -version: no version line")
        return finish(results)
    print(version_line)
    print(f"system: {platform.system()} {platform.release()} ({platform.machine()})")
    print(f"python: {platform.python_version()}")

    recording = temp_dir / RECORDING_NAME
    if not make_recording(ffmpeg, recording, env, replacements, results):
        return finish(results)
    try:
        before = file_fingerprint(recording)
    except OSError as error:
        record(
            results,
            False,
            f"recording fingerprint: could not read ({clean_text(str(error), replacements)})",
        )
        return finish(results)
    workspace = temp_dir / "workspace"

    probe = run_probe(recording, env, replacements, results)
    if probe is not None:
        indices = check_probe(probe, results)
        if "participants" in indices and "me" in indices:
            run_extract_audio(recording, workspace, indices, env, replacements, results)
    run_extract_frames(recording, workspace, env, replacements, results)
    check_unchanged(recording, before, replacements, results)
    return finish(results)


def main() -> int:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--ffmpeg",
        required=True,
        help="folder that holds ffmpeg and ffprobe, or the path of the ffmpeg program",
    )
    args = parser.parse_args()

    folder, ffmpeg, ffprobe, error = resolve_programs(args.ffmpeg)
    if error or folder is None or ffmpeg is None or ffprobe is None:
        print(f"ERROR: {error}", file=sys.stderr)
        return 2
    with tempfile.TemporaryDirectory(prefix=TEMP_PREFIX) as temp:
        temp_dir = Path(temp)
        replacements = path_replacements(temp_dir, folder)
        return run_checks(folder, ffmpeg, temp_dir, replacements)


if __name__ == "__main__":
    raise SystemExit(main())
