#!/usr/bin/env python3
"""Set up the meeting-report skill's Python environment on macOS, Linux and Windows.

Runs with Python 3.12 or later and uses only the standard library. Progress and
errors go to stderr with the [setup] prefix. Prints the venv's python as the last
line of stdout.

With --check it only probes local state and changes nothing: no venv creation,
pip repair, telemetry setting, config file, download or model access. The last
line of stdout stays empty in that mode.

With --venv-python <path> it uses that existing interpreter instead of the
default cache venv. It never replaces a configured venv; a missing one is an
error with a repair instruction.
"""
from __future__ import annotations

import json
import os
from pathlib import Path
import shutil
import subprocess
import sys


# Windows searches the current directory before PATH for bare program names
# unless this variable is set. Set it at start so our child processes inherit it too.
if os.name == "nt":
    os.environ["NoDefaultCurrentDirectoryInExePath"] = "1"


REQUIRED = (
    ("torch", "torch"),
    ("torchaudio", "torchaudio"),
    ("transformers", "transformers"),
    ("accelerate", "accelerate"),
    ("librosa", "librosa"),
    ("soundfile", "soundfile"),
    ("numpy", "numpy"),
    ("pillow", "PIL"),
    ("silero-vad", "silero_vad"),
    ("sherpa-onnx", "sherpa_onnx"),
    ("pyannote.audio>=4", "pyannote.audio"),
    ("pykakasi", "pykakasi"),
    ("pypinyin", "pypinyin"),
    ("scipy", "scipy"),
)
MACOS_PACKAGE = ("pyobjc-framework-Vision", "Vision")
CUDA_PACKAGES = ("torch", "torchaudio", "torchcodec")
CUDA_INDEX_URL = "https://download.pytorch.org/whl/cu126"


def say(message: str) -> None:
    print(f"[setup] {message}", file=sys.stderr)


def cache_dir() -> Path:
    if os.environ.get("MEETING_REPORT_CACHE"):
        return Path(os.environ["MEETING_REPORT_CACHE"])
    return Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "meeting-report"


def venv_python(venv: Path, platform: str) -> Path:
    if platform == "win32":
        return venv / "Scripts" / "python.exe"
    return venv / "bin" / "python"


def default_venv_python(platform: str) -> Path:
    return venv_python(cache_dir() / "venv", platform)


def pip_commands(platform: str, has_nvidia_gpu: bool, installed: dict[str, str]) -> list[list[str]]:
    """Return the pip argument lists for the packages that need installing.

    installed maps each pip requirement to its installed version. On Windows with
    an NVIDIA GPU, PyPI's torch is a CPU build. Measured on 2026-12-18 by resolving
    for Python 3.13 on Windows: PyPI gives torch 2.16.0 (CPU), which is newer than
    the CUDA build 2.14.1+cu126, so an extra index would still pick the CPU build.
    cu126 and cu130 resolve together with pyannote.audio 4.2.0; cu128 does not,
    because torchcodec has no Windows wheel there. cu126 is taken because it
    accepts older drivers. A torch without +cu counts as missing there.

    Measured on 2026-12-18 in a venv that held torch 2.16.0: `pip install
    --index-url https://download.pytorch.org/whl/cu126 torch torchaudio torchcodec`
    says "Requirement already satisfied" and changes nothing. When the CUDA
    packages need installing and any of them is installed, remove those first.
    """
    requirements = [requirement for requirement, _ in REQUIRED]
    if platform == "darwin":
        requirements.append(MACOS_PACKAGE[0])
    if platform == "win32" and has_nvidia_gpu:
        torch_ready = "+cu" in installed.get("torch", "")
        if torch_ready:
            cuda_missing = [package for package in CUDA_PACKAGES if package not in installed]
            cuda_installed = []
        else:
            # Install the three together when torch is missing or a CPU build, so
            # their versions match.
            cuda_missing = list(CUDA_PACKAGES)
            cuda_installed = [package for package in CUDA_PACKAGES if package in installed]
        rest_missing = [
            requirement for requirement in requirements
            if requirement not in installed and requirement not in CUDA_PACKAGES
        ]
        commands = []
        if cuda_installed:
            commands.append(["uninstall", "-q", "-y", *cuda_installed])
        if cuda_missing:
            commands.append(["install", "-q", "--index-url", CUDA_INDEX_URL, *cuda_missing])
        if rest_missing:
            commands.append(["install", "-q", *rest_missing])
        return commands
    missing = [requirement for requirement in requirements if requirement not in installed]
    return [["install", "-q", *missing]] if missing else []


def run_checked(args, **kwargs):
    return subprocess.run([str(arg) for arg in args], check=True, **kwargs)


def python_env(**extra: str) -> dict[str, str]:
    env = dict(os.environ)
    env["PYTHONUTF8"] = "1"
    env.update(extra)
    return env


def run_python(python: Path, args, **kwargs):
    """Run a Python program in UTF-8 mode and decode its captured output as UTF-8.

    -P keeps the current directory off sys.path so a planted pip package there is not imported.
    """
    kwargs.setdefault("env", python_env())
    captured = (
        kwargs.get("capture_output")
        or kwargs.get("stdout") == subprocess.PIPE
        or kwargs.get("stderr") == subprocess.PIPE
    )
    if captured:
        kwargs.setdefault("text", True)
        kwargs.setdefault("encoding", "utf-8")
        kwargs.setdefault("errors", "replace")
    return subprocess.run([str(python), "-P", *[str(arg) for arg in args]], **kwargs)


def check_ffmpeg(platform: str) -> bool:
    ffmpeg = shutil.which("ffmpeg")
    ffprobe = shutil.which("ffprobe")
    missing = [name for name, path in (("ffmpeg", ffmpeg), ("ffprobe", ffprobe)) if path is None]
    if missing:
        names = " and ".join(missing)
        if platform == "darwin":
            brew = shutil.which("brew")
            if brew is None:
                say("ERROR: ffmpeg is missing and brew was not found on PATH")
                return False
            say("installing ffmpeg via Homebrew")
            run_checked([brew, "install", "ffmpeg"])
            return True
        if platform == "win32":
            say(f"ERROR: {names} missing from PATH")
            say("Install them, for example with: winget install Gyan.FFmpeg")
            say("Open a new terminal afterwards, then run setup again.")
            return False
        say(f"ERROR: {names} missing from PATH; install ffmpeg and ffprobe with your package manager")
        return False
    version = subprocess.run(
        [ffmpeg, "-version"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    first_line = version.stdout.splitlines()[0] if version.stdout else ""
    if first_line:
        say(f"ffmpeg: {first_line}")
    return True


def nvidia_gpu() -> bool:
    nvidia_smi = shutil.which("nvidia-smi")
    if nvidia_smi is None:
        return False
    try:
        return subprocess.run(
            [nvidia_smi], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        ).returncode == 0
    except OSError:
        return False


def installed_packages(python: Path, platform: str, has_nvidia_gpu: bool) -> dict[str, str]:
    pairs = {requirement: module for requirement, module in REQUIRED}
    if platform == "darwin":
        pairs[MACOS_PACKAGE[0]] = MACOS_PACKAGE[1]
    if platform == "win32" and has_nvidia_gpu:
        pairs["torchcodec"] = "torchcodec"
    code = """import importlib.metadata as metadata
import importlib.util as util
import json
import sys

pairs = json.loads(sys.argv[1])
installed = {}
for requirement, module in pairs.items():
    try:
        found = util.find_spec(module) is not None
    except (ImportError, ValueError):
        found = False
    if found:
        installed[requirement] = ""
if sys.platform == "win32" and "torch" in installed:
    try:
        installed["torch"] = metadata.version("torch")
    except Exception:
        installed["torch"] = ""
print(json.dumps(installed))
"""
    result = run_python(
        python,
        ["-c", code, json.dumps(pairs)],
        check=True,
        capture_output=True,
        env=python_env(PYTHONDONTWRITEBYTECODE="1"),
    )
    return json.loads(result.stdout)


def install_packages(python: Path, platform: str) -> None:
    has_nvidia_gpu = platform == "win32" and nvidia_gpu()
    installed = installed_packages(python, platform, has_nvidia_gpu)
    commands = pip_commands(platform, has_nvidia_gpu, installed)
    if not commands:
        say("python packages already satisfied")
        return
    for args in commands:
        names = [
            arg for arg in args
            if arg not in ("install", "uninstall", "-q", "-y", "--index-url", CUDA_INDEX_URL)
        ]
        action = "uninstalling" if args[0] == "uninstall" else "installing"
        say(f"{action}:" + " ".join(names))
        run_python(python, ["-m", "pip", *args], check=True)


def check_transformers(python: Path) -> None:
    code = (
        "from transformers import AutoConfig, CohereAsrForConditionalGeneration\n"
        "AutoConfig.from_pretrained('nvidia/Nemotron-3-Diarization')\n"
    )
    result = run_python(
        python,
        ["-c", code],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if result.returncode != 0:
        say("upgrading transformers (no Cohere ASR or Nemotron diarization support)")
        run_python(python, ["-m", "pip", "install", "-q", "-U", "transformers"], check=True)


def disable_telemetry(python: Path) -> None:
    code = (
        "from pyannote.audio.telemetry.metrics import set_telemetry_metrics\n"
        "set_telemetry_metrics(False, save_choice_as_default=True)\n"
    )
    result = run_python(
        python,
        ["-c", code],
        env=python_env(PYANNOTE_METRICS_ENABLED="0"),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if result.returncode == 0:
        say("pyannote telemetry: off")


def check_model_access(python: Path) -> None:
    code = (
        "import sys\n"
        "from pathlib import Path\n"
        "from huggingface_hub import hf_hub_download\n"
        "from huggingface_hub import errors as hub_errors\n"
        "hf = Path(sys.executable).with_name('hf.exe' if sys.platform == 'win32' else 'hf')\n"
        "for repo, name in (('CohereLabs/cohere-transcribe-03-2026', 'config.json'),\n"
        "                   ('pyannote/speaker-diarization-community-1', 'config.yaml'),\n"
        "                   ('nvidia/Nemotron-3-Diarization', 'config.json')):\n"
        "    try:\n"
        "        hf_hub_download(repo, name)\n"
        "        print(f'[setup] access ok: {repo}')\n"
        "    except Exception as error:\n"
        "        status = getattr(getattr(error, 'response', None), 'status_code', None)\n"
        "        names = {base.__name__ for base in type(error).__mro__}\n"
        "        if isinstance(error, getattr(hub_errors, 'LocalTokenNotFoundError', ())) or status == 401:\n"
        "            kind = 'no Hugging Face token'\n"
        "        elif isinstance(error, getattr(hub_errors, 'GatedRepoError', ())) or status == 403:\n"
        "            kind = 'access not granted or model terms not accepted'\n"
        "        elif status in (429, 500, 502, 503, 504) or any(\n"
        "                'Connection' in name or 'Timeout' in name for name in names):\n"
        "            kind = 'temporary network or service failure'\n"
        "        else:\n"
        "            kind = 'access check failed'\n"
        "        print(f'[setup] NO ACCESS: {repo} ({type(error).__name__}: {kind}). Accept the terms at '\n"
        "              f'https://huggingface.co/{repo} and run: {hf} auth login')\n"
    )
    result = run_python(
        python,
        ["-c", code],
        stdout=subprocess.PIPE,
        env=python_env(PYTHONDONTWRITEBYTECODE="1"),
    )
    sys.stderr.write(result.stdout)
    sys.stderr.flush()


def token_present() -> bool:
    for name in ("HF_TOKEN", "HUGGING_FACE_HUB_TOKEN"):
        if os.environ.get(name):
            return True
    home = Path(os.environ.get("HF_HOME") or Path.home() / ".cache" / "huggingface")
    token = home / "token"
    try:
        return token.is_file() and token.stat().st_size > 0
    except OSError:
        return False


def pip_version(python: Path) -> subprocess.CompletedProcess:
    return run_python(
        python,
        ["-m", "pip", "--version"],
        capture_output=True,
        env=python_env(PYTHONDONTWRITEBYTECODE="1"),
    )


def ensure_pip(cache: Path, python: Path) -> None:
    """Install pip into an existing venv that lacks it.

    The venv interpreter may already exist after an interrupted bootstrap; a
    missing pip is repaired on the next run instead of being accepted as ready.
    """
    result = pip_version(python)
    if result.returncode == 0:
        say(f"pip: {result.stdout.strip()}")
        return
    say("pip is missing from the venv; installing pip")
    get_pip = cache / "get-pip.py"
    if not get_pip.is_file() or get_pip.stat().st_size == 0:
        say("fetching get-pip.py")
        curl = shutil.which("curl")
        if curl is None:
            raise RuntimeError("curl was not found on PATH; install curl and run setup again")
        run_checked([curl, "-sSL", "https://bootstrap.pypa.io/get-pip.py", "-o", str(get_pip)])
    run_python(python, [str(get_pip)], check=True, stdout=subprocess.DEVNULL)
    verify = pip_version(python)
    if verify.returncode != 0:
        raise RuntimeError("pip is still missing after running get-pip.py")
    say(f"pip: {verify.stdout.strip()}")


def check(custom_venv_python: Path | None) -> int:
    """Probe local state without changing files, packages, telemetry or model access."""
    sys.dont_write_bytecode = True
    platform = sys.platform
    missing_tools = [name for name in ("ffmpeg", "ffprobe") if shutil.which(name) is None]
    if missing_tools:
        say("check: ffmpeg missing: " + ", ".join(missing_tools))
    else:
        say("check: ffmpeg ok")
    ready = not missing_tools
    target = custom_venv_python if custom_venv_python is not None else default_venv_python(platform)
    if not (target.is_file() and os.access(target, os.X_OK)):
        say(f"check: venv missing: {target}")
        ready = False
    else:
        say(f"check: venv present: {target}")
        pip_ok = pip_version(target).returncode == 0
        say("check: pip ok" if pip_ok else "check: pip missing")
        if pip_ok:
            try:
                has_gpu = platform == "win32" and nvidia_gpu()
                installed = installed_packages(target, platform, has_gpu)
                commands = pip_commands(platform, has_gpu, installed)
                names = [
                    arg for command in commands for arg in command
                    if arg not in ("install", "uninstall", "-q", "-y", "--index-url", CUDA_INDEX_URL)
                ]
            except Exception as error:
                say(f"check: packages probe failed: {type(error).__name__}")
                ready = False
            else:
                if names:
                    say("check: packages missing: " + ", ".join(names))
                    ready = False
                else:
                    say("check: packages ok")
        else:
            ready = False
    token = token_present()
    say("check: token present" if token else "check: token missing")
    if not token:
        ready = False
    return 0 if ready else 1


def setup(custom_venv_python: Path | None = None) -> int:
    platform = sys.platform
    cache = cache_dir()
    if not check_ffmpeg(platform):
        return 1
    cache.mkdir(parents=True, exist_ok=True)
    if custom_venv_python is not None:
        python = custom_venv_python
        if not (python.is_file() and os.access(python, os.X_OK)):
            say(f"ERROR: the configured venv python was not found: {python}")
            say(
                "Create that venv with Python 3.12 or later or fix venv_python in the runner settings; "
                "setup does not replace a configured venv."
            )
            return 1
    else:
        venv = cache / "venv"
        python = venv_python(venv, platform)
        if not (python.is_file() and os.access(python, os.X_OK)):
            say(f"creating venv at {venv}")
            run_python(sys.executable, ["-m", "venv", "--without-pip", str(venv)], check=True)
    ensure_pip(cache, python)
    install_packages(python, platform)
    check_transformers(python)
    disable_telemetry(python)
    check_model_access(python)
    print(python, flush=True)
    return 0


def parse_args(argv: list[str]) -> tuple[bool, Path | None]:
    check_mode = False
    custom: Path | None = None
    index = 0
    while index < len(argv):
        arg = argv[index]
        if arg == "--check":
            check_mode = True
            index += 1
        elif arg == "--venv-python":
            if index + 1 >= len(argv):
                raise ValueError("--venv-python needs a path")
            custom = Path(argv[index + 1])
            index += 2
        elif arg.startswith("--venv-python="):
            custom = Path(arg.split("=", 1)[1])
            index += 1
        elif arg in ("-h", "--help"):
            print("usage: setup.py [--check] [--venv-python <path>]", file=sys.stderr)
            raise SystemExit(0)
        else:
            raise ValueError(f"unknown option {arg}")
    return check_mode, custom


def main() -> int:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="surrogateescape")
    if sys.version_info < (3, 12):
        say(
            f"ERROR: Python 3.12 or later is required "
            f"(found {sys.version_info.major}.{sys.version_info.minor})"
        )
        return 1
    try:
        check_mode, custom = parse_args(sys.argv[1:])
    except ValueError as error:
        say(f"ERROR: {error}")
        return 1
    try:
        if check_mode:
            return check(custom)
        return setup(custom)
    except subprocess.CalledProcessError as error:
        command = " ".join(str(part) for part in error.cmd)
        say(f"ERROR: command failed with exit code {error.returncode}: {command}")
        stderr = error.stderr
        if isinstance(stderr, bytes):
            stderr = stderr.decode("utf-8", errors="replace")
        if stderr:
            lines = [line for line in stderr.splitlines() if line.strip()]
            if lines:
                say("stderr:")
                for line in lines[-5:]:
                    say("  " + line)
        return error.returncode or 1
    except (OSError, RuntimeError) as error:
        say(f"ERROR: {error}")
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
