#!/usr/bin/env python3
"""Verify the processing protocol with synthetic data and no external services."""
import argparse
from collections import Counter
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
SKILL = ROOT / "skill/meeting-report"
FIXTURES = Path(__file__).with_name("processing-fixtures.py").read_text(encoding="utf-8")
FIXTURES_PATH = Path(__file__).with_name("processing-fixtures.py").absolute()
PYTHON = Path(sys.executable).absolute()
IS_WINDOWS = os.name == "nt"

UNIX_ONLY = unittest.skipIf(IS_WINDOWS, "Unix-only: reports, custom scripts and links are not available on Windows")
WINDOWS_ONLY = unittest.skipUnless(IS_WINDOWS, "Windows-only: Windows transcription verification")
LINUX_ONLY = unittest.skipUnless(sys.platform.startswith("linux"),
                                 "Linux-only: notification capture uses Bubblewrap")


def executable(path, mode, python=PYTHON):
    path.parent.mkdir(parents=True, exist_ok=True)
    program = FIXTURES.replace("FIXTURE_MODE(sys.argv[1:])", mode)
    path.write_text(f"#!{python}\n" + program, encoding="utf-8")
    if not IS_WINDOWS:
        path.chmod(0o700)
    return path


def make_plugin_venv(venv, skill):
    """Make a real throwaway venv whose sitecustomize dispatches the skill's fixture scripts."""
    venv.parent.mkdir(parents=True, exist_ok=True)
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    subprocess.run([str(PYTHON), "-m", "venv", "--without-pip", str(venv)],
                   check=True, env=env)
    if IS_WINDOWS:
        python = venv / "Scripts" / "python.exe"
        site_packages = venv / "Lib" / "site-packages"
    else:
        python = venv / "bin" / "python"
        version = f"python{sys.version_info.major}.{sys.version_info.minor}"
        site_packages = venv / "lib" / version / "site-packages"
    site_packages.mkdir(parents=True, exist_ok=True)
    skill_abs = os.path.abspath(str(skill))
    fixtures = os.path.abspath(str(FIXTURES_PATH))
    sitecustomize = f"""
import os
import sys
import traceback

SKILL = {skill_abs!r}
FIXTURES = {fixtures!r}


def _load_fixtures():
    namespace = {{"__name__": "mmr_processing_fixtures", "__file__": FIXTURES}}
    with open(FIXTURES, "r", encoding="utf-8") as source:
        code = compile(source.read(), FIXTURES, "exec")
    exec(code, namespace)
    return namespace


def _inside(path, folder):
    try:
        return os.path.commonpath([path, folder]) == folder
    except ValueError:
        return False


def _dispatch():
    if not sys.argv:
        return
    arg = sys.argv[0]
    if arg in ("-c", "-m", ""):
        return
    script = os.path.normcase(os.path.abspath(arg))
    skill = os.path.normcase(os.path.abspath(SKILL))
    scripts = os.path.normcase(os.path.abspath(os.path.join(skill, "scripts")))
    processing = os.path.normcase(os.path.abspath(os.path.join(skill, "processing")))
    if _inside(script, scripts):
        namespace = _load_fixtures()
        namespace["fake_venv"](sys.argv)
        sys.stdout.flush()
        sys.stderr.flush()
        os._exit(0)
    if _inside(script, processing):
        namespace = _load_fixtures()
        name = os.path.splitext(os.path.basename(arg))[0]
        namespace["witness"]("standard " + name)


try:
    _dispatch()
except BaseException:
    traceback.print_exc()
    sys.stdout.flush()
    sys.stderr.flush()
    os._exit(1)
"""
    (site_packages / "sitecustomize.py").write_text(sitecustomize, encoding="utf-8")
    return python


def compile_rust_fixture(source, output):
    rustc = shutil.which("rustc")
    if rustc is None:
        cargo = shutil.which("cargo")
        if cargo:
            candidate = Path(cargo).with_name("rustc.exe" if IS_WINDOWS else "rustc")
            if candidate.is_file():
                rustc = str(candidate)
    if rustc is None:
        raise RuntimeError(f"rustc is needed to build {source.name}")
    subprocess.run([rustc, "--edition=2021", str(source), "-o", str(output)], check=True)


def isolated_env(home):
    if IS_WINDOWS:
        temp = home / "tmp"
        temp.mkdir(parents=True, exist_ok=True)
        local = home / "AppData" / "Local"
        local.mkdir(parents=True, exist_ok=True)
        import hashlib
        profile_nonce = hashlib.sha256(str(Path(home)).encode("utf-8")).hexdigest()[:12]
        env = {
            "USERPROFILE": str(home),
            "LOCALAPPDATA": str(local),
            "TEMP": str(temp),
            "TMP": str(temp),
            "PATH": os.environ.get("PATH", os.defpath),
            "LANG": "C.UTF-8",
            "TZ": "UTC",
            "PYTHONDONTWRITEBYTECODE": "1",
            "MMR_TEST_WATCHER_UNARMED": "1",
            "MMR_TEST_PROFILE": f"MeetingMinutesRunner.Test.verify.{profile_nonce}",
        }
        for key in ("SystemRoot", "windir", "ComSpec", "PATHEXT"):
            if key in os.environ:
                env[key] = os.environ[key]
        return env
    return {
        "HOME": str(home),
        "PATH": os.defpath,
        "LANG": "C.UTF-8",
        "TZ": "UTC",
        "PYTHONDONTWRITEBYTECODE": "1",
    }


def real_user_profile():
    """The process token's user profile folder, unaffected by a temporary USERPROFILE."""
    if not IS_WINDOWS:
        return Path.home()
    import ctypes
    from ctypes import wintypes
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)
    userenv = ctypes.WinDLL("userenv", use_last_error=True)
    kernel32.GetCurrentProcess.restype = wintypes.HANDLE
    kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
    advapi32.OpenProcessToken.argtypes = [wintypes.HANDLE, wintypes.DWORD, ctypes.POINTER(wintypes.HANDLE)]
    advapi32.OpenProcessToken.restype = wintypes.BOOL
    userenv.GetUserProfileDirectoryW.argtypes = [wintypes.HANDLE, wintypes.LPWSTR, ctypes.POINTER(wintypes.DWORD)]
    userenv.GetUserProfileDirectoryW.restype = wintypes.BOOL
    token = wintypes.HANDLE()
    if not advapi32.OpenProcessToken(kernel32.GetCurrentProcess(), 8, ctypes.byref(token)):
        raise OSError("OpenProcessToken failed")
    try:
        size = wintypes.DWORD(32768)
        buffer = ctypes.create_unicode_buffer(size.value)
        if not userenv.GetUserProfileDirectoryW(token, buffer, ctypes.byref(size)):
            raise OSError("GetUserProfileDirectoryW failed")
        return Path(buffer.value)
    finally:
        kernel32.CloseHandle(token)


def windows_runner_version():
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    match = re.search(r'^version = "([^"]+)"', text, re.MULTILINE)
    assert match, "Cargo.toml has no package version"
    return match.group(1)


def windows_build_string():
    import winreg
    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"SOFTWARE\Microsoft\Windows NT\CurrentVersion") as key:
        major, _ = winreg.QueryValueEx(key, "CurrentMajorVersionNumber")
        minor, _ = winreg.QueryValueEx(key, "CurrentMinorVersionNumber")
        build, _ = winreg.QueryValueEx(key, "CurrentBuildNumber")
    digits = ""
    for character in str(build).strip():
        if not character.isdigit():
            break
        digits += character
    assert digits, f"invalid Windows build number {build!r}"
    return f"{int(major)}.{int(minor)}.{int(digits)}"


def create_test_profile(name):
    import ctypes
    from ctypes import wintypes
    userenv = ctypes.WinDLL("userenv", use_last_error=True)
    advapi32 = ctypes.WinDLL("advapi32", use_last_error=True)
    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    userenv.CreateAppContainerProfile.argtypes = [
        wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.LPCWSTR, ctypes.c_void_p,
        wintypes.DWORD, ctypes.POINTER(ctypes.c_void_p),
    ]
    userenv.CreateAppContainerProfile.restype = ctypes.c_long
    advapi32.ConvertSidToStringSidW.argtypes = [ctypes.c_void_p, ctypes.POINTER(wintypes.LPWSTR)]
    advapi32.ConvertSidToStringSidW.restype = wintypes.BOOL
    advapi32.FreeSid.argtypes = [ctypes.c_void_p]
    kernel32.LocalFree.argtypes = [ctypes.c_void_p]
    sid_pointer = ctypes.c_void_p()
    hr = userenv.CreateAppContainerProfile(name, name, name, None, 0, ctypes.byref(sid_pointer))
    assert hr == 0, f"CreateAppContainerProfile({name}) failed: 0x{hr & 0xffffffff:08x}"
    text = wintypes.LPWSTR()
    try:
        assert advapi32.ConvertSidToStringSidW(sid_pointer, ctypes.byref(text)), "ConvertSidToStringSidW failed"
        return text.value
    finally:
        if text:
            kernel32.LocalFree(text)
        advapi32.FreeSid(sid_pointer)


def delete_test_profile(name):
    import ctypes
    from ctypes import wintypes
    userenv = ctypes.WinDLL("userenv", use_last_error=True)
    userenv.DeleteAppContainerProfile.argtypes = [wintypes.LPCWSTR]
    userenv.DeleteAppContainerProfile.restype = ctypes.c_long
    hr = userenv.DeleteAppContainerProfile(name)
    assert hr == 0, f"DeleteAppContainerProfile({name}) failed: 0x{hr & 0xffffffff:08x}"


def delete_test_profile_if_present(name):
    try:
        delete_test_profile(name)
    except AssertionError:
        pass


def grant_read_with_icacls(folder, sid):
    result = subprocess.run(
        ["icacls", str(folder), "/grant", f"*{sid}:(OI)(CI)(RX)", "/Q"],
        capture_output=True, text=True,
    )
    assert result.returncode == 0, f"icacls grant on {folder} failed: {result.stdout}\n{result.stderr}"


def make_stage2_runtime(parent):
    """Builds a minimal copied Python venv for the confined stage 2 helpers in verification."""
    source = real_user_profile() / ".cache/meeting-report/venv/Scripts/python.exe"
    assert source.is_file(), f"the skill's venv python is missing at {source}"
    venv_source = source.parent.parent
    config = (venv_source / "pyvenv.cfg").read_text(encoding="utf-8")
    base = None
    for line in config.splitlines():
        if line.strip().startswith("home") and "=" in line:
            base = line.split("=", 1)[1].strip()
            break
    assert base and Path(base).is_dir(), f"pyvenv.cfg has no base python: {base!r}"
    root = Path(parent) / "runtime"
    python_base = root / "python"

    def copy_tree(src, dst):
        metadata = src.lstat()
        assert not (metadata.st_file_attributes & 0x400), f"source is a link: {src}"
        if metadata.st_file_attributes & 0x10:
            if src.name in ("site-packages", "include", "libs", "tcl"):
                return
            dst.mkdir(parents=True, exist_ok=True)
            for entry in src.iterdir():
                copy_tree(entry, dst / entry.name)
        else:
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(src, dst)

    copy_tree(Path(base), python_base)
    venv = root / "meeting-report" / "venv"
    venv.parent.mkdir(parents=True)
    temp_env = Path(parent) / "runtime-temp"
    temp_env.mkdir(parents=True, exist_ok=True)
    env = {**os.environ, "PYTHONUTF8": "1", "PYTHONDONTWRITEBYTECODE": "1",
           "TEMP": str(temp_env), "TMP": str(temp_env)}
    built = subprocess.run(
        [str(python_base / "python.exe"), "-m", "venv", "--without-pip", str(venv)],
        env=env, capture_output=True, text=True, timeout=180,
    )
    assert built.returncode == 0, built.stdout + built.stderr
    media = root / "media"
    media.mkdir()
    (media / "ffmpeg.exe").write_bytes(b"verification ffmpeg stub")
    (media / "ffprobe.exe").write_bytes(b"verification ffprobe stub")
    return {
        "python_base": str(python_base),
        "venv_python": str(venv / "Scripts" / "python.exe"),
        "ffmpeg_bin": str(media / "ffmpeg.exe"),
        "ffprobe_bin": str(media / "ffprobe.exe"),
        "source_identities": [],
        "revision": "verify",
    }


def add_minimal_runtime_packages(venv_python):
    """Adds importable stand-in packages with dist-info so runtime provisioning can copy them."""
    site_packages = Path(venv_python).parent.parent / "Lib" / "site-packages"
    packages = {
        "numpy": {"numpy/__init__.py": ""},
        "pillow": {"PIL/__init__.py": "", "PIL/Image.py": ""},
        "scipy": {"scipy/__init__.py": "", "scipy/ndimage.py": ""},
        "pykakasi": {"pykakasi/__init__.py": ""},
    }
    for dist, files in packages.items():
        record = []
        for relative, content in files.items():
            target = site_packages / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(content, encoding="utf-8")
            record.append(f"{relative},,")
        info = site_packages / f"{dist}-1.0.0.dist-info"
        info.mkdir(parents=True, exist_ok=True)
        (info / "METADATA").write_text(
            f"Metadata-Version: 2.1\nName: {dist}\nVersion: 1.0.0\n", encoding="utf-8")
        (info / "RECORD").write_text("\n".join(record) + "\n", encoding="utf-8")


def settings_path_for(command, env, cwd):
    args = command[2:]
    path = None
    for index, arg in enumerate(args):
        if arg == "--config" and index + 1 < len(args):
            path = Path(args[index + 1])
            break
        if arg.startswith("--config="):
            path = Path(arg.split("=", 1)[1])
            break
    if path is None:
        env = env or os.environ
        if IS_WINDOWS:
            local = env.get("LOCALAPPDATA")
            if not local:
                local = str(Path(env.get("USERPROFILE", str(Path.home()))) / "AppData" / "Local")
            path = Path(local) / "MeetingMinutesRunner" / "config.json"
        else:
            path = (Path(env.get("HOME", str(Path.home()))) / "Library" / "Application Support"
                    / "MeetingMinutesRunner" / "config.json")
    if not path.is_absolute():
        path = Path(cwd or os.getcwd()) / path
    return path


def run_built_program(command, **kwargs):
    """Run a built program after checking the invariants tests rely on for the person's machine."""
    action = command[1] if len(command) > 1 else None
    if IS_WINDOWS and action == "install":
        assert "--no-autostart" in command, (
            "tests must run install with --no-autostart so the person's Run key is not written"
        )
    if action in ("run", "run-one"):
        path = settings_path_for(command, kwargs.get("env"), kwargs.get("cwd"))
        try:
            settings = json.loads(path.read_text(encoding="utf-8"))
        except Exception as error:
            raise AssertionError(f"cannot read settings {path} before starting {command[0]} {action}: {error}")
        assert settings.get("notify") is False, (
            f"tests must set \"notify\": false in {path} before starting {command[0]} {action}"
        )
    return subprocess.run(command, **kwargs)


class StandardScripts(unittest.TestCase):
    def setUp(self):
        prefix = "mmr scripts 日本語-" if IS_WINDOWS else "mmr-scripts-"
        workspace = self.enterContext(tempfile.TemporaryDirectory(prefix=prefix))
        self.root = Path(workspace).resolve()
        self.output = self.root / "output"
        self.output.mkdir()
        self.env = isolated_env(self.root)
        self.venv_python = make_plugin_venv(self.root / "venv", SKILL) if IS_WINDOWS else None

    def call(self, stage, request, python=PYTHON):
        fields = {
            "version": 1, "stage": stage, "settings": {},
            "meeting": {"id": "fixture", "started_at": "2026-01-02T10:00:00Z",
                        "duration_ms": 360000, "recording_filename": "fixture.mp4"},
        }
        return subprocess.run(
            [python, SKILL / "processing" / (stage + ".py")],
            input=json.dumps({**fields, **request}), text=True, encoding="utf-8", capture_output=True,
            env=self.env, timeout=10,
        )

    def result(self, run, stage):
        self.assertEqual(run.returncode, 0, run.stderr)
        response = json.loads(run.stdout)
        self.assertEqual((response["version"], response["stage"]), (1, stage))
        return response["result"]

    def test_transcribe_normalizes_two_overlapping_tracks_and_keeps_legacy_sidecars_private(self):
        if IS_WINDOWS:
            python = self.venv_python
        else:
            python = executable(self.root / "python", "fake_venv(sys.argv[1:])")
        audio = []
        for role in ("microphone", "remote"):
            track = self.root / (role + ".wav")
            track.write_bytes(b"RIFFfixture WAVE")
            audio.append({"role": role, "path": str(track), "sample_rate": 16000, "channels": 1})
        run = self.call("transcribe", {"audio": audio, "output_dir": str(self.output)}, python)
        result = self.result(run, "transcribe")
        transcript = json.loads((self.output / result["transcript"]).read_text())
        self.assertEqual((transcript["version"], transcript["language"]), (1, "en"))
        self.assertEqual(
            [(s["source"], s["start_ms"], s["end_ms"], s["text"]) for s in transcript["segments"]],
            [("remote", 125, 1750, "Remote fixture."), ("microphone", 500, 1750, "Microphone fixture.")],
        )
        speakers = {s["id"]: s["source"] for s in transcript["speakers"]}
        self.assertEqual([speakers[s["speaker"]] for s in transcript["segments"]], ["remote", "microphone"])
        self.assertNotIn("embedding", json.dumps(transcript))
        self.assertIn("synthetic ASR log", run.stderr)
        remote = json.loads((self.output / "asr_participants.json").read_text())
        self.assertEqual(remote["speakers"]["0"]["embedding"], [0.5, 0.5])
        mic = json.loads((self.output / "asr_me.json").read_text())
        self.assertEqual(mic["chunks"][0]["level"], -28.4)

    def generator_request(self, flag="", report="report.html", media_type=None):
        generator = self.root / "generator"
        generator.mkdir()
        original = {"chunks": [{"text": "Replacement transcription."}]}
        (generator / "asr_participants.json").write_text(json.dumps(original), encoding="utf-8")
        settings = self.root / "claude-settings.json"
        settings.write_text(json.dumps({"sandbox": {"network": {"allowedDomains": []},
                                                    "failIfUnavailable": True}}), encoding="utf-8")
        claude = executable(self.root / "claude", "fake_claude(sys.argv[1:])")
        command = [str(claude), "--restricted", "--strict-mcp-config", "--no-session-persistence",
                   "--permission-mode", "dontAsk", "--output-format", "json", "--max-budget-usd", "1",
                   "--settings", str(settings)]
        if flag:
            command.append(flag)
        plan = {"command": command, "report": str(generator / report)}
        if media_type is not None:
            plan["media_type"] = media_type
        self.env["MMR_STANDARD_GENERATE"] = json.dumps(plan)
        transcript_path = self.root / "transcript.json"
        transcript_path.write_text('{"version":1,"language":"en","speakers":[],"segments":[]}', encoding="utf-8")
        return {"generator_dir": str(generator), "output_dir": str(self.output),
                "transcript": {"path": str(transcript_path), "language": "en"}, "frames": []}

    @UNIX_ONLY
    def test_generate_checks_claude_and_returns_one_html_artifact(self):
        run = self.call("generate", self.generator_request())
        artifact = self.result(run, "generate")["artifact"]
        self.assertEqual(artifact, {"path": "report.html", "media_type": "text/html"})
        self.assertEqual((self.output / artifact["path"]).read_text(),
                         "<p>Standard generator: Replacement transcription.</p>\n")
        self.assertIn('"usage":', run.stderr)

    @UNIX_ONLY
    def test_generate_takes_the_planned_report_name_and_media_type(self):
        request = self.generator_request("--fixture-write-report-md", report="report.md",
                                         media_type="text/markdown")
        run = self.call("generate", request)
        artifact = self.result(run, "generate")["artifact"]
        self.assertEqual(artifact, {"path": "report.md", "media_type": "text/markdown"})
        self.assertEqual((self.output / "report.md").read_text(),
                         "# Standard generator: Replacement transcription.\n")

    @UNIX_ONLY
    def test_generate_refuses_a_plan_report_outside_the_generator(self):
        request = self.generator_request(report="report.md", media_type="text/markdown")
        plan = json.loads(self.env["MMR_STANDARD_GENERATE"])
        plan["report"] = str(self.root / "elsewhere.md")
        self.env["MMR_STANDARD_GENERATE"] = json.dumps(plan)
        run = self.call("generate", request)
        self.assertNotEqual(run.returncode, 0)
        self.assertEqual(json.loads(run.stdout)["error"]["code"], "invalid_request")

    @UNIX_ONLY
    def test_generate_treats_budget_exhaustion_as_permanent(self):
        run = self.call("generate", self.generator_request("--fixture-budget"))
        self.assertNotEqual(run.returncode, 0)
        error = json.loads(run.stdout)["error"]
        self.assertEqual((error["code"], error["retryable"]), ("budget_exceeded", False))
        self.assertFalse(list(self.output.iterdir()))

    @UNIX_ONLY
    def test_generate_refuses_link_report(self):
        self.unsafe_report("--fixture-report-link")

    @UNIX_ONLY
    def test_generate_refuses_hardlink_report(self):
        self.unsafe_report("--fixture-report-hardlink")

    @UNIX_ONLY
    def test_generate_refuses_pipe_report(self):
        self.unsafe_report("--fixture-report-pipe")

    def unsafe_report(self, flag):
        run = self.call("generate", self.generator_request(flag))
        self.assertNotEqual(run.returncode, 0)
        self.assertEqual(json.loads(run.stdout)["error"]["code"], "generation_failed")
        self.assertFalse(list(self.output.iterdir()))

    def markdown_module(self):
        path = SKILL / "scripts/build_markdown.py"
        spec = importlib.util.spec_from_file_location("meeting_report_build_markdown", path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def test_build_markdown_escapes_metadata_and_turns_and_keeps_every_turn_in_order(self):
        module = self.markdown_module()
        segments = [
            {"start": 0.5, "end": 1.0, "speaker": "Alice *Admin*",
             "text": "First *turn* with <b>html</b> & markup\nsecond line", "track": "remote"},
            {"start": 61.0, "end": 62.0, "speaker": None,
             "text": "Unknown speaker <script>alert('x')</script>", "track": "microphone"},
            {"start": 125.0, "end": 130.0, "speaker": "Alice *Admin*",
             "text": "Third turn [not a link](x)", "track": "remote"},
        ]
        output = module.render("Meeting <Title> & *notes*\nline", "# 2026-01-02 *meta* <tag>",
                               "## Discussion\n\nNarrative with *Markdown*.\n", segments)
        self.assertNotIn("\r", output)
        titles = [line for line in output.splitlines() if line.startswith("# ")]
        self.assertEqual(titles, [r"# Meeting &lt;Title&gt; &amp; \*notes\* line"])
        self.assertTrue(output.startswith(titles[0] + "\n\n"))
        metadata = output.splitlines()[2]
        self.assertTrue(metadata.startswith(r"\# 2026-01-02"), metadata)
        self.assertIn("2026-01-02", metadata)
        self.assertIn(r"\*meta\*", metadata)
        self.assertIn("&lt;tag&gt;", metadata)
        self.assertIn("## Discussion", output)
        self.assertIn("## Transcript", output)
        transcript = output.split("## Transcript\n", 1)[1]
        self.assertIn(r"\*turn\*", transcript)
        self.assertIn("&lt;b&gt;html&lt;/b&gt;", transcript)
        self.assertIn("&amp; markup", transcript)
        self.assertIn("Unknown speaker", transcript)
        self.assertIn("参加者 (不明)", transcript)
        self.assertIn("&lt;script&gt;alert", transcript)
        self.assertNotIn("<script>", transcript)
        self.assertIn(r"\[not a link\](x)", transcript)
        self.assertEqual(transcript.count(r"Alice \*Admin\*"), 2)
        self.assertLess(transcript.index("First"), transcript.index("Unknown speaker"))
        self.assertLess(transcript.index("Unknown speaker"), transcript.index("Third turn"))
        self.assertEqual(len(transcript.strip().splitlines()), 3)

    def test_build_markdown_cli_writes_one_utf8_lf_file_with_same_inputs_as_html(self):
        segments = self.root / "segments.json"
        segments.write_text(json.dumps([
            {"start": 0.0, "end": 1.0, "speaker": "話者A", "text": "最初の行\n続き", "track": "remote"},
            {"start": 65.0, "end": 66.0, "speaker": None, "text": "次の行", "track": "microphone"},
        ]), encoding="utf-8")
        minutes = self.root / "minutes.md"
        minutes.write_text("## 議事録\n\n本文です。\n", encoding="utf-8")
        out = self.root / "report.md"
        run = subprocess.run(
            [PYTHON, SKILL / "scripts/build_markdown.py", "--title", "会議",
             "--subtitle", "2026-01-02 10:00 ・ 1分", "--segments", str(segments),
             "--minutes", str(minutes), "--shared", "--speakers", "話者A=#c05a00",
             "--self", "自分", "--out", str(out)],
            capture_output=True, text=True, encoding="utf-8", env=self.env, timeout=10,
        )
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(run.stdout.strip(), str(out))
        data = out.read_bytes()
        self.assertNotIn(b"\r\n", data)
        text = data.decode("utf-8")
        self.assertTrue(text.startswith("# 会議\n\n"))
        self.assertEqual(sum(line.startswith("# ") for line in text.splitlines()), 1)
        self.assertIn("## 議事録", text)
        self.assertIn("## Transcript", text)
        self.assertIn("- 00:00 **話者A**: 最初の行 続き", text)
        self.assertIn("- 01:05 **参加者 (不明)**: 次の行", text)

    def test_build_html_substitutes_tokens_once_so_content_stays_literal(self):
        template = self.root / "template.html"
        template.write_text("<title>{{TITLE}}</title>{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}", encoding="utf-8")
        segments = self.root / "segments.json"
        segments.write_text("[]", encoding="utf-8")
        minutes = self.root / "minutes.html"
        minutes.write_text("<p>literal {{TRANSCRIPT_BODY}} and {{TITLE}}</p>", encoding="utf-8")
        out = self.root / "report.html"
        run = subprocess.run(
            [PYTHON, SKILL / "scripts/build_html.py", "--title", "T", "--subtitle", "S",
             "--segments", str(segments), "--minutes", str(minutes), "--speakers", "A=#c05a00",
             "--self", "A", "--template", str(template), "--out", str(out)],
            capture_output=True, text=True, encoding="utf-8", env=self.env, timeout=10,
        )
        self.assertEqual(run.returncode, 0, run.stderr)
        self.assertEqual(out.read_text(encoding="utf-8"),
                         "<title>T</title><p>literal {{TRANSCRIPT_BODY}} and {{TITLE}}</p>")

    def test_destination_uses_recording_stem_and_artifact_suffix(self):
        run = self.call("destination", {
            "artifact": {"filename": "different.name.pdf", "media_type": "application/pdf", "size_bytes": 32},
            "metadata": {}, "destinations": [{"id": "recordings", "label": "Recordings"}],
        })
        self.assertEqual(self.result(run, "destination"), {"destination": "recordings", "path": "fixture.pdf"})

    def test_destination_rejects_a_filename_with_a_path(self):
        run = self.call("destination", {
            "artifact": {"filename": "../escape.pdf", "media_type": "application/pdf", "size_bytes": 32},
            "metadata": {}, "destinations": [{"id": "recordings", "label": "Recordings"}],
        })
        self.assertNotEqual(run.returncode, 0)
        self.assertEqual(json.loads(run.stdout)["error"]["code"], "invalid_request")

    def destination_route(self, settings, recording="2026-01-02_10-00-00_GoogleMeet.mp4",
                          application="GoogleMeet", artifact=None, destinations=None):
        artifact = artifact or {"filename": "report.html", "media_type": "text/html", "size_bytes": 32}
        destinations = destinations or [{"id": "recordings", "label": "Recordings"},
                                        {"id": "archive", "label": "archive"}]
        meeting = {"id": "fixture", "started_at": "2026-01-02T10:00:00Z", "duration_ms": 360000,
                   "recording_filename": recording}
        if application is not None:
            meeting["application"] = application
        return self.call("destination", {
            "settings": settings, "meeting": meeting, "artifact": artifact,
            "metadata": {}, "destinations": destinations,
        })

    def test_destination_expands_each_placeholder_once_and_sanitizes_metadata(self):
        run = self.destination_route({
            "destination": "archive",
            "path": "{year}/{month}/{day}/{app}/{stem}{suffix}",
        }, application="Google:Meet?")
        self.assertEqual(self.result(run, "destination"), {
            "destination": "archive",
            "path": "2026/01/02/Google-Meet-/2026-01-02_10-00-00_GoogleMeet.html",
        })
        run = self.destination_route({"destination": "archive", "path": "{stem}{suffix}"},
                                     recording="2026-01-02_10-00-00_{year}.mp4")
        self.assertEqual(self.result(run, "destination")["path"],
                         "2026-01-02_10-00-00_{year}.html")
        run = self.destination_route({"destination": "archive", "path": "{app}/{stem}{suffix}"},
                                     application=None)
        self.assertEqual(self.result(run, "destination")["path"],
                         "unknown/2026-01-02_10-00-00_GoogleMeet.html")
        run = self.destination_route(
            {"destination": "archive", "path": "{stem}{suffix}"},
            artifact={"filename": "report", "media_type": "text/markdown", "size_bytes": 12},
        )
        self.assertEqual(self.result(run, "destination")["path"],
                         "2026-01-02_10-00-00_GoogleMeet.md")

    def test_destination_refuses_unknown_destinations_tokens_and_unsafe_expanded_names(self):
        cases = [
            ({"destination": "missing", "path": "{stem}{suffix}"}, "GoogleMeet", "not available"),
            ({"destination": "archive", "path": "{year}/{bogus}{suffix}"}, "GoogleMeet", "bogus"),
            ({"destination": "archive", "path": "../{stem}{suffix}"}, "GoogleMeet", ".."),
            ({"destination": "archive", "path": "/abs/{stem}{suffix}"}, "GoogleMeet", "empty"),
            ({"destination": "archive", "path": "a//{stem}{suffix}"}, "GoogleMeet", "empty"),
            ({"destination": "archive", "path": "CON/{stem}{suffix}"}, "GoogleMeet", "device"),
            ({"destination": "archive", "path": ".mmr-x/{stem}{suffix}"}, "GoogleMeet", "reserved"),
            ({"destination": "archive", "path": "{app}/{stem}{suffix}"}, ".", "invalid path component"),
            ({"destination": "archive", "path": "{app}/{stem}{suffix}"}, ".mmr-x", "reserved"),
            ({"destination": "archive", "path": "{stem}."}, "GoogleMeet", "dot or space"),
            ({"destination": "archive", "path": "{stem}{suffix}", "copy_recording": "yes"},
             "GoogleMeet", "copy_recording"),
            ({"destination": "archive", "tone": "brief"}, "GoogleMeet", "unknown destination setting"),
        ]
        for settings, application, expected in cases:
            with self.subTest(settings=settings, application=application):
                run = self.destination_route(settings, application=application)
                self.assertNotEqual(run.returncode, 0, run.stdout)
                error = json.loads(run.stdout)["error"]
                self.assertEqual(error["code"], "invalid_request")
                self.assertIn(expected, error["message"])

    def files_plan(self, settings, transcript=True, recording="2026-01-02_10-00-00_GoogleMeet.mp4"):
        # The input paths do not exist: the files program decides from the request alone.
        meeting = {"id": "fixture", "started_at": "2026-01-02T10:00:00Z", "duration_ms": 360000,
                   "recording_filename": recording, "application": "GoogleMeet"}
        return self.call("files", {
            "settings": settings, "meeting": meeting,
            "report": {"path": str(self.root / "missing" / "report.md"), "filename": "report.md",
                       "media_type": "text/markdown", "size_bytes": 12, "metadata": {},
                       "destination": "recordings", "placed_path": str(self.root / "missing" / "placed.md")},
            "transcript": {"path": str(self.root / "missing" / "transcript.json")} if transcript else None,
            "recording": {"path": str(self.root / "missing" / recording), "filename": recording,
                          "size_bytes": 3, "sha256": "ab" * 32},
            "destinations": [{"id": "recordings", "label": "Recordings"}, {"id": "archive", "label": "archive"}],
        })

    def test_files_program_turns_its_settings_into_actions_without_reading_the_inputs(self):
        run = self.files_plan({
            "place": [
                {"source": "report", "destination": "archive", "path": "{year}/{month}/{stem}{suffix}"},
                {"source": "transcript", "destination": "archive", "path": "{stem}.transcript{suffix}"},
                {"source": "recording_copy", "destination": "archive", "path": "{app}/{stem}{suffix}"},
            ],
            "delete_recording": True,
        })
        self.assertEqual(self.result(run, "files"), {"actions": [
            {"op": "place", "source": "report", "destination": "archive",
             "path": "2026/01/2026-01-02_10-00-00_GoogleMeet.md"},
            {"op": "place", "source": "transcript", "destination": "archive",
             "path": "2026-01-02_10-00-00_GoogleMeet.transcript.json"},
            {"op": "place", "source": "recording_copy", "destination": "archive",
             "path": "GoogleMeet/2026-01-02_10-00-00_GoogleMeet.mp4"},
            {"op": "delete", "target": "recording", "sha256": "ab" * 32},
        ]})
        self.assertEqual(self.result(self.files_plan({}), "files"), {"actions": []})

    def test_files_program_refuses_unknown_settings_sources_destinations_and_a_missing_transcript(self):
        cases = [
            ({"tone": "brief"}, True, "unknown files setting"),
            ({"place": {"source": "report"}}, True, "list"),
            ({"place": [{"source": "audio", "destination": "archive", "path": "x"}]}, True, "source"),
            ({"place": [{"source": "report", "destination": "missing", "path": "x"}]}, True, "not available"),
            ({"place": [{"source": "report", "destination": "archive", "path": "../x"}]}, True, ".."),
            ({"place": [{"source": "report", "destination": "archive", "path": "x", "mode": 1}]}, True, "mode"),
            ({"place": [{"source": "transcript", "destination": "archive", "path": "x"}]}, False, "transcript"),
            ({"delete_recording": "yes"}, True, "delete_recording"),
        ]
        for settings, transcript, expected in cases:
            with self.subTest(settings=settings):
                run = self.files_plan(settings, transcript)
                self.assertNotEqual(run.returncode, 0, run.stdout)
                error = json.loads(run.stdout)["error"]
                self.assertEqual(error["code"], "invalid_request")
                self.assertIn(expected, error["message"])

    def test_transcription_settings_cover_the_asr_script_options(self):
        import ast

        def constants(source):
            values = {}
            for node in ast.parse(source).body:
                if not isinstance(node, ast.Assign) or len(node.targets) != 1:
                    continue
                target = node.targets[0]
                if not isinstance(target, ast.Name):
                    continue
                try:
                    values[target.id] = ast.literal_eval(node.value)
                except (ValueError, TypeError):
                    pass
            return values

        asr_source = (SKILL / "scripts/transcribe.py").read_text(encoding="utf-8")
        processing_source = (SKILL / "processing/transcribe.py").read_text(encoding="utf-8")
        asr = constants(asr_source)
        processing = constants(processing_source)
        self.assertEqual(processing["COHERE_LANGUAGES"], asr["COHERE_LANGS"])
        self.assertEqual(processing["SENSEVOICE_LANGUAGES"], set(asr["SENSEVOICE_TO_COHERE"].values()))
        tree = ast.parse(asr_source)
        options = {}
        for node in ast.walk(tree):
            if not (isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute)
                    and node.func.attr == "add_argument"):
                continue
            for argument in node.args:
                if isinstance(argument, ast.Constant) and isinstance(argument.value, str):
                    options[argument.value] = node
        for option in ("--engine", "--diarizer", "--language", "--languages", "--diarize"):
            self.assertIn(option, options)
        for option in ("--engine", "--diarizer", "--language", "--languages"):
            self.assertIn(json.dumps(option), processing_source)
        default = next(keyword.value for keyword in options["--languages"].keywords
                       if keyword.arg == "default")
        self.assertIsInstance(default, ast.Constant)
        self.assertIsNone(default.value)

    def test_load_config_converts_nested_settings_without_rewriting_paths(self):
        example = ROOT / "docs/processing/processing.example.toml"
        run = subprocess.run([PYTHON, SKILL / "processing/load_config.py", example],
                             capture_output=True, text=True, encoding="utf-8", env=self.env, timeout=10)
        self.assertEqual(run.returncode, 0, run.stderr)
        settings = json.loads(run.stdout)
        self.assertEqual(settings["destination"]["script"], "./archive.py")
        self.assertEqual(settings["destination"]["settings"]["subdirectory"], "team")
        if IS_WINDOWS:
            self.assertEqual(settings["destinations"]["archive"], "/path/to/private/meeting-reports")
        else:
            self.assertTrue(Path(settings["destinations"]["archive"]).is_absolute())

    def test_archive_example_returns_a_route(self):
        example = ROOT / "docs/processing/archive.py"
        run = subprocess.run([PYTHON, example], input=json.dumps({
            "version": 1, "stage": "destination", "settings": {"subdirectory": "team"},
            "meeting": {"id": "fixture", "started_at": "2026-01-02T10:00:00Z",
                        "duration_ms": 360000, "recording_filename": "fixture.mp4"},
            "artifact": {"filename": "report.html", "media_type": "text/html", "size_bytes": 32},
            "metadata": {}, "destinations": [{"id": "archive", "label": "Archive"}],
        }), capture_output=True, text=True, encoding="utf-8", env=self.env, timeout=10)
        self.assertEqual(self.result(run, "destination"),
                         {"destination": "archive", "path": "team/report.html"})


def load_setup():
    path = SKILL / "scripts/setup.py"
    spec = importlib.util.spec_from_file_location("meeting_report_setup", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class SetupPipCommands(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.setup = load_setup()
        cls.requirements = [requirement for requirement, _ in cls.setup.REQUIRED]

    def installed_all(self, platform, torch="2.14.1+cu126"):
        installed = {requirement: "" for requirement in self.requirements}
        installed["torch"] = torch
        if platform == "darwin":
            installed["pyobjc-framework-Vision"] = ""
        if platform == "win32":
            installed["torchcodec"] = ""
        return installed

    def test_macos_and_linux_keep_the_single_pypi_call(self):
        for platform, extra in (("darwin", ["pyobjc-framework-Vision"]), ("linux", [])):
            with self.subTest(platform=platform):
                expected = ["install", "-q", *self.requirements, *extra]
                self.assertEqual(self.setup.pip_commands(platform, False, {}), [expected])
                self.assertEqual(self.setup.pip_commands(platform, True, {}), [expected])

    def test_windows_with_nvidia_gpu_installs_cuda_packages_first(self):
        commands = self.setup.pip_commands("win32", True, {})
        self.assertEqual(len(commands), 2)
        cuda, rest = commands
        self.assertEqual(cuda[:4], ["install", "-q", "--index-url", self.setup.CUDA_INDEX_URL])
        self.assertEqual(cuda[4:], ["torch", "torchaudio", "torchcodec"])
        self.assertEqual(rest[:2], ["install", "-q"])
        self.assertNotIn("--index-url", rest)
        self.assertEqual(set(rest[2:]), set(self.requirements) - {"torch", "torchaudio"})

    def test_windows_without_nvidia_gpu_installs_from_pypi_once(self):
        commands = self.setup.pip_commands("win32", False, {})
        self.assertEqual(commands, [["install", "-q", *self.requirements]])

    def test_cpu_torch_on_windows_with_nvidia_gpu_is_replaced(self):
        installed = self.installed_all("win32", torch="2.16.0")
        commands = self.setup.pip_commands("win32", True, installed)
        self.assertEqual(
            commands,
            [
                ["uninstall", "-q", "-y", "torch", "torchaudio", "torchcodec"],
                ["install", "-q", "--index-url", self.setup.CUDA_INDEX_URL,
                 "torch", "torchaudio", "torchcodec"],
            ],
        )

    def test_windows_gpu_uninstalls_only_the_installed_cuda_packages(self):
        commands = self.setup.pip_commands(
            "win32", True, {"torch": "2.16.0", "torchaudio": "2.16.0"}
        )
        self.assertEqual(commands[0], ["uninstall", "-q", "-y", "torch", "torchaudio"])
        self.assertEqual(
            commands[1],
            ["install", "-q", "--index-url", self.setup.CUDA_INDEX_URL,
             "torch", "torchaudio", "torchcodec"],
        )

    def test_nothing_missing_runs_no_pip_command(self):
        cases = (
            ("darwin", False, self.installed_all("darwin")),
            ("linux", False, self.installed_all("linux")),
            ("win32", True, self.installed_all("win32")),
            ("win32", False, self.installed_all("win32")),
        )
        for platform, gpu, installed in cases:
            with self.subTest(platform=platform, gpu=gpu):
                self.assertEqual(self.setup.pip_commands(platform, gpu, installed), [])


class SetupEncoding(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.setup = load_setup()

    def test_python_child_output_is_utf8_under_ascii_parent_environment(self):
        code = (
            "import importlib.util, pathlib, sys\n"
            "spec = importlib.util.spec_from_file_location('setup_under_test', sys.argv[1])\n"
            "setup = importlib.util.module_from_spec(spec)\n"
            "spec.loader.exec_module(setup)\n"
            "text = chr(0x4f1a) + chr(0x8b70) + ' 2026'\n"
            "child_code = \"print(chr(0x4f1a) + chr(0x8b70) + ' 2026')\"\n"
            "result = setup.run_python(\n"
            "    pathlib.Path(sys.executable),\n"
            "    ['-c', child_code],\n"
            "    capture_output=True,\n"
            "    text=True,\n"
            ")\n"
            "assert result.returncode == 0, result.stderr\n"
            "assert result.stdout.strip() == text, result.stdout\n"
        )
        env = dict(os.environ)
        env.update({
            "LC_ALL": "C",
            "PYTHONUTF8": "0",
            "PYTHONCOERCECLOCALE": "0",
        })
        run = subprocess.run(
            [str(sys.executable), "-c", code, str(SKILL / "scripts/setup.py")],
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=30,
        )
        self.assertEqual(run.returncode, 0, run.stderr)


class SetupCheck(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.setup = load_setup()

    def test_check_absent_tools_and_missing_venv_change_nothing(self):
        workspace = self.enterContext(tempfile.TemporaryDirectory(prefix="mmr-setup-check-"))
        root = Path(workspace)
        home = root / "home"
        home.mkdir()
        cache = root / "cache"
        cache.mkdir()
        tools = root / "tools"
        tools.mkdir()
        env = isolated_env(home)
        env.update({
            "PATH": str(tools),
            "MEETING_REPORT_CACHE": str(cache),
            "HF_HOME": str(root / "hf-home"),
            "XDG_CACHE_HOME": str(root / "xdg"),
        })
        env.pop("HF_TOKEN", None)
        env.pop("HUGGING_FACE_HUB_TOKEN", None)
        before = sorted(str(path.relative_to(root)) for path in root.rglob("*"))
        run = subprocess.run(
            [str(PYTHON), str(SKILL / "scripts/setup.py"), "--check"],
            env=env, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30,
        )
        self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
        self.assertEqual(run.stdout, "")
        self.assertIn("check: ffmpeg missing: ffmpeg, ffprobe", run.stderr)
        self.assertIn("check: venv missing", run.stderr)
        self.assertIn("check: token missing", run.stderr)
        after = sorted(str(path.relative_to(root)) for path in root.rglob("*"))
        self.assertEqual(after, before, "setup.py --check changed files")

    def test_check_with_tools_present_still_changes_nothing(self):
        workspace = self.enterContext(tempfile.TemporaryDirectory(prefix="mmr-setup-check-tools-"))
        root = Path(workspace)
        home = root / "home"
        home.mkdir()
        cache = root / "cache"
        cache.mkdir()
        tools = root / "tools"
        tools.mkdir()
        for name in ("ffmpeg", "ffprobe"):
            tool = tools / (name + (".exe" if IS_WINDOWS else ""))
            tool.write_bytes(b"")
            if not IS_WINDOWS:
                tool.chmod(0o700)
        env = isolated_env(home)
        env.update({
            "PATH": str(tools),
            "MEETING_REPORT_CACHE": str(cache),
            "HF_HOME": str(root / "hf-home"),
            "XDG_CACHE_HOME": str(root / "xdg"),
        })
        env.pop("HF_TOKEN", None)
        env.pop("HUGGING_FACE_HUB_TOKEN", None)
        before = sorted(str(path.relative_to(root)) for path in root.rglob("*"))
        run = subprocess.run(
            [str(PYTHON), str(SKILL / "scripts/setup.py"), "--check"],
            env=env, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30,
        )
        self.assertIn("check: ffmpeg ok", run.stderr)
        self.assertNotIn("check: ffmpeg missing", run.stderr)
        after = sorted(str(path.relative_to(root)) for path in root.rglob("*"))
        self.assertEqual(after, before, "setup.py --check changed files")

    def test_an_existing_venv_without_pip_gets_pip_on_the_next_run(self):
        import contextlib
        import io
        workspace = self.enterContext(tempfile.TemporaryDirectory(prefix="mmr-setup-pip-"))
        root = Path(workspace)
        cache = root / "cache"
        target = self.setup.venv_python(cache / "venv", sys.platform)
        target.parent.mkdir(parents=True)
        target.write_text("fake python", encoding="utf-8")
        if not IS_WINDOWS:
            target.chmod(0o700)
        get_pip = cache / "get-pip.py"
        get_pip.write_text("# fixture get-pip\n", encoding="utf-8")
        calls = {"pip": 0, "get_pip": 0}
        env_backup = os.environ.get("MEETING_REPORT_CACHE")
        os.environ["MEETING_REPORT_CACHE"] = str(cache)

        def fake_run_python(python, args, **kwargs):
            argv = [str(arg) for arg in args]
            if argv[:3] == ["-m", "pip", "--version"]:
                calls["pip"] += 1
                if calls["get_pip"] == 0:
                    return subprocess.CompletedProcess(argv, 1, "", "No module named pip")
                return subprocess.CompletedProcess(argv, 0, "pip 24.0", "")
            if argv and argv[0] == str(get_pip):
                calls["get_pip"] += 1
                return subprocess.CompletedProcess(argv, 0, "", "")
            raise AssertionError(f"unexpected Python command in pip repair test: {argv}")

        originals = {
            "run_python": self.setup.run_python,
            "run_checked": self.setup.run_checked,
            "check_ffmpeg": self.setup.check_ffmpeg,
            "install_packages": self.setup.install_packages,
            "check_transformers": self.setup.check_transformers,
            "disable_telemetry": self.setup.disable_telemetry,
            "check_model_access": self.setup.check_model_access,
        }
        try:
            self.setup.run_python = fake_run_python
            self.setup.run_checked = lambda args, **kwargs: (_ for _ in ()).throw(
                AssertionError(f"unexpected external command: {args}")
            )
            self.setup.check_ffmpeg = lambda platform: True
            self.setup.install_packages = lambda python, platform: None
            self.setup.check_transformers = lambda python: None
            self.setup.disable_telemetry = lambda python: None
            self.setup.check_model_access = lambda python: None
            out = io.StringIO()
            err = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = self.setup.setup()
        finally:
            for name, value in originals.items():
                setattr(self.setup, name, value)
            if env_backup is None:
                os.environ.pop("MEETING_REPORT_CACHE", None)
            else:
                os.environ["MEETING_REPORT_CACHE"] = env_backup
        self.assertEqual(code, 0, err.getvalue())
        self.assertEqual(calls, {"pip": 2, "get_pip": 1})
        self.assertIn("pip is missing from the venv", err.getvalue())
        self.assertEqual(out.getvalue().strip(), str(target))


class SetupSecurity(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.fixture_dir = tempfile.TemporaryDirectory(prefix="mmr-setup-child-")
        source = ROOT / "tests/fixtures/setup-child-stand-in.rs"
        output = Path(cls.fixture_dir.name) / ("setup-child.exe" if IS_WINDOWS else "setup-child")
        compile_rust_fixture(source, output)
        cls.child = output

    @classmethod
    def tearDownClass(cls):
        cls.fixture_dir.cleanup()

    def test_cwd_programs_and_pip_package_are_not_executed(self):
        workspace = self.enterContext(tempfile.TemporaryDirectory(prefix="mmr-setup-security-"))
        root = Path(workspace).resolve()
        home = root / "home"
        home.mkdir()
        cache = root / "cache"
        cache.mkdir()
        safe_tools = root / "safe-tools"
        safe_tools.mkdir()
        (safe_tools / "safe-tool").write_text("safe\n", encoding="utf-8")
        current = root / "current"
        current.mkdir()
        marker = root / "executed-marker.txt"
        suffix = ".exe" if IS_WINDOWS else ""

        def install_copy(folder, name):
            destination = folder / (name + suffix)
            shutil.copyfile(self.child, destination)
            if not IS_WINDOWS:
                destination.chmod(0o700)

        for name in ("curl", "ffmpeg", "ffprobe"):
            install_copy(safe_tools, name)
        for name in ("curl", "nvidia-smi", "ffmpeg"):
            install_copy(current, name)
        pip_package = current / "pip"
        pip_package.mkdir()
        (pip_package / "__init__.py").write_text(
            "from pathlib import Path\n"
            "import os\n"
            "marker = Path(os.environ['MMR_SETUP_CHILD_MARKER'])\n"
            "marker.parent.mkdir(parents=True, exist_ok=True)\n"
            "with marker.open('a', encoding='utf-8') as file:\n"
            "    file.write('pip\\n')\n",
            encoding="utf-8",
        )
        (pip_package / "__main__.py").write_text("raise SystemExit(1)\n", encoding="utf-8")

        venv = cache / "venv"
        venv_env = dict(os.environ)
        venv_env["PYTHONDONTWRITEBYTECODE"] = "1"
        subprocess.run(
            [str(PYTHON), "-m", "venv", "--without-pip", str(venv)],
            check=True, env=venv_env, capture_output=True, text=True, timeout=60,
        )
        env = isolated_env(home)
        for key in list(env):
            if key.upper() == "NODEFAULTCURRENTDIRECTORYINEXEPATH":
                env.pop(key)
        env.update({
            "PATH": str(safe_tools),
            "MEETING_REPORT_CACHE": str(cache),
            "HF_HOME": str(root / "hf-home"),
            "XDG_CACHE_HOME": str(root / "xdg"),
            "MMR_SETUP_CHILD_MARKER": str(marker),
        })
        env.pop("HF_TOKEN", None)
        env.pop("HUGGING_FACE_HUB_TOKEN", None)
        script = SKILL / "scripts/setup.py"

        def execute(*extra):
            return subprocess.run(
                [str(PYTHON), str(script), *extra],
                cwd=current, env=env, capture_output=True, text=True,
                encoding="utf-8", errors="replace", timeout=120,
            )

        run = execute()
        output = run.stdout + run.stderr
        self.assertEqual(run.returncode, 0, output)
        self.assertIn("ffmpeg version test", output)
        self.assertFalse(
            marker.exists(),
            f"a current-directory stand-in ran: {marker.read_text(encoding='utf-8') if marker.exists() else ''}",
        )

        checked = execute("--check")
        self.assertIn("check: ffmpeg ok", checked.stderr, checked.stdout + checked.stderr)
        self.assertFalse(
            marker.exists(),
            f"a current-directory stand-in ran during --check: {marker.read_text(encoding='utf-8') if marker.exists() else ''}",
        )


class RunnerIntegration(unittest.TestCase):
    binary = None

    @classmethod
    def setUpClass(cls):
        cls.standin_dir = tempfile.TemporaryDirectory(prefix="mmr-recorder-")
        source = ROOT / "tests/fixtures/show-paths-stand-in.rs"
        name = "meeting-assistant.exe" if IS_WINDOWS else "meeting-assistant"
        output = Path(cls.standin_dir.name) / name
        compile_rust_fixture(source, output)
        cls.standin = output
        cls.standin_calls = Path(cls.standin_dir.name) / "calls.log"
        cls.script_launcher = None
        cls._stage2_runtime = None
        cls._stage2_runtime_dir = None
        if IS_WINDOWS:
            launcher = Path(cls.standin_dir.name) / "script-launcher.exe"
            compile_rust_fixture(ROOT / "tests/fixtures/script-launcher.rs", launcher)
            cls.script_launcher = str(launcher)
            cls._stage2_runtime_dir = tempfile.TemporaryDirectory(prefix="mmr-stage2-runtime-")
            cls.addClassCleanup(cls._stage2_runtime_dir.cleanup)

    @classmethod
    def tearDownClass(cls):
        cls.standin_dir.cleanup()

    @classmethod
    def stage2_runtime(cls):
        if cls._stage2_runtime is None:
            cls._stage2_runtime = make_stage2_runtime(cls._stage2_runtime_dir.name)
        return cls._stage2_runtime

    def setUp(self):
        prefix = "mmr integration 日本語-" if IS_WINDOWS else "mmr-integration-"
        workspace = self.enterContext(tempfile.TemporaryDirectory(prefix=prefix))
        self.root = Path(workspace).resolve()
        self.home = self.root / "home"
        self.home.mkdir()
        self.fixture_events = self.home / "fixture-events"
        self.env = isolated_env(self.home)
        if IS_WINDOWS:
            skill = self.home / "AppData/Local/MeetingMinutesRunner/meeting-report"
            venv_python = make_plugin_venv(self.home / ".cache/meeting-report/venv", skill)
            claude = ""
        else:
            skill = self.home / ".local/share/meeting-minutes-runner/meeting-report"
            venv_python = executable(self.home / ".cache/meeting-report/venv/bin/python",
                                     "fake_venv(sys.argv[1:])")
            claude = str(executable(self.root / "stub-claude", "fake_claude(sys.argv[1:])"))
        shutil.copytree(SKILL, skill, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
        self.recordings = self.root / "recordings"
        self.archive = self.root / "archive"
        self.recordings.mkdir()
        self.archive.mkdir()
        self.logs = self.root / "logs"
        self.old_config = self.root / "config" / "legacy.json"
        self.old_config.parent.mkdir()
        config = {
            "recordings": str(self.recordings),
            "self_name": "Fixture operator",
            "since": "2026-01-01T00:00:00",
            "claude": claude,
            "venv_python": str(venv_python),
            "log_dir": str(self.logs),
            "state_file": str(self.root / "state.json"),
            "jobs_dir": str(self.root / "jobs"),
            "lock_file": str(self.root / "runner.lock"),
            "staging_dir": str(self.root / "staging"),
            "stage2_timeout_min": 0.5,
            "notify": False,
        }
        if IS_WINDOWS:
            config["generate"] = False
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        self.originals = {}
        self.recording = self.add_recording("2026-01-02_10-00-00_GoogleMeet.mp4")

    def add_recording(self, name):
        path = self.recordings / name
        path.write_bytes(bytes.fromhex("000000186674797069736f6d0000020069736f6d6d703431")
                         + b"synthetic recording " + name.encode())
        info = path.stat()
        self.originals[path] = (hashlib.sha256(path.read_bytes()).hexdigest(), info.st_size, info.st_mtime_ns)
        return path

    def configure(self, *stages, **stage_settings):
        body = []
        if "destination" in stages:
            body.append(f"[destinations]\narchive = {json.dumps(str(self.archive))}")
        for stage in stages:
            script_path = self.old_config.with_name(stage + "-fixture")
            executable(script_path, "custom_stage()", "/usr/bin/env python3")
            # Exercise both forms of script path. They must work from an unrelated cwd.
            script = str(script_path) if stage == "transcribe" else "./" + script_path.name
            body.append(f"[{stage}]\nscript = {json.dumps(script)}")
            if stage in stage_settings:
                body.append(f"[{stage}.settings]")
                for key, value in stage_settings[stage].items():
                    body.append(f"{key} = {json.dumps(value)}")
        self.old_config.with_name("processing.toml").write_text("\n\n".join(body) + "\n", encoding="utf-8")

    def files_script_file(self, name="files-fixture.py", mode="files_stage"):
        path = self.old_config.with_name(name)
        path.write_text(FIXTURES.replace("FIXTURE_MODE(sys.argv[1:])", mode + "()"), encoding="utf-8")
        if not IS_WINDOWS:
            path.chmod(0o700)
        return path

    def copy_documented_files_example(self):
        target = self.old_config.with_name("after.py")
        shutil.copyfile(ROOT / "docs/processing/after.py", target)
        if not IS_WINDOWS:
            target.chmod(0o700)
        return target

    def configure_files(self, script, settings=None, allow_delete_recording=False, network=None):
        lines = [
            "[destinations]",
            f"archive = {json.dumps(str(self.archive))}",
            "",
            "[files]",
            f"script = {json.dumps('./' + Path(script).name)}",
        ]
        if allow_delete_recording:
            lines.append("allow_delete_recording = true")
        if network is not None:
            lines.append(f"network = {'true' if network else 'false'}")
        if settings:
            lines.extend(["", "[files.settings]"])
            for key, value in settings.items():
                lines.append(f"{key} = {json.dumps(value)}")
        self.write_processing("\n".join(lines) + "\n")

    def bundled_destination(self, path=None, destination="archive", copy_recording=None, archive=None):
        archive = self.archive if archive is None else archive
        lines = ["[destinations]", f"archive = {json.dumps(str(archive))}", "",
                 "[destination.settings]", f"destination = {json.dumps(destination)}"]
        if path is not None:
            lines.append(f"path = {json.dumps(path)}")
        if copy_recording is not None:
            lines.append(f"copy_recording = {'true' if copy_recording else 'false'}")
        self.write_processing("\n".join(lines) + "\n")

    def assert_originals_unchanged(self):
        for source, (digest, size, mtime_ns) in self.originals.items():
            self.assertEqual(hashlib.sha256(source.read_bytes()).hexdigest(), digest, source)
            info = source.stat()
            self.assertEqual(info.st_size, size, source)
            self.assertEqual(info.st_mtime_ns, mtime_ns, source)

    def invoke_cli(self, name=None, redo=False):
        args = ["run", "-v"] if name is None else ["run-one", name]
        if redo:
            args.append("--redo")
        run = run_built_program([self.binary, *args, "--config", self.old_config],
                                env=self.env, cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=60)
        self.assert_originals_unchanged()
        return run

    def run_cli(self, name=None, redo=False):
        run = self.invoke_cli(name, redo)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        return run.stdout + run.stderr

    def status_output(self):
        status = run_built_program([self.binary, "status", "--config", str(self.old_config)],
                                   env=self.env, cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=60)
        self.assertEqual(status.returncode, 0, status.stdout + status.stderr)
        return status.stdout + status.stderr

    def fake_osascript(self):
        fake_bin = self.root / "fake-usr-bin"
        fake_bin.mkdir()
        for entry in Path("/usr/bin").iterdir():
            if entry.name != "osascript":
                (fake_bin / entry.name).symlink_to(Path("/opt/realbin") / entry.name)
        script = fake_bin / "osascript"
        script.write_text(
            f"#!{PYTHON}\n"
            "import json, os, sys\n"
            "with open(os.environ['FAKE_NOTIFY_LOG'], 'a', encoding='utf-8') as log:\n"
            "    log.write(json.dumps(sys.argv[1:]) + '\\n')\n",
            encoding="utf-8",
        )
        script.chmod(0o700)
        return fake_bin

    def run_without_notifying(self, args, fake_bin, log):
        # Run with notify on while a stand-in osascript records the notification instead of showing one.
        bwrap = shutil.which("bwrap")
        self.assertIsNotNone(bwrap, "Bubblewrap is needed to capture notifications on Linux")
        command = [
            bwrap, "--ro-bind", "/", "/", "--tmpfs", "/opt", "--ro-bind", "/usr/bin", "/opt/realbin",
            "--ro-bind", str(fake_bin), "/usr/bin", "--bind", "/tmp", "/tmp",
            "--bind", str(self.root), str(self.root), "--dev", "/dev", "--proc", "/proc",
            "--", str(self.binary), *args, "--config", str(self.old_config),
        ]
        run = subprocess.run(command, env={**self.env, "FAKE_NOTIFY_LOG": str(log)},
                             cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=60)
        self.assert_originals_unchanged()
        return run

    @LINUX_ONLY
    def test_default_placed_report_and_notification_are_unchanged(self):
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config["notify"] = True
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        fake_bin = self.fake_osascript()
        log = self.root / "notifications.jsonl"

        run = self.run_without_notifying(["run"], fake_bin, log)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        report = self.recordings / (self.recording.stem + ".html")
        self.assertTrue(report.is_file(), run.stdout + run.stderr)
        self.assertEqual(report.read_text(encoding="utf-8"), "<p>Standard generator: Remote fixture.</p>\n")

        second = self.add_recording("2026-01-02_11-00-00_GoogleMeet.mp4")
        run = self.run_without_notifying(["run-one", second.name], fake_bin, log)
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        second_report = self.recordings / (second.stem + ".html")
        self.assertTrue(second_report.is_file(), run.stdout + run.stderr)
        self.assertEqual(second_report.read_text(encoding="utf-8"),
                         "<p>Standard generator: Remote fixture.</p>\n")
        self.assertEqual([path.name for path in self.recordings.iterdir() if path.name.startswith(".mmr-")], [])

        notices = [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines()]
        prefix = ["-e", "on run argv", "-e",
                  "display notification (item 2 of argv) with title (item 1 of argv)", "-e", "end run"]
        self.assertEqual(notices, [
            [*prefix, "Minutes ready", f"{self.recording.name} → {report.name}"],
            [*prefix, "Minutes ready", f"{second.name} → {second_report.name}"],
        ])

    def test_recording_command_refuses_notifications_that_are_not_off(self):
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config["notify"] = True
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        with self.assertRaises(AssertionError):
            run_built_program([self.binary, "run", "--config", str(self.old_config)],
                              env=self.env, cwd=self.home, text=True, encoding="utf-8",
                              capture_output=True, timeout=60)
        self.assertFalse(self.fixture_events.exists())

    def stage_counts(self):
        events = self.fixture_events.read_text().splitlines() if self.fixture_events.exists() else []
        return Counter(event for event in events if event != "standard load_config")

    def claude_calls(self):
        return self.stage_counts().get("stub Claude", 0)

    def asr_calls(self):
        path = self.home / "asr-arguments.jsonl"
        if not path.exists():
            return []
        return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]

    def write_processing(self, text):
        self.old_config.with_name("processing.toml").write_text(text, encoding="utf-8")

    def enable_windows_stage2(self):
        """Installs a temporary test profile, runtime record and grants for Windows generation."""
        assert IS_WINDOWS
        import uuid
        name = f"MeetingMinutesRunner.Test.verify.{os.getpid()}.{uuid.uuid4().hex[:12]}"
        sid = create_test_profile(name)
        self.addCleanup(delete_test_profile, name)
        support = self.home / "AppData/Local/MeetingMinutesRunner"
        skill = support / "meeting-report"
        self.assertTrue(skill.is_dir())
        layout = self.stage2_runtime()
        confined = support / "confined" / layout["revision"]
        confined.mkdir(parents=True, exist_ok=True)
        manifest = {"schema": 1, "runner_version": windows_runner_version(), "layout": layout}
        (confined / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
        record = {"passed": True, "runner_version": windows_runner_version(),
                  "windows_build": windows_build_string()}
        (support / "self-check.json").write_text(json.dumps(record), encoding="utf-8")
        grant_read_with_icacls(skill, sid)
        grant_read_with_icacls(Path(layout["python_base"]).parent, sid)
        script = self.root / "stage2-claude-standin.py"
        script.write_text(FIXTURES.replace("FIXTURE_MODE(sys.argv[1:])", "fake_claude(sys.argv[1:])"),
                          encoding="utf-8")
        self.env.update({
            "MMR_TEST_PROFILE": name,
            "MMR_SCRIPT_LAUNCHER_PYTHON": str(PYTHON),
            "MMR_SCRIPT_LAUNCHER_TARGET": str(script),
        })
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config["generate"] = True
        config["claude"] = self.script_launcher
        self.old_config.write_text(json.dumps(config), encoding="utf-8")

    def reset_standin_calls(self):
        if self.standin_calls.exists():
            self.standin_calls.unlink()

    def standin_call_lines(self):
        if not self.standin_calls.exists():
            return []
        return [line for line in self.standin_calls.read_text(encoding="utf-8").splitlines() if line]

    def discovery_env(self, path=None, **values):
        env = {
            **self.env,
            "MMR_STANDIN_CALLS": str(self.standin_calls),
            "MMR_STANDIN_MODE": "ok",
        }
        if path is not None:
            env["MMR_STANDIN_PATH"] = str(path)
        env.update(values)
        return env

    def discovery_config(self, name="discovery.json", **changes):
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config.pop("recordings", None)
        config.pop("meeting_assistant", None)
        config["meeting_assistant"] = str(self.standin)
        config["state_file"] = str(self.root / f"{name}.state.json")
        config["jobs_dir"] = str(self.root / f"{name}.jobs")
        config["lock_file"] = str(self.root / f"{name}.lock")
        config["staging_dir"] = str(self.root / f"{name}.staging")
        config["log_dir"] = str(self.root / f"{name}.logs")
        config["generate"] = False
        config["notify"] = False
        config.update(changes)
        path = self.root / name
        path.write_text(json.dumps(config), encoding="utf-8")
        return path

    def generate_file(self, name, content):
        path = self.old_config.with_name(name)
        if isinstance(content, bytes):
            path.write_bytes(content)
        else:
            path.write_text(content, encoding="utf-8")
        return path

    def generation_stage_counts(self):
        return {"standard transcribe": 1, "stub ASR": 2, "standard generate": 1,
                "stub Claude": 1, "standard destination": 1}

    def clear_asr_calls(self):
        path = self.home / "asr-arguments.jsonl"
        if path.exists():
            path.unlink()

    def transcription_only_config(self):
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config["generate"] = False
        self.old_config.write_text(json.dumps(config), encoding="utf-8")

    def expected_asr(self, recording, extra):
        job = f"<ROOT>/jobs/.processing-v1/{recording.stem}"
        return [
            [f"{job}/participants.wav", "--diarize", *extra, "--out",
             f"{job}/attempt-<TMP>/output/asr_participants.json"],
            [f"{job}/me.wav", "--diarize", *extra, "--gate-dbfs", "-58",
             "--remote", f"{job}/attempt-<TMP>/output/asr_participants.json",
             "--out", f"{job}/attempt-<TMP>/output/asr_me.json"],
        ]

    def asr_options(self, recording, settings_text):
        self.write_processing(settings_text)
        self.clear_asr_calls()
        self.run_cli(recording.name)
        return [self.normalize_asr_call(call) for call in self.asr_calls()]

    def normalize_asr_call(self, options):
        root = str(self.root)
        normalized = []
        for option in options:
            text = str(option)
            if text == root or text.startswith(root + os.sep):
                text = "<ROOT>" + text[len(root):].replace(os.sep, "/")
            text = re.sub(r"attempt-\d+-\d+-\d+", "attempt-<TMP>", text)
            normalized.append(text)
        return normalized

    def check_report(self, *replacements):
        replaced = set(replacements)
        if replaced:
            self.configure(*replacements)
        diagnostics = self.run_cli()
        use_text = "generate" in replaced
        suffix = ".txt" if use_text else ".html"
        target = (self.archive / ("minutes" + suffix) if "destination" in replaced
                  else self.recording.with_suffix(suffix))
        transcription = "Replacement transcription." if "transcribe" in replaced else "Remote fixture."
        expected = (f"Replacement generator: {transcription}\n" if use_text
                    else f"<p>Standard generator: {transcription}</p>\n")
        self.assertTrue(target.is_file(), diagnostics)
        self.assertEqual(target.read_text(), expected)
        counts = {}
        for stage in {"transcribe", "generate", "destination"} - replaced:
            counts["standard " + stage] = 1
        if "transcribe" not in replaced:
            counts["stub ASR"] = 2
        if "generate" not in replaced:
            counts["stub Claude"] = 1
        self.assertEqual(self.stage_counts(), counts)
        return target

    def test_default_asr_arguments_are_unchanged(self):
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config["generate"] = False
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        self.run_cli()
        calls = [self.normalize_asr_call(call) for call in self.asr_calls()]
        job = "<ROOT>/jobs/.processing-v1/2026-01-02_10-00-00_GoogleMeet"
        self.assertEqual(calls, [
            [f"{job}/participants.wav", "--diarize", "--out",
             f"{job}/attempt-<TMP>/output/asr_participants.json"],
            [f"{job}/me.wav", "--diarize", "--gate-dbfs", "-58",
             "--remote", f"{job}/attempt-<TMP>/output/asr_participants.json",
             "--out", f"{job}/attempt-<TMP>/output/asr_me.json"],
        ])

    def test_transcription_settings_each_change_only_their_own_options(self):
        self.transcription_only_config()
        cases = [
            ("2026-01-02_11-00-00_GoogleMeet.mp4",
             '[transcribe.settings]\nengine = "cohere"\n', ["--engine", "cohere"]),
            ("2026-01-02_12-00-00_GoogleMeet.mp4",
             '[transcribe.settings]\ndiarizer = "pyannote"\n', ["--diarizer", "pyannote"]),
            ("2026-01-02_13-00-00_GoogleMeet.mp4",
             '[transcribe.settings]\nlanguages = ["fr"]\n', ["--language", "fr"]),
            ("2026-01-02_14-00-00_GoogleMeet.mp4",
             '[transcribe.settings]\nlanguages = ["en", "ja"]\n', ["--languages", "en,ja"]),
            ("2026-01-02_15-00-00_GoogleMeet.mp4",
             '[transcribe.settings]\nengine = "reazon"\nlanguages = ["ja"]\n', ["--engine", "reazon"]),
            ("2026-01-02_16-00-00_GoogleMeet.mp4",
             '[transcribe.settings]\nengine = "cohere"\ndiarizer = "nemotron"\nlanguages = ["ja", "en"]\n',
             ["--engine", "cohere", "--diarizer", "nemotron", "--languages", "ja,en"]),
        ]
        for filename, body, extra in cases:
            with self.subTest(filename):
                recording = self.add_recording(filename)
                self.assertEqual(self.asr_options(recording, body), self.expected_asr(recording, extra))

    def test_invalid_transcription_settings_are_refused_before_audio_with_no_attempt(self):
        self.transcription_only_config()
        cases = [
            ("unknown key", '[transcribe.settings]\ntempo = "fast"\n', ["transcribe", "tempo"]),
            ("unknown engine", '[transcribe.settings]\nengine = "whisper"\n',
             ["transcribe", "engine", "whisper"]),
            ("unknown diarizer", '[transcribe.settings]\ndiarizer = "deep"\n',
             ["transcribe", "diarizer", "deep"]),
            ("empty languages", '[transcribe.settings]\nlanguages = []\n', ["transcribe", "languages"]),
            ("duplicate languages", '[transcribe.settings]\nlanguages = ["ja", "ja"]\n',
             ["transcribe", "languages"]),
            ("uppercase language", '[transcribe.settings]\nlanguages = ["JA"]\n',
             ["transcribe", "languages"]),
            ("unknown singleton language", '[transcribe.settings]\nlanguages = ["xx"]\n',
             ["transcribe", "languages", "xx"]),
            ("multiple languages outside detection", '[transcribe.settings]\nlanguages = ["ja", "fr"]\n',
             ["transcribe", "languages", "fr"]),
            ("reazon other language", '[transcribe.settings]\nengine = "reazon"\nlanguages = ["en"]\n',
             ["transcribe", "languages"]),
            ("reazon multiple languages",
             '[transcribe.settings]\nengine = "reazon"\nlanguages = ["ja", "en"]\n',
             ["transcribe", "languages"]),
        ]
        for name, body, expected in cases:
            with self.subTest(name):
                if self.fixture_events.exists():
                    self.fixture_events.unlink()
                self.write_processing(body)
                run = run_built_program([self.binary, "run", "-v", "--config", str(self.old_config)],
                                        env=self.env, cwd=self.home, text=True, encoding="utf-8",
                                        capture_output=True, timeout=60)
                output = run.stdout + run.stderr
                self.assertNotEqual(run.returncode, 0, output)
                for part in expected:
                    self.assertIn(part, output)
                self.assertEqual(self.stage_counts(), {})
                self.assertFalse((self.root / "state.json").exists())
                self.assertFalse((self.root / "jobs").exists())
                self.assert_originals_unchanged()

    @UNIX_ONLY
    def test_generate_instructions_are_copied_and_named_in_the_prompt(self):
        self.generate_file("instructions.md", "Write the minutes with CUSTOM INSTRUCTION MARKER.\n")
        self.write_processing('[generate.settings]\ninstructions = "./instructions.md"\n')
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".html")
        self.assertTrue(report.is_file(), diagnostics)
        body = report.read_text(encoding="utf-8")
        self.assertIn("CUSTOM INSTRUCTION MARKER", body)
        self.assertIn("tab-minutes", body)
        self.assertEqual(self.stage_counts(), self.generation_stage_counts())

    @UNIX_ONLY
    def test_generate_custom_template_is_copied_and_named_in_the_prompt(self):
        template = self.generate_file(
            "custom.html",
            "<!doctype html><html><head><title>{{TITLE}}</title>"
            "<meta name=\"fixture-template\" content=\"CUSTOM TEMPLATE MARKER\"></head>"
            "<body><header>{{SUBTITLE}}</header><main>{{MINUTES_BODY}}</main>"
            "<footer>{{TRANSCRIPT_BODY}}</footer></body></html>\n",
        )
        self.write_processing('[generate.settings]\ntemplate = "./custom.html"\n')
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".html")
        self.assertTrue(report.is_file(), diagnostics)
        body = report.read_text(encoding="utf-8")
        self.assertIn("CUSTOM TEMPLATE MARKER", body)
        self.assertIn("Fixture meeting", body)
        self.assertIn("Fixture metadata", body)
        self.assertIn("Standard generator: Remote fixture.", body)
        self.assertIn("Remote fixture.", body)
        self.assertIn("Microphone fixture.", body)
        self.assertNotIn("tab-minutes", body)
        self.assertTrue(template.is_file())
        self.assertEqual(self.stage_counts(), self.generation_stage_counts())

    @UNIX_ONLY
    def test_generate_markdown_writes_report_md_and_places_it(self):
        self.write_processing('[generate.settings]\nformat = "markdown"\n')
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".md")
        self.assertTrue(report.is_file(), diagnostics)
        self.assertFalse(self.recording.with_suffix(".html").exists())
        text = report.read_text(encoding="utf-8")
        self.assertTrue(text.startswith("# Fixture meeting\n\n"), text[:80])
        self.assertEqual(sum(line.startswith("# ") for line in text.splitlines()), 1)
        self.assertIn("Fixture metadata", text)
        self.assertIn("## Fixture narrative", text)
        self.assertIn("Standard generator: Remote fixture.", text)
        self.assertIn("## Transcript", text)
        transcript = text.split("## Transcript\n", 1)[1]
        turns = [line for line in transcript.splitlines() if line.startswith("- ")]
        self.assertEqual(len(turns), 2, transcript)
        self.assertIn("Remote fixture.", turns[0])
        self.assertIn("Microphone fixture.", turns[1])
        self.assertIn("Remote Speaker", turns[0])
        self.assertIn("Fixture operator", turns[1])
        self.assertNotIn("<section", text)
        self.assertNotIn("<p>", text)
        self.assertEqual(self.stage_counts(), self.generation_stage_counts())

    @UNIX_ONLY
    def test_generate_instructions_and_template_work_together(self):
        self.generate_file("instructions.md", "Write the minutes with COMBINED INSTRUCTION MARKER.\n")
        self.generate_file(
            "custom.html",
            "<!doctype html><html><head><title>{{TITLE}}</title>"
            "<meta name=\"fixture-template\" content=\"COMBINED TEMPLATE MARKER\"></head>"
            "<body><main>{{MINUTES_BODY}}</main><footer>{{TRANSCRIPT_BODY}}</footer></body></html>\n",
        )
        self.write_processing(
            '[generate.settings]\ninstructions = "./instructions.md"\ntemplate = "./custom.html"\n'
        )
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".html")
        self.assertTrue(report.is_file(), diagnostics)
        body = report.read_text(encoding="utf-8")
        self.assertIn("COMBINED INSTRUCTION MARKER", body)
        self.assertIn("COMBINED TEMPLATE MARKER", body)
        self.assertNotIn("tab-minutes", body)
        self.assertEqual(self.stage_counts(), self.generation_stage_counts())

    @UNIX_ONLY
    def test_generate_instructions_and_markdown_work_together(self):
        self.generate_file("instructions.md", "Write the minutes with MARKDOWN INSTRUCTION MARKER.\n")
        self.write_processing(
            '[generate.settings]\ninstructions = "./instructions.md"\nformat = "markdown"\n'
        )
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".md")
        self.assertTrue(report.is_file(), diagnostics)
        self.assertFalse(self.recording.with_suffix(".html").exists())
        text = report.read_text(encoding="utf-8")
        self.assertIn("MARKDOWN INSTRUCTION MARKER", text)
        self.assertTrue(text.startswith("# Fixture meeting\n\n"), text[:80])
        self.assertEqual(self.stage_counts(), self.generation_stage_counts())

    def test_invalid_generate_settings_are_refused_before_claude_with_no_attempt(self):
        self.generate_file("instructions.md", "Valid instructions.\n")
        self.generate_file("valid.html", "<html>{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}</html>")
        self.generate_file("empty.md", b"")
        self.generate_file("binary.md", b"\xff\xfe\xff")
        self.generate_file("large.md", b"a" * (1024 * 1024 + 1))
        directory = self.old_config.with_name("template-dir")
        directory.mkdir()
        self.generate_file("missing-minutes.html", "{{TRANSCRIPT_BODY}}")
        self.generate_file("duplicate-minutes.html", "{{MINUTES_BODY}}{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}")
        self.generate_file("missing-transcript.html", "{{MINUTES_BODY}}")
        self.generate_file("unknown-token.html", "{{TITLE}}{{UNKNOWN_TOKEN}}{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}")
        cases = [
            ("unknown key", '[generate.settings]\ntone = "brief"\n', ["generate", "tone"]),
            ("unknown format", '[generate.settings]\nformat = "pdf"\n', ["generate", "format", "pdf"]),
            ("markdown with template",
             '[generate.settings]\nformat = "markdown"\ntemplate = "./valid.html"\n',
             ["generate.settings.template", "markdown", "html"]),
            ("missing instructions", '[generate.settings]\ninstructions = "./missing.md"\n',
             ["generate.settings.instructions", "missing.md"]),
            ("missing template", '[generate.settings]\ntemplate = "./missing.html"\n',
             ["generate.settings.template", "missing.html"]),
            ("empty instructions", '[generate.settings]\ninstructions = "./empty.md"\n',
             ["generate.settings.instructions", "empty.md"]),
            ("non-utf8 instructions", '[generate.settings]\ninstructions = "./binary.md"\n',
             ["generate.settings.instructions", "UTF-8"]),
            ("oversized instructions", '[generate.settings]\ninstructions = "./large.md"\n',
             ["generate.settings.instructions", "1 MiB"]),
            ("directory template", '[generate.settings]\ntemplate = "./template-dir"\n',
             ["generate.settings.template", "template-dir"]),
            ("missing minutes token", '[generate.settings]\ntemplate = "./missing-minutes.html"\n',
             ["generate.settings.template", "MINUTES_BODY"]),
            ("duplicate minutes token", '[generate.settings]\ntemplate = "./duplicate-minutes.html"\n',
             ["generate.settings.template", "MINUTES_BODY"]),
            ("missing transcript token", '[generate.settings]\ntemplate = "./missing-transcript.html"\n',
             ["generate.settings.template", "TRANSCRIPT_BODY"]),
            ("unknown placeholder", '[generate.settings]\ntemplate = "./unknown-token.html"\n',
             ["generate.settings.template", "UNKNOWN_TOKEN"]),
        ]
        for name, body, expected in cases:
            with self.subTest(name):
                if self.fixture_events.exists():
                    self.fixture_events.unlink()
                self.write_processing(body)
                run = run_built_program([self.binary, "run", "-v", "--config", str(self.old_config)],
                                        env=self.env, cwd=self.home, text=True, encoding="utf-8",
                                        capture_output=True, timeout=60)
                output = run.stdout + run.stderr
                self.assertNotEqual(run.returncode, 0, output)
                for part in expected:
                    self.assertIn(part, output)
                self.assertEqual(self.stage_counts(), {})
                self.assertFalse((self.root / "state.json").exists())
                self.assertFalse((self.root / "jobs").exists())
                self.assert_originals_unchanged()

    @UNIX_ONLY
    def test_custom_transcription_script_reads_only_granted_files_and_folders(self):
        grants = self.root / "read-grants"
        grants.mkdir()
        granted_file = grants / "granted.txt"
        granted_file.write_text("granted file\n", encoding="utf-8")
        denied_file = grants / "other.txt"
        denied_file.write_text("denied file\n", encoding="utf-8")
        granted_dir = grants / "models"
        granted_dir.mkdir()
        (granted_dir / "model.bin").write_text("model data\n", encoding="utf-8")
        denied_dir = grants / "other-models"
        denied_dir.mkdir()
        (denied_dir / "secret.bin").write_text("secret data\n", encoding="utf-8")
        check = {
            "file": str(granted_file), "file_text": "granted file\n",
            "directory": str(granted_dir), "file_name": "model.bin", "directory_text": "model data\n",
            "denied_file": str(denied_file),
            "denied_directory": str(denied_dir), "denied_name": "secret.bin",
        }
        script_path = self.old_config.with_name("transcribe-read-fixture")
        executable(script_path, "custom_stage()", "/usr/bin/env python3")
        relative_models = os.path.relpath(granted_dir, self.old_config.parent)
        self.write_processing(
            f"[transcribe]\nscript = {json.dumps(str(script_path))}\n"
            f"read = [{json.dumps(str(granted_file))}, {json.dumps(relative_models)}]\n\n"
            f"[transcribe.settings]\nread_grant_check = {json.dumps(json.dumps(check))}\n"
        )
        self.run_cli()
        self.assertEqual(granted_file.read_text(encoding="utf-8"), "granted file\n")
        self.assertEqual((granted_dir / "model.bin").read_text(encoding="utf-8"), "model data\n")
        self.assertFalse((granted_dir / "new.txt").exists())
        transcript = self.root / "jobs" / ".processing-v1" / self.recording.stem / "asr" / "transcript.json"
        self.assertTrue(transcript.is_file())

    @UNIX_ONLY
    def test_unusable_read_grants_are_refused_before_audio(self):
        granted = self.root / "read-grant-file"
        granted.write_text("grant", encoding="utf-8")
        script_path = self.old_config.with_name("transcribe-read-fixture")
        executable(script_path, "custom_stage()", "/usr/bin/env python3")
        jobs = self.root / "jobs"
        jobs.mkdir()
        cases = [
            ("read without script", f"[transcribe]\nread = [{json.dumps(str(granted))}]\n",
             ["transcribe", "read"]),
            ("missing path",
             f"[transcribe]\nscript = {json.dumps(str(script_path))}\n"
             f"read = [{json.dumps(str(self.root / 'missing'))}]\n",
             ["transcribe.read"]),
            ("system root",
             f"[transcribe]\nscript = {json.dumps(str(script_path))}\nread = [\"/etc/passwd\"]\n",
             ["transcribe.read", "system"]),
            ("writable output overlap",
             f"[transcribe]\nscript = {json.dumps(str(script_path))}\nread = [{json.dumps(str(jobs))}]\n",
             ["transcribe.read", "output"]),
        ]
        for name, body, expected in cases:
            with self.subTest(name):
                if self.fixture_events.exists():
                    self.fixture_events.unlink()
                self.write_processing(body)
                run = run_built_program([self.binary, "run", "-v", "--config", str(self.old_config)],
                                        env=self.env, cwd=self.home, text=True, encoding="utf-8",
                                        capture_output=True, timeout=60)
                output = run.stdout + run.stderr
                self.assertNotEqual(run.returncode, 0, output)
                for part in expected:
                    self.assertIn(part, output)
                self.assertEqual(self.stage_counts(), {})
                self.assertFalse((self.root / "state.json").exists())
                self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_read_grant_is_refused_before_the_recording_is_touched(self):
        grants = self.root / "read-grants"
        grants.mkdir()
        missing = grants / "missing.txt"
        script_path = self.old_config.with_name("transcribe-fixture")
        executable(script_path, "custom_stage()", PYTHON)
        self.write_processing(
            f"[transcribe]\nscript = {json.dumps(str(script_path))}\nread = [{json.dumps(str(missing))}]\n"
        )
        if self.fixture_events.exists():
            self.fixture_events.unlink()
        run = run_built_program([self.binary, "run", "-v", "--config", str(self.old_config)],
                                env=self.env, cwd=self.home, text=True, encoding="utf-8",
                                capture_output=True, timeout=60)
        output = run.stdout + run.stderr
        self.assertNotEqual(run.returncode, 0, output)
        self.assertIn("transcribe.read", output)
        self.assertNotIn("stage 1", output)
        self.assertFalse((self.root / "jobs").exists())
        self.assertFalse((self.root / "state.json").exists())
        self.assertEqual(self.stage_counts(), {})
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_bundled_transcription_settings_work_on_windows(self):
        cases = [
            ("2026-01-02_11-00-00_GoogleMeet.mp4", '[transcribe.settings]\nengine = "reazon"\n',
             ["--engine", "reazon"]),
            ("2026-01-02_12-00-00_GoogleMeet.mp4", '[transcribe.settings]\ndiarizer = "pyannote"\n',
             ["--diarizer", "pyannote"]),
            ("2026-01-02_13-00-00_GoogleMeet.mp4", '[transcribe.settings]\nlanguages = ["ja"]\n',
             ["--language", "ja"]),
            ("2026-01-02_14-00-00_GoogleMeet.mp4", '[transcribe.settings]\nlanguages = ["en", "ja"]\n',
             ["--languages", "en,ja"]),
            ("2026-01-02_15-00-00_GoogleMeet.mp4",
             '[transcribe.settings]\nengine = "reazon"\nlanguages = ["ja"]\n', ["--engine", "reazon"]),
        ]
        for filename, body, extra in cases:
            with self.subTest(filename):
                recording = self.add_recording(filename)
                self.write_processing(body)
                self.clear_asr_calls()
                self.run_cli(recording.name)
                calls = [self.normalize_asr_call(call) for call in self.asr_calls()]
                self.assertEqual(calls, self.expected_asr(recording, extra))
                transcript = self.root / "jobs" / ".processing-v1" / recording.stem / "asr" / "transcript.json"
                self.assertTrue(transcript.is_file())

    @WINDOWS_ONLY
    def test_bundled_generate_settings_are_checked_and_unused_on_windows(self):
        self.generate_file("instructions.md", "Custom generation instructions.\n")
        self.generate_file("custom.html", "<html>{{MINUTES_BODY}}{{TRANSCRIPT_BODY}}</html>")
        self.write_processing(
            '[generate.settings]\ninstructions = "./instructions.md"\nformat = "html"\n'
            'template = "./custom.html"\n'
        )
        diagnostics = self.run_cli()
        job = self.root / "jobs" / ".processing-v1" / self.recording.stem
        transcript = job / "asr" / "transcript.json"
        self.assertTrue(transcript.is_file(), diagnostics)
        self.assertFalse(self.recording.with_suffix(".html").exists())
        self.assertFalse(self.recording.with_suffix(".md").exists())
        self.assertEqual(self.stage_counts(), {"standard transcribe": 1, "stub ASR": 2})
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_bundled_destination_settings_are_checked_and_unused_on_windows(self):
        self.bundled_destination(path="{year}/{app}/{stem}{suffix}", copy_recording=True)
        diagnostics = self.run_cli()
        job = self.root / "jobs" / ".processing-v1" / self.recording.stem
        self.assertTrue((job / "asr" / "transcript.json").is_file(), diagnostics)
        self.assertFalse(self.recording.with_suffix(".html").exists())
        self.assertEqual(list(self.archive.iterdir()), [])
        self.assertEqual(self.stage_counts(), {"standard transcribe": 1, "stub ASR": 2})
        self.assert_originals_unchanged()
        before = self.stage_counts()
        self.write_processing('[destination.settings]\npath = "{bogus}"\n')
        refused = self.invoke_cli()
        self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
        self.assertIn("destination.settings.path", refused.stdout + refused.stderr)
        self.assertEqual(self.stage_counts(), before)

    @UNIX_ONLY
    def test_default_and_already_processed_adjacent_html(self):
        report = self.check_report()
        counts = self.stage_counts()
        report.write_text("existing report\n", encoding="utf-8")
        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(report.read_text(), "existing report\n")

    @UNIX_ONLY
    def test_standard_asr_can_write_files_larger_than_the_artifact_cap(self):
        (self.home / "check-asr-file-limit").touch()
        self.check_report()

    @UNIX_ONLY
    def test_transcription_only_then_enable_generation(self):
        config = json.loads(self.old_config.read_text())
        config["generate"] = False
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        self.run_cli()
        job = self.root / "jobs" / ".processing-v1" / self.recording.stem
        transcript = job / "asr" / "transcript.json"
        self.assertTrue(transcript.is_file())
        self.assertEqual(json.loads(transcript.read_text())["version"], 1)
        counts = {"standard transcribe": 1, "stub ASR": 2}
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(list(job.rglob("*.wav")), [])
        self.assertFalse(self.recording.with_suffix(".html").exists())

        status = self.status_output()
        self.assertIn(f"transcribed {transcript}", status)
        self.assertNotIn("generation requires run-one", status)
        self.assertNotIn("generation disabled", status)
        diagnostics = self.run_cli(str(self.recording))
        self.assertIn(f"transcribed {transcript}", diagnostics)
        self.assertNotIn("generation requires run-one", diagnostics)
        self.assertNotIn("generation disabled", diagnostics)
        self.assertNotIn("stub Claude", self.stage_counts())
        self.assertEqual(self.stage_counts(), counts)

        # Rewrite the entry as 460dbd6 wrote it: a minutes entry with no generation intent.
        state_file = self.root / "state.json"
        saved = json.loads(state_file.read_text(encoding="utf-8"))
        entry = saved["recordings"][self.recording.name]
        old_entry = {key: entry[key] for key in (
            "status", "size", "mtime", "attempts", "running", "reason", "probe"
        ) if key in entry}
        self.assertEqual(old_entry["status"], "minutes")
        self.assertNotIn("manual_minutes", old_entry)
        saved["recordings"][self.recording.name] = old_entry
        state_file.write_text(json.dumps(saved, ensure_ascii=False), encoding="utf-8")
        before = state_file.read_text(encoding="utf-8")

        del config["generate"]
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        self.assertIn(f"transcribed {transcript}; generation requires run-one", self.status_output())
        self.assertEqual(state_file.read_text(encoding="utf-8"), before)

        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertFalse(self.recording.with_suffix(".html").exists())
        migrated = json.loads(state_file.read_text(encoding="utf-8"))["recordings"][self.recording.name]
        self.assertIs(migrated["manual_minutes"], True)
        status = self.status_output()
        self.assertIn(f"transcribed {transcript}; generation requires run-one", status)
        self.assertNotIn("generation disabled", status)

        # A recording delivered after the switch gets minutes; the old one stays waiting.
        new_recording = self.add_recording("2026-01-02_11-00-00_GoogleMeet.mp4")
        self.run_cli()
        self.assertFalse(self.recording.with_suffix(".html").exists())
        new_report = new_recording.with_suffix(".html")
        self.assertTrue(new_report.is_file())
        self.assertEqual(new_report.read_text(), "<p>Standard generator: Remote fixture.</p>\n")
        self.assertEqual(self.stage_counts(), {
            "standard transcribe": 2, "stub ASR": 4,
            "standard generate": 1, "stub Claude": 1, "standard destination": 1,
        })

        # run-one makes the old one's minutes from its kept transcript without transcribing again.
        diagnostics = self.run_cli(str(self.recording))
        report = self.recording.with_suffix(".html")
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(report.read_text(), "<p>Standard generator: Remote fixture.</p>\n")
        self.assertIn("report placed", diagnostics)
        self.assertEqual(self.stage_counts(), {
            "standard transcribe": 2, "stub ASR": 4,
            "standard generate": 2, "stub Claude": 2, "standard destination": 2,
        })

    @UNIX_ONLY
    def test_replacement_transcribe_only(self):
        self.check_report("transcribe")

    @UNIX_ONLY
    def test_replacement_generate_only(self):
        self.check_report("generate")

    @UNIX_ONLY
    def test_replacement_destination_only_and_already_processed(self):
        report = self.check_report("destination")
        counts = self.stage_counts()
        original = report.read_bytes()
        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(report.read_bytes(), original)

    @UNIX_ONLY
    def test_deleted_custom_report_is_made_again_only_by_redo(self):
        report = self.check_report("destination")
        original = report.read_bytes()
        counts = self.stage_counts()
        report.unlink()
        self.configure("destination", destination={"path": "diverted.html", "chooser_must_not_run": True})

        diagnostics = self.run_cli()
        self.assertNotIn("forbidden_reroute", diagnostics)
        self.assertFalse(report.exists())
        self.assertFalse((self.archive / "diverted.html").exists())
        self.assertEqual(self.stage_counts(), counts)
        self.assertIn("report missing", self.status_output())

        self.configure("destination", destination={"path": "diverted.html"})
        diagnostics = self.run_cli(str(self.recording), redo=True)
        new_report = self.archive / "diverted.html"
        self.assertTrue(new_report.is_file(), diagnostics)
        self.assertEqual(new_report.read_bytes(), original)
        self.assertFalse(report.exists())
        self.assertEqual(self.stage_counts()["stub Claude"], counts["stub Claude"] + 1)

    @UNIX_ONLY
    def test_repointed_destination_does_not_generate_again(self):
        old_archive = self.archive
        report = self.check_report("destination")
        counts = self.stage_counts()
        claude = self.claude_calls()
        self.assertEqual(claude, 1)
        self.assertIn("report placed", self.status_output())

        new_archive = self.root / "archive2"
        new_archive.mkdir()
        self.archive = new_archive
        self.configure("destination")
        diagnostics = self.run_cli()
        self.assertEqual(self.stage_counts(), counts, diagnostics)
        self.assertEqual(self.claude_calls(), claude)
        self.assertFalse((new_archive / "minutes.html").exists())
        self.assertTrue(report.is_file())
        self.assertIn("report placed", self.status_output())

        report.unlink()
        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(self.claude_calls(), claude)
        self.assertIn("report missing", self.status_output())
        self.assertEqual(old_archive, report.parent)

    @UNIX_ONLY
    def test_moved_custom_report_needs_redo_and_never_removes_it(self):
        report = self.check_report("destination")
        original = report.read_bytes()
        counts = self.stage_counts()
        claude = self.claude_calls()
        self.assertEqual(claude, 1)
        moved = self.root / "moved-minutes.html"
        report.rename(moved)

        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(self.claude_calls(), claude)
        self.assertFalse(report.exists())
        self.assertEqual(moved.read_bytes(), original)
        self.assertIn("report missing", self.status_output())

        diagnostics = self.run_cli(str(self.recording), redo=True)
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(report.read_bytes(), original)
        self.assertEqual(moved.read_bytes(), original)
        self.assertEqual(self.stage_counts()["stub Claude"], counts["stub Claude"] + 1)

        shown = self.run_cli(str(self.recording))
        self.assertIn("report placed", shown)
        self.assertIn("--redo", shown)
        before = self.stage_counts()
        refused = self.invoke_cli(str(self.recording), redo=True)
        self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
        self.assertEqual((refused.stdout + refused.stderr).count("the old report is still at"), 1)
        self.assertEqual(self.stage_counts(), before)
        self.assertEqual(report.read_bytes(), original)

        other = self.add_recording("2026-01-02_12-00-00_GoogleMeet.mp4")
        refused = self.invoke_cli(str(other), redo=True)
        self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
        self.assertEqual(self.stage_counts(), before)
        self.assertFalse(other.with_suffix(".html").exists())

        report.unlink()
        aside = self.root / "archive-aside"
        self.archive.rename(aside)
        refused = self.invoke_cli(str(self.recording), redo=True)
        self.assertNotEqual(refused.returncode, 0, refused.stdout + refused.stderr)
        self.assertEqual(self.stage_counts(), before)
        aside.rename(self.archive)
        diagnostics = self.run_cli(str(self.recording), redo=True)
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(self.stage_counts()["stub Claude"], before["stub Claude"] + 1)

    @UNIX_ONLY
    def test_switched_from_default_after_adopting_unknown_report_does_not_generate_again(self):
        report = self.recording.with_suffix(".html")
        report.write_text("existing report\n", encoding="utf-8")
        state_file = self.root / "state.json"
        self.assertFalse(state_file.exists())

        diagnostics = self.run_cli()
        self.assertEqual(self.stage_counts(), {}, diagnostics)
        self.assertEqual(self.claude_calls(), 0)
        self.assertEqual(report.read_text(encoding="utf-8"), "existing report\n")
        entry = json.loads(state_file.read_text(encoding="utf-8"))["recordings"][self.recording.name]
        self.assertEqual(entry["status"], "minutes")
        self.assertNotIn("placed", entry)
        self.assertEqual(entry["completed"]["destination"], "recordings")
        self.assertEqual(entry["completed"]["path"], report.name)
        self.assertIn("report placed", self.status_output())

        tidied = self.root / "tidied.html"
        report.rename(tidied)
        self.configure("destination")
        diagnostics = self.run_cli()
        self.assertEqual(self.stage_counts(), {}, diagnostics)
        self.assertEqual(self.claude_calls(), 0)
        self.assertFalse((self.archive / "minutes.html").exists())
        self.assertFalse(report.exists())
        self.assertEqual(tidied.read_text(encoding="utf-8"), "existing report\n")
        self.assertIn("report missing", self.status_output())

    @UNIX_ONLY
    def test_deleted_default_report_is_made_again(self):
        report = self.check_report()
        counts = self.stage_counts()
        report.unlink()
        diagnostics = self.run_cli()
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(report.read_text(), "<p>Standard generator: Remote fixture.</p>\n")
        after = self.stage_counts()
        self.assertEqual(after["stub Claude"], counts["stub Claude"] + 1)
        self.assertEqual(after.get("stub ASR"), counts.get("stub ASR"))
        self.assertEqual(after.get("standard transcribe"), counts.get("standard transcribe"))

    @UNIX_ONLY
    def test_unreachable_archive_root_waits_and_is_placed_when_it_returns(self):
        self.configure("destination")
        shutil.rmtree(self.archive)
        diagnostics = self.run_cli()
        counts = self.stage_counts()
        self.assertEqual(counts["stub Claude"], 1, diagnostics)
        self.assertFalse(self.archive.exists())
        state_file = self.root / "state.json"
        entry = json.loads(state_file.read_text(encoding="utf-8"))["recordings"][self.recording.name]
        self.assertEqual((entry["status"], entry["attempts"]), ("destination", 0))
        self.assertIn("delivery", entry)
        self.assertIn("artifact", entry["delivery"])
        self.assertEqual(entry["delivery"]["route"]["destination"], "archive")
        self.assertNotIn("placement", entry["delivery"])
        self.assertNotIn("completed", entry)

        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        entry = json.loads(state_file.read_text(encoding="utf-8"))["recordings"][self.recording.name]
        self.assertEqual((entry["status"], entry["attempts"]), ("destination", 0))

        self.archive.mkdir()
        diagnostics = self.run_cli()
        report = self.archive / "minutes.html"
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(report.read_text(), "<p>Standard generator: Remote fixture.</p>\n")
        after = self.stage_counts()
        self.assertEqual(after["stub Claude"], 1)
        self.assertEqual(after.get("stub ASR"), counts.get("stub ASR"))
        entry = json.loads(state_file.read_text(encoding="utf-8"))["recordings"][self.recording.name]
        self.assertEqual((entry["status"], entry["attempts"]), ("done", 0))
        self.assertEqual(entry["completed"]["destination"], "archive")
        self.assertEqual(entry["completed"]["root"], str(self.archive))
        self.assertEqual(entry["completed"]["path"], "minutes.html")
        self.assertIn("report placed", self.status_output())

    @UNIX_ONLY
    def test_460dbd6_state_file_is_read_and_upgraded_on_the_next_scan(self):
        report = self.check_report("destination")
        counts = self.stage_counts()
        state_file = self.root / "state.json"
        saved = json.loads(state_file.read_text(encoding="utf-8"))
        entry = saved["recordings"][self.recording.name]
        old_entry = {key: entry[key] for key in (
            "status", "size", "mtime", "attempts", "running", "reason", "probe", "placed"
        ) if key in entry}
        self.assertEqual(old_entry["status"], "done")
        self.assertEqual(old_entry["placed"]["destination"], "archive")
        saved["recordings"][self.recording.name] = old_entry
        state_file.write_text(json.dumps(saved, ensure_ascii=False), encoding="utf-8")

        before = state_file.read_text(encoding="utf-8")
        self.assertIn("report placed", self.status_output())
        self.assertEqual(state_file.read_text(encoding="utf-8"), before)

        diagnostics = self.run_cli()
        self.assertEqual(self.stage_counts(), counts, diagnostics)
        upgraded = json.loads(state_file.read_text(encoding="utf-8"))["recordings"][self.recording.name]
        self.assertEqual(upgraded["status"], "done")
        self.assertEqual(upgraded["placed"], old_entry["placed"])
        self.assertEqual(upgraded["completed"]["destination"], "archive")
        self.assertEqual(upgraded["completed"]["root"], str(self.archive))
        self.assertEqual(upgraded["completed"]["path"], "minutes.html")
        self.assertNotIn("at", upgraded["completed"])
        self.assertTrue(report.is_file())


    @UNIX_ONLY
    def test_pre_since_adopted_report_is_not_generated_after_deletion(self):
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config["since"] = "2026-06-01T00:00:00"
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        report = self.recording.with_suffix(".html")
        report.write_text("<p>made by hand</p>\n", encoding="utf-8")
        diagnostics = self.run_cli()
        self.assertEqual(self.stage_counts(), {}, diagnostics)
        self.assertEqual(self.claude_calls(), 0)

        report.unlink()
        diagnostics = self.run_cli()
        self.assertEqual(self.claude_calls(), 0, diagnostics)
        self.assertEqual(self.stage_counts(), {}, diagnostics)
        self.assertFalse(report.exists())
        entry = json.loads((self.root / "state.json").read_text(encoding="utf-8"))["recordings"][self.recording.name]
        self.assertEqual(entry["status"], "minutes")
        self.assertIn("completed", entry)
        self.assertIn("report missing", self.status_output())

    @UNIX_ONLY
    def test_held_completed_report_stays_held_when_its_cache_is_gone(self):
        report = self.recording.with_suffix(".html")
        diagnostics = self.run_cli()
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(self.claude_calls(), 1)
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        good_claude = config["claude"]
        failing = self.root / "failing-claude"
        failing.write_text(
            "#!/bin/sh\n"
            "echo stub Claude >> \"$HOME/fixture-events\"\n"
            "echo '{\"is_error\":true,\"subtype\":\"error_max_budget_usd\",\"total_cost_usd\":1}'\n"
            "exit 1\n",
            encoding="utf-8",
        )
        failing.chmod(0o700)
        config["claude"] = str(failing)
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        report.unlink()
        self.run_cli()
        entry = json.loads((self.root / "state.json").read_text(encoding="utf-8"))["recordings"][self.recording.name]
        self.assertEqual((entry["status"], entry["attempts"]), ("held", 1))
        self.assertIn("completed", entry)
        self.assertEqual(self.claude_calls(), 2)

        job = self.root / "jobs" / ".processing-v1" / self.recording.stem
        self.assertTrue(job.is_dir(), job)
        shutil.rmtree(job)
        config["claude"] = good_claude
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        self.run_cli()
        self.assertEqual(self.claude_calls(), 2)
        self.assertFalse(report.exists())
        entry = json.loads((self.root / "state.json").read_text(encoding="utf-8"))["recordings"][self.recording.name]
        self.assertEqual((entry["status"], entry["attempts"]), ("held", 1))
        self.assertIn("completed", entry)


    def test_recorder_discovery_asks_each_run_and_accepts_a_unicode_folder(self):
        self.reset_standin_calls()
        config = self.discovery_config("discovery-reask.json")
        first = self.root / "recordings 会議"
        run = run_built_program([self.binary, "run", "--config", str(config)],
                                env=self.discovery_env(first), cwd=self.home, text=True,
                                encoding="utf-8", capture_output=True, timeout=60)
        output = run.stdout + run.stderr
        self.assertEqual(run.returncode, 0, output)
        self.assertFalse(first.exists(), "the runner created an absent discovered folder")
        self.assertEqual(self.standin_call_lines(), ["--show-paths"])

        second = self.root / "recordings 日本語"
        second.mkdir()
        adopted = second / "2026-01-02_10-00-00_GoogleMeet.mp4"
        adopted.write_bytes(b"synthetic recording")
        (second / "2026-01-02_10-00-00_GoogleMeet.html").write_text("kept report\n", encoding="utf-8")
        run = run_built_program([self.binary, "run", "--config", str(config)],
                                env=self.discovery_env(second), cwd=self.home, text=True,
                                encoding="utf-8", capture_output=True, timeout=60)
        output = run.stdout + run.stderr
        self.assertEqual(run.returncode, 0, output)
        self.assertEqual(self.standin_call_lines(), ["--show-paths", "--show-paths"])
        state_path = self.root / "discovery-reask.json.state.json"
        entry = json.loads(state_path.read_text(encoding="utf-8"))["recordings"][adopted.name]
        self.assertEqual(entry["status"], "minutes")
        self.assertEqual(entry["completed"]["root"], str(second.resolve()))

        self.reset_standin_calls()
        status = run_built_program([self.binary, "status", "--config", str(config)],
                                   env=self.discovery_env(second), cwd=self.home, text=True,
                                   encoding="utf-8", capture_output=True, timeout=60)
        output = status.stdout + status.stderr
        self.assertEqual(status.returncode, 0, output)
        self.assertEqual(self.standin_call_lines(), ["--show-paths"])
        self.assertIn(adopted.name, output)
        self.assertIn("report placed", output)

        self.reset_standin_calls()
        other = second / "2026-01-02_11-00-00_GoogleMeet.mp4"
        other.write_bytes(b"synthetic recording 2")
        (second / "2026-01-02_11-00-00_GoogleMeet.html").write_text("another report\n", encoding="utf-8")
        one = run_built_program([self.binary, "run-one", other.name, "--config", str(config)],
                                env=self.discovery_env(second), cwd=self.home, text=True,
                                encoding="utf-8", capture_output=True, timeout=60)
        output = one.stdout + one.stderr
        self.assertEqual(one.returncode, 0, output)
        self.assertEqual(self.standin_call_lines(), ["--show-paths"])
        self.assertIn(other.name, output)
        entries = json.loads(state_path.read_text(encoding="utf-8"))["recordings"]
        self.assertIn(other.name, entries)

    def test_recorder_failures_stop_before_a_recording_gets_an_attempt(self):
        config_path = self.discovery_config("discovery-fail.json")
        config = json.loads(config_path.read_text(encoding="utf-8"))
        state_path = Path(config["state_file"])
        state = {"recordings": {self.recording.name: {
            "status": "transcribe", "size": 1, "mtime": 1.0, "attempts": 0,
            "running": None, "reason": "", "probe": {}
        }}}
        state_path.write_text(json.dumps(state), encoding="utf-8")
        before = state_path.read_bytes()
        cases = [
            ("malformed", {}, "invalid reply"),
            ("multiline", {}, "more than one line"),
            ("oversized", {}, "256 KiB"),
            ("nonzero", {}, "exited with 1"),
            ("timeout", {}, "did not finish within 5 s"),
            ("ok", {"MMR_STANDIN_VERSION": "2", "MMR_STANDIN_PATH": str(self.root)},
             "unsupported version 2"),
            ("ok", {"MMR_STANDIN_PATH": "relative-recordings"}, "invalid recordings folder"),
        ]
        for mode, extra, expected in cases:
            env = self.discovery_env(**{"MMR_STANDIN_MODE": mode, **extra})
            run = run_built_program([self.binary, "run", "-v", "--config", str(config_path)],
                                    env=env, cwd=self.home, text=True, encoding="utf-8",
                                    capture_output=True, timeout=30)
            output = run.stdout + run.stderr
            self.assertEqual(run.returncode, 1, f"{mode}: {output}")
            self.assertEqual(output.count("the runner did not start"), 1, f"{mode}: {output}")
            self.assertIn(expected, output, f"{mode}: {output}")
            self.assertEqual(state_path.read_bytes(), before, mode)
            self.assertFalse(Path(config["jobs_dir"]).exists(), mode)
            self.assertEqual(self.stage_counts(), {}, mode)
            log = (Path(config["log_dir"]) / "runner.log").read_text(encoding="utf-8")
            self.assertIn("the runner did not start", log, mode)

        status = run_built_program([self.binary, "status", "--config", str(config_path)],
                                   env=self.discovery_env(MMR_STANDIN_MODE="malformed"), cwd=self.home,
                                   text=True, encoding="utf-8", capture_output=True, timeout=30)
        output = status.stdout + status.stderr
        self.assertEqual(status.returncode, 1, output)
        self.assertIn("invalid reply", output)
        self.assertEqual(state_path.read_bytes(), before)

        self.reset_standin_calls()
        shadow_config = self.discovery_config("discovery-shadow.json", meeting_assistant="meeting-assistant")
        env = self.discovery_env()
        env["PATH"] = str(self.standin.parent) + os.pathsep + env.get("PATH", "")
        run = run_built_program([self.binary, "run", "--config", str(shadow_config)],
                                env=env, cwd=self.home, text=True, encoding="utf-8",
                                capture_output=True, timeout=30)
        output = run.stdout + run.stderr
        self.assertEqual(run.returncode, 1, output)
        self.assertIn("absolute", output)
        self.assertEqual(self.standin_call_lines(), [])

    def test_missing_recorder_hint_names_both_settings(self):
        config_path = self.discovery_config("discovery-missing.json")
        config = json.loads(config_path.read_text(encoding="utf-8"))
        config.pop("meeting_assistant", None)
        config_path.write_text(json.dumps(config), encoding="utf-8")
        for args in (["run", "--config", str(config_path)],
                     ["status", "--config", str(config_path)]):
            result = run_built_program([self.binary, *args], env=self.env, cwd=self.home,
                                       text=True, encoding="utf-8", capture_output=True, timeout=30)
            output = result.stdout + result.stderr
            self.assertEqual(result.returncode, 1, output)
            self.assertIn('set "recordings" in the settings', output)
            self.assertIn('"meeting_assistant" for a recorder elsewhere', output)

    def test_existing_recordings_wins_without_asking_the_standin(self):
        self.reset_standin_calls()
        config_path = self.root / "explicit-recordings.json"
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config["meeting_assistant"] = str(self.standin)
        config["generate"] = False
        config_path.write_text(json.dumps(config), encoding="utf-8")
        env = self.discovery_env(self.root / "recordings-should-not-be-used")
        status = run_built_program([self.binary, "status", "--config", str(config_path)],
                                   env=env, cwd=self.home, text=True, encoding="utf-8",
                                   capture_output=True, timeout=60)
        output = status.stdout + status.stderr
        self.assertEqual(status.returncode, 0, output)
        self.assertEqual(self.standin_call_lines(), [])

        report = self.recording.with_suffix(".html")
        report.write_text("existing report\n", encoding="utf-8")
        run = run_built_program([self.binary, "run", "--config", str(config_path)],
                                env=env, cwd=self.home, text=True, encoding="utf-8",
                                capture_output=True, timeout=60)
        output = run.stdout + run.stderr
        self.assertEqual(run.returncode, 0, output)
        self.assertEqual(self.standin_call_lines(), [])
        self.assertEqual(report.read_text(encoding="utf-8"), "existing report\n")
        self.assertEqual(self.stage_counts(), {})

        config["meeting_assistant"] = "not-an-absolute-program"
        config_path.write_text(json.dumps(config), encoding="utf-8")
        again = run_built_program([self.binary, "status", "--config", str(config_path)],
                                  env=env, cwd=self.home, text=True, encoding="utf-8",
                                  capture_output=True, timeout=60)
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)

    def test_settings_from_460dbd6_are_read(self):
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        self.assertIn("recordings", config)
        self.assertNotIn("meeting_assistant", config)
        status = run_built_program([self.binary, "status", "--config", str(self.old_config)],
                                   env=self.env, cwd=self.home, text=True, encoding="utf-8",
                                   capture_output=True, timeout=60)
        output = status.stdout + status.stderr
        self.assertEqual(status.returncode, 0, output)
        self.assertIn("recordings since", output)

    def test_recorder_names_are_taken_and_intermediates_and_other_files_are_not(self):
        folder = self.root / "recorder-names"
        folder.mkdir()
        labels = [
            "Zoom", "Web--Meet-Zoom", "a-b-c-d-e-f-g-h-i", "réunion", "Meeting",
            "会議", "Zoom-2", "Zoom_2", "Web.Meet_a-b",
        ]
        valid = [f"2026-01-02_10-00-00_{label}.mp4" for label in labels]
        for name in valid:
            (folder / name).write_bytes(b"synthetic recording")
            (folder / Path(name).with_suffix(".html")).write_text("existing report\n", encoding="utf-8")
        invalid = [
            "2026-01-02_10-00-00_GoogleMeet.merging.mp4",
            "2026-01-02_10-00-00_会議.merging.mp4",
            "2026-01-02_10-00-00_GoogleMeet.webm",
            "2026-01-02_10-00-00_GoogleMeet.MP4",
            "2026-01-02_10-00-00_.mp4",
            "2026-01-02_10-00-00_Zoom 2.mp4",
            "selftest.mp4",
        ]
        for name in invalid:
            (folder / name).write_bytes(b"not a recording")
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config.update({
            "recordings": str(folder),
            "generate": False,
            "state_file": str(self.root / "names-state.json"),
            "jobs_dir": str(self.root / "names-jobs"),
            "lock_file": str(self.root / "names.lock"),
            "staging_dir": str(self.root / "names-staging"),
            "log_dir": str(self.root / "names-logs"),
        })
        config_path = self.root / "names.json"
        config_path.write_text(json.dumps(config), encoding="utf-8")

        run = run_built_program([self.binary, "run", "--config", str(config_path)],
                                env=self.env, cwd=self.home, text=True, encoding="utf-8",
                                capture_output=True, timeout=60)
        output = run.stdout + run.stderr
        self.assertEqual(run.returncode, 0, output)
        state = json.loads(Path(config["state_file"]).read_text(encoding="utf-8"))["recordings"]
        for name in valid:
            self.assertIn(name, state, output)
            self.assertEqual(state[name]["status"], "minutes", name)
        for name in invalid:
            self.assertNotIn(name, state, name)
        self.assertEqual(self.stage_counts(), {})

        for name in valid:
            one = run_built_program([self.binary, "run-one", name, "--config", str(config_path)],
                                    env=self.env, cwd=self.home, text=True, encoding="utf-8",
                                    capture_output=True, timeout=60)
            output = one.stdout + one.stderr
            self.assertEqual(one.returncode, 0, f"{name}: {output}")
            self.assertIn(f"{name}: report placed", output)
        for name in invalid:
            one = run_built_program([self.binary, "run-one", name, "--config", str(config_path)],
                                    env=self.env, cwd=self.home, text=True, encoding="utf-8",
                                    capture_output=True, timeout=60)
            output = one.stdout + one.stderr
            self.assertEqual(one.returncode, 0, f"{name}: {output}")
            self.assertIn(f"{name}: not considered", output)
        self.assertEqual(self.stage_counts(), {})

    @UNIX_ONLY
    def test_recording_name_with_stage2_rule_characters_uses_safe_job_and_original_report_name(self):
        special = self.add_recording("2026-01-02_10-00-00_Team-(weekly),x.mp4")
        diagnostics = self.run_cli(special.name)
        report = special.with_suffix(".html")
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(report.read_text(encoding="utf-8"), "<p>Standard generator: Remote fixture.</p>\n")
        self.assertEqual(self.stage_counts(), self.generation_stage_counts())
        job_root = self.root / "jobs" / ".processing-v1"
        folders = [item for item in job_root.iterdir() if item.is_dir()]
        self.assertEqual(len(folders), 1, folders)
        name = folders[0].name
        self.assertFalse(any(character in name for character in "(),[]{}"), name)
        self.assertTrue(name.startswith("2026-01-02_10-00-00_Team--weekly--x-"), name)
        self.assertNotEqual(name, special.stem)

    @UNIX_ONLY
    def test_transcript_status_uses_the_safe_job_folder(self):
        self.transcription_only_config()
        special = self.add_recording("2026-01-02_10-00-00_Team-[plan],y.mp4")
        diagnostics = self.run_cli(special.name)
        job_root = self.root / "jobs" / ".processing-v1"
        folders = [item for item in job_root.iterdir() if item.is_dir()]
        self.assertEqual(len(folders), 1, folders)
        safe_name = folders[0].name
        self.assertFalse(any(character in safe_name for character in "(),[]{}"), safe_name)
        transcript = folders[0] / "asr" / "transcript.json"
        self.assertTrue(transcript.is_file(), diagnostics)
        status = self.status_output()
        self.assertIn(f"transcribed {transcript}", status)
        old_path = self.root / "jobs" / ".processing-v1" / special.stem / "asr" / "transcript.json"
        self.assertNotIn(str(old_path), status)

    @UNIX_ONLY
    def test_stage2_paths_with_permission_rule_characters_are_refused_before_claude_and_attempt(self):
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        python_source = Path(config["venv_python"])
        python_bad = self.root / "python(unsafe)"
        shutil.copy2(python_source, python_bad)
        python_bad.chmod(0o700)
        job_config = dict(config, jobs_dir=str(self.root / "jobs(unsafe)"),
                          state_file=str(self.root / "unsafe-job-state.json"),
                          lock_file=str(self.root / "unsafe-job.lock"),
                          staging_dir=str(self.root / "unsafe-job-staging"),
                          log_dir=str(self.root / "unsafe-job-logs"))
        python_config = dict(config, venv_python=str(python_bad),
                             state_file=str(self.root / "unsafe-python-state.json"),
                             lock_file=str(self.root / "unsafe-python.lock"),
                             staging_dir=str(self.root / "unsafe-python-staging"),
                             log_dir=str(self.root / "unsafe-python-logs"))
        for label, item in (("job", job_config), ("python", python_config)):
            with self.subTest(label):
                if self.fixture_events.exists():
                    self.fixture_events.unlink()
                config_path = self.root / f"unsafe-{label}.json"
                config_path.write_text(json.dumps(item), encoding="utf-8")
                run = run_built_program([self.binary, "run", "-v", "--config", str(config_path)],
                                        env=self.env, cwd=self.home, text=True, encoding="utf-8",
                                        capture_output=True, timeout=60)
                output = run.stdout + run.stderr
                self.assertNotEqual(run.returncode, 0, output)
                self.assertIn("stage 2", output)
                for character in "(),[]{}":
                    self.assertIn(character, output)
                self.assertEqual(self.stage_counts(), {})
                self.assertFalse(Path(item["state_file"]).exists(), output)
                self.assertFalse(Path(item["jobs_dir"]).exists(), output)

    @UNIX_ONLY
    def test_default_status_and_run_one_keep_main_text(self):
        report = self.check_report()
        status = self.status_output()
        line = next(line for line in status.splitlines() if line.startswith(self.recording.name + ":"))
        self.assertTrue(line.startswith(f"{self.recording.name}: report placed, attempts"), line)
        self.assertNotIn(" in recordings", line)
        shown = self.run_cli(str(self.recording))
        line = next(line for line in shown.splitlines() if line.startswith(self.recording.name + ":"))
        self.assertTrue(line.startswith(f"{self.recording.name}: report placed;"), line)

        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config["generate"] = False
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        report.unlink()
        transcript = self.root / "jobs" / ".processing-v1" / self.recording.stem / "asr" / "transcript.json"
        status = self.status_output()
        line = next(line for line in status.splitlines() if line.startswith(self.recording.name + ":"))
        self.assertIn(f"transcribed {transcript}", line)
        self.assertNotIn("report missing", line)
        shown = self.run_cli(str(self.recording))
        line = next(line for line in shown.splitlines() if line.startswith(self.recording.name + ":"))
        self.assertIn(f"transcribed {transcript}", line)
        self.assertNotIn("report missing", line)

    @UNIX_ONLY
    def test_status_prints_processing_error_as_main_did(self):
        self.check_report("destination")
        self.old_config.with_name("processing.toml").write_text("not = [valid toml\n", encoding="utf-8")
        status = self.status_output()
        self.assertIn("report location unavailable (", status)
        self.assertIn("processing.toml", status)
        self.assertIn(" in archive (minutes.html)", status)

    @UNIX_ONLY
    def test_documented_destination_example_publishes_under_an_existing_subdirectory(self):
        examples = ROOT / "docs/processing"
        example = shutil.copyfile(examples / "archive.py", self.old_config.with_name("archive.py"))
        example.chmod(0o700)
        config = (examples / "processing.example.toml").read_text(encoding="utf-8")
        config = config.replace('"/path/to/private/meeting-reports"', json.dumps(str(self.archive)))
        self.old_config.with_name("processing.toml").write_text(config, encoding="utf-8")
        (self.archive / "team").mkdir()

        diagnostics = self.run_cli()
        report = self.archive / "team" / "report.html"
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(report.read_text(), "<p>Standard generator: Remote fixture.</p>\n")
        self.assertFalse(self.recording.with_suffix(".html").exists())

    @UNIX_ONLY
    def test_bundled_destination_expands_placeholders_and_makes_missing_folders_below_the_root(self):
        self.bundled_destination(path="{year}/{month}/{day}/{app}/{stem}{suffix}")
        diagnostics = self.run_cli()
        report = self.archive / "2026/01/02/GoogleMeet" / (self.recording.stem + ".html")
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(report.read_text(encoding="utf-8"), "<p>Standard generator: Remote fixture.</p>\n")
        self.assertEqual(self.stage_counts(), {
            "standard transcribe": 1, "stub ASR": 2, "standard generate": 1,
            "stub Claude": 1, "standard destination": 1,
        })
        self.assertFalse(self.recording.with_suffix(".html").exists())
        status = self.status_output()
        self.assertIn("report placed", status)
        self.assertIn("2026/01/02/GoogleMeet/", status)

        # Probed metadata used as one component is sanitized.
        override = self.home / "probe-app"
        override.write_text("Meet:Us", encoding="utf-8")
        manual = self.add_recording("2026-01-03_09-00-00_Manual.mp4")
        diagnostics = self.run_cli(manual.name)
        override.unlink()
        manual_report = self.archive / "2026/01/03/Meet-Us" / (manual.stem + ".html")
        self.assertTrue(manual_report.is_file(), diagnostics)

    @UNIX_ONLY
    def test_bundled_destination_missing_root_waits_without_generation(self):
        self.bundled_destination(path="{year}/{stem}{suffix}")
        shutil.rmtree(self.archive)
        diagnostics = self.run_cli()
        self.assertFalse(self.archive.exists())
        self.assertFalse(self.recording.with_suffix(".html").exists())
        self.assertEqual(self.stage_counts(), {"standard transcribe": 1, "stub ASR": 2})
        entry = json.loads((self.root / "state.json").read_text())["recordings"][self.recording.name]
        self.assertEqual((entry["status"], entry["attempts"]), ("minutes", 0))
        self.assertNotIn("completed", entry)
        self.assertNotIn("delivery", entry)
        self.archive.mkdir()
        diagnostics = self.run_cli()
        report = self.archive / "2026" / (self.recording.stem + ".html")
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(self.claude_calls(), 1)

    @UNIX_ONLY
    def test_bundled_destination_refuses_a_link_below_the_root(self):
        outside = self.root / "outside"
        outside.mkdir()
        (self.archive / "linked").symlink_to(outside, target_is_directory=True)
        self.bundled_destination(path="linked/{stem}{suffix}")
        diagnostics = self.run_cli()
        self.assertIn("destination target", diagnostics)
        self.assertEqual(list(outside.iterdir()), [])
        self.assertFalse(self.recording.with_suffix(".html").exists())
        self.assertEqual(self.claude_calls(), 0)
        entry = json.loads((self.root / "state.json").read_text())["recordings"][self.recording.name]
        self.assertNotIn("completed", entry)

    @UNIX_ONLY
    def test_bundled_destination_never_overwrites_report_or_copy_collisions(self):
        # A known report target collision stops before Claude.
        self.bundled_destination(path="{stem}{suffix}")
        report = self.archive / (self.recording.stem + ".html")
        report.write_text("existing report\n", encoding="utf-8")
        diagnostics = self.run_cli()
        self.assertIn("already exists", diagnostics)
        self.assertEqual(report.read_text(encoding="utf-8"), "existing report\n")
        self.assertEqual(self.claude_calls(), 0)
        report.unlink()
        diagnostics = self.run_cli()
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(self.claude_calls(), 1)

        # A known copy target collision stops before any generation for another recording.
        self.bundled_destination(path="{stem}{suffix}", copy_recording=True)
        second = self.add_recording("2026-01-02_11-00-00_GoogleMeet.mp4")
        copy = self.archive / second.name
        copy.write_text("existing copy\n", encoding="utf-8")
        before = self.claude_calls()
        diagnostics = self.run_cli(second.name)
        self.assertIn("recording copy target", diagnostics)
        self.assertEqual(copy.read_text(encoding="utf-8"), "existing copy\n")
        self.assertFalse((self.archive / (second.stem + ".html")).exists())
        self.assertEqual(self.claude_calls(), before)
        copy.unlink()

        # A copy conflict that appears after the check is a visible placement error; moving it resumes the copy
        # without generating again, and the original is untouched.
        marker = self.home / "create-copy-conflict"
        marker.write_text(str(copy), encoding="utf-8")
        diagnostics = self.run_cli(second.name)
        marker.unlink()
        self.assertIn("could not place the recording copy", diagnostics)
        self.assertEqual(copy.read_text(encoding="utf-8"), "existing copy fixture\n")
        second_report = self.archive / (second.stem + ".html")
        self.assertTrue(second_report.is_file(), diagnostics)
        saved = json.loads((self.root / "state.json").read_text())["recordings"][second.name]
        self.assertEqual(saved["status"], "done")
        self.assertIn("completed", saved)
        self.assertIn("delivery", saved)
        self.assertFalse(saved["delivery"]["placement"]["copy"]["placed"])
        self.assertEqual(self.claude_calls(), 2)
        copy.rename(self.root / "moved-copy-aside")
        diagnostics = self.run_cli(second.name)
        self.assertTrue(copy.is_file(), diagnostics)
        self.assertEqual(copy.read_bytes(), second.read_bytes())
        self.assertEqual(self.claude_calls(), 2)
        saved = json.loads((self.root / "state.json").read_text())["recordings"][second.name]
        self.assertNotIn("delivery", saved)
        self.assertEqual(saved["completed"]["path"], second_report.name)
        self.assertEqual((self.root / "moved-copy-aside").read_text(encoding="utf-8"),
                         "existing copy fixture\n")

        # A report target and copy target that are the same path are refused before generation.
        self.bundled_destination(path="{stem}.mp4", copy_recording=True)
        third = self.add_recording("2026-01-02_12-00-00_GoogleMeet.mp4")
        before = self.claude_calls()
        diagnostics = self.run_cli(third.name)
        self.assertIn("same path", diagnostics)
        self.assertFalse((self.archive / (third.stem + ".mp4")).exists())
        self.assertEqual(self.claude_calls(), before)

    def pending_copy(self, recording):
        self.bundled_destination(path="{stem}{suffix}", copy_recording=True)
        copy = self.archive / recording.name
        marker = self.home / "create-copy-conflict"
        marker.write_text(str(copy), encoding="utf-8")
        diagnostics = self.run_cli(recording.name)
        marker.unlink()
        self.assertTrue(copy.is_file(), diagnostics)
        copy.unlink()
        state = self.root / "state.json"
        saved = json.loads(state.read_text(encoding="utf-8"))
        entry = saved["recordings"][recording.name]
        entry["attempts"] = 0
        entry["reason"] = ""
        state.write_text(json.dumps(saved, ensure_ascii=False), encoding="utf-8")
        return entry

    @UNIX_ONLY
    def test_bundled_destination_copy_resumes_before_its_link_without_generation(self):
        self.pending_copy(self.recording)
        counts = self.stage_counts()
        report = self.archive / (self.recording.stem + ".html")
        diagnostics = self.run_cli(self.recording.name)
        copy = self.archive / self.recording.name
        self.assertTrue(copy.is_file(), diagnostics)
        self.assertEqual(hashlib.sha256(copy.read_bytes()).hexdigest(),
                         hashlib.sha256(self.recording.read_bytes()).hexdigest())
        self.assertEqual(copy.read_bytes(), self.recording.read_bytes())
        self.assertEqual(self.stage_counts(), counts)
        self.assertTrue(report.is_file())
        saved = json.loads((self.root / "state.json").read_text())["recordings"][self.recording.name]
        self.assertNotIn("delivery", saved)
        self.assertIn("completed", saved)
        self.assertEqual(saved["completed"]["path"], report.name)
        self.assertEqual(list(self.archive.rglob(".mmr-*")), [])

    @UNIX_ONLY
    def test_bundled_destination_copy_resumes_after_its_link_without_generation(self):
        entry = self.pending_copy(self.recording)
        counts = self.stage_counts()
        storage = entry["delivery"]["artifact"]["storage"]
        placement = entry["delivery"]["placement"]
        root = Path(placement["root"])
        copy = root / placement["copy"]["path"]
        receipt = copy.parent / (".mmr-" + storage + "-recording")
        receipt.write_bytes(self.recording.read_bytes())
        os.link(receipt, copy)
        report_receipt = root / (".mmr-" + storage)
        self.assertTrue(report_receipt.is_file())
        diagnostics = self.run_cli(self.recording.name)
        self.assertTrue(copy.is_file(), diagnostics)
        self.assertEqual(copy.read_bytes(), self.recording.read_bytes())
        self.assertEqual(copy.stat().st_nlink, 1)
        self.assertFalse(receipt.exists())
        self.assertFalse(report_receipt.exists())
        self.assertEqual(self.stage_counts(), counts)
        saved = json.loads((self.root / "state.json").read_text())["recordings"][self.recording.name]
        self.assertNotIn("delivery", saved)
        self.assertIn("completed", saved)

    @UNIX_ONLY
    def test_bundled_destination_copy_keeps_its_pinned_root_when_destination_moves(self):
        self.pending_copy(self.recording)
        counts = self.stage_counts()
        old_archive = self.archive
        new_archive = self.root / "archive2"
        new_archive.mkdir()
        self.archive = new_archive
        self.bundled_destination(path="{stem}{suffix}", copy_recording=True, archive=new_archive)
        diagnostics = self.run_cli(self.recording.name)
        self.assertTrue((old_archive / self.recording.name).is_file(), diagnostics)
        self.assertFalse((new_archive / self.recording.name).exists())
        self.assertEqual(self.stage_counts(), counts)
        saved = json.loads((self.root / "state.json").read_text())["recordings"][self.recording.name]
        self.assertEqual(saved["completed"]["root"], str(old_archive))
        self.assertEqual(saved["completed"]["destination"], "archive")
        self.assertNotIn("delivery", saved)

    @UNIX_ONLY
    def test_bundled_destination_change_after_minutes_generates_nothing(self):
        self.bundled_destination(path="{year}/{stem}{suffix}", copy_recording=True)
        report = self.archive / "2026" / (self.recording.stem + ".html")
        copy = self.archive / "2026" / self.recording.name
        diagnostics = self.run_cli()
        self.assertTrue(report.is_file(), diagnostics)
        self.assertTrue(copy.is_file(), diagnostics)
        counts = self.stage_counts()
        other = self.root / "archive2"
        other.mkdir()
        self.bundled_destination(path="{stem}{suffix}", copy_recording=False, archive=other)
        diagnostics = self.run_cli()
        self.assertEqual(self.stage_counts(), counts, diagnostics)
        self.assertFalse((other / (self.recording.stem + ".html")).exists())
        self.assertTrue(report.is_file())
        self.assertTrue(copy.is_file())
        self.assertIn("report placed", self.status_output())

    @UNIX_ONLY
    def test_bundled_destination_expanded_names_are_checked_before_claude(self):
        self.bundled_destination(path="{app}/{stem}{suffix}")
        second = self.add_recording("2026-01-02_11-00-00_GoogleMeet.mp4")
        override = self.home / "probe-app"
        for recording, app, expected in (
            (self.recording, ".", "invalid path component"),
            (second, ".mmr-bad", "reserved placement prefix"),
        ):
            with self.subTest(app=app):
                override.write_text(app, encoding="utf-8")
                diagnostics = self.run_cli(recording.name)
                self.assertIn("could not check the destination", diagnostics)
                self.assertIn(expected, diagnostics)
                self.assertFalse((self.archive / recording.stem).exists())
                self.assertEqual(self.claude_calls(), 0)
        override.unlink()

    @UNIX_ONLY
    def test_bundled_destination_invalid_settings_are_refused_before_attempts(self):
        cases = [
            ('[destination.settings]\ndestination = "missing"\n', "destination.settings.destination"),
            ('[destination.settings]\npath = "{year}/{bogus}{suffix}"\n', "destination.settings.path"),
            ('[destination.settings]\npath = "../{stem}{suffix}"\n', "destination.settings.path"),
            ('[destination.settings]\npath = "CON/{stem}{suffix}"\n', "destination.settings.path"),
            ('[destination.settings]\npath = ".mmr-x/{stem}{suffix}"\n', "destination.settings.path"),
            ('[destination.settings]\npath = "{stem}."\n', "destination.settings.path"),
            ('[destination.settings]\ncopy_recording = "yes"\n', "destination.settings.copy_recording"),
            ('[destination.settings]\ntone = "brief"\n', "destination.settings"),
        ]
        for body, expected in cases:
            with self.subTest(body=body):
                self.write_processing(body)
                run = self.invoke_cli()
                self.assertNotEqual(run.returncode, 0, run.stdout + run.stderr)
                self.assertIn(expected, run.stdout + run.stderr)
                self.assertEqual(self.stage_counts(), {})

    @UNIX_ONLY
    def test_all_replacements(self):
        self.check_report("transcribe", "generate", "destination")

    @UNIX_ONLY
    def test_invalid_stdout_json(self):
        self.configure("transcribe", transcribe={"invalid_json": True})
        diagnostics = self.run_cli()
        self.assertRegex(diagnostics, r"(?i)expected value|invalid (?:response )?json")
        self.assertFalse(self.recording.with_suffix(".html").exists())
        self.assertEqual(self.stage_counts(), {})

    @UNIX_ONLY
    def test_generated_artifact_cannot_escape_output_directory(self):
        self.configure("generate", generate={"escape": True})
        diagnostics = self.run_cli()
        self.assertIn("safe relative path", diagnostics)
        self.assertFalse(self.recording.with_suffix(".txt").exists())
        self.assertEqual(self.stage_counts(), {"standard transcribe": 1, "stub ASR": 2})

    @UNIX_ONLY
    def test_destination_cannot_escape_approved_root(self):
        self.configure("destination", destination={"path": "../escape.html"})
        diagnostics = self.run_cli()
        self.assertIn("safe relative path", diagnostics)
        self.assertFalse((self.root / "escape.html").exists())
        self.assertFalse(self.recording.with_suffix(".html").exists())

    @UNIX_ONLY
    def test_root_aliases_work_but_a_link_below_the_destination_root_is_refused(self):
        config = json.loads(self.old_config.read_text())
        recordings_alias = self.root / "recordings-alias"
        recordings_alias.symlink_to(self.recordings, target_is_directory=True)
        jobs = Path(config["jobs_dir"])
        jobs.mkdir()
        jobs_alias = self.root / "jobs-alias"
        jobs_alias.symlink_to(jobs, target_is_directory=True)
        config.update(recordings=str(recordings_alias), jobs_dir=str(jobs_alias))
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        archive = self.archive
        self.archive = self.root / "archive-alias"
        self.archive.symlink_to(archive, target_is_directory=True)
        (archive / "team").mkdir()
        self.configure("destination", destination={"path": "team/first.html"})
        diagnostics = self.run_cli()
        self.assertTrue((archive / "team/first.html").is_file(), diagnostics)
        self.assertTrue((jobs / ".processing-v1" / self.recording.stem).is_dir())

        second = self.add_recording("2026-01-02_11-00-00_GoogleMeet.mp4")
        (archive / "linked").symlink_to(archive / "team", target_is_directory=True)
        self.configure("destination", destination={"path": "linked/second.html"})
        diagnostics = self.run_cli(str(second))
        self.assertIn("opening the parent of linked/second.html", diagnostics)
        self.assertFalse((archive / "team/second.html").exists())

    @UNIX_ONLY
    def test_missing_jobs_root_can_be_created_below_an_aliased_parent(self):
        parent = self.root / "cache"
        parent.mkdir()
        alias = self.root / "cache-alias"
        alias.symlink_to(parent, target_is_directory=True)
        config = json.loads(self.old_config.read_text())
        config["jobs_dir"] = str(alias / "missing" / "jobs")
        self.old_config.write_text(json.dumps(config), encoding="utf-8")

        self.check_report()
        self.assertTrue((parent / "missing/jobs/.processing-v1" / self.recording.stem).is_dir())

    @UNIX_ONLY
    def test_publication_collision_preserves_existing_bytes_and_retries_only_publication(self):
        self.configure("destination")
        report = self.archive / "minutes.html"
        report.write_text("collision fixture\n", encoding="utf-8")
        diagnostics = self.run_cli()
        self.assertRegex(diagnostics, r"(?i)exists|collision")
        self.assertEqual(report.read_text(), "collision fixture\n")
        counts = self.stage_counts()
        self.assertEqual(counts, {"standard transcribe": 1, "stub ASR": 2,
                                  "standard generate": 1, "stub Claude": 1})
        report.unlink()
        diagnostics = self.run_cli()
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(report.read_text(), "<p>Standard generator: Remote fixture.</p>\n")
        self.assertEqual(self.stage_counts(), counts)

    def interrupted_publication(self):
        self.configure("destination")
        report = self.archive / "minutes.html"
        report.write_text("collision fixture\n", encoding="utf-8")
        self.run_cli()
        report.unlink()
        state = self.root / "state.json"
        entries = json.loads(state.read_text())
        entry = entries["recordings"][self.recording.name]
        job = self.root / "jobs" / ".processing-v1" / self.recording.stem
        storage = entry["delivery"]["artifact"]["storage"]
        return report, state, entries, entry, job, storage

    @UNIX_ONLY
    def test_restart_removes_stale_job_inputs_and_copy_but_keeps_live_delivery(self):
        report, state, entries, entry, job, storage = self.interrupted_publication()
        entry["running"] = 3
        attempt = job / "attempt-123-456-7"
        attempt.mkdir()
        (attempt / "private-transcript.json").write_text("private fixture", encoding="utf-8")
        outside = self.root / "outside"
        outside.mkdir()
        (outside / "keep.txt").touch()
        (attempt / "linked").symlink_to(outside, target_is_directory=True)
        orphan = job / "verified/artifact-123-456-8"
        orphan.mkdir()
        (orphan / "content").write_text("orphaned report", encoding="utf-8")
        partial = self.archive / (".mmr-copy-" + storage)
        partial.write_text("partial copy", encoding="utf-8")
        unrelated = self.archive / ".mmr-copy-123-456-9"
        unrelated.touch()
        other_recording = self.add_recording("2026-01-02_11-00-00_GoogleMeet.mp4")
        entries["recordings"][other_recording.name] = {"status": "skipped"}
        state.write_text(json.dumps(entries), encoding="utf-8")
        other_job = job.with_name(other_recording.stem) / "attempt-123-456-7"
        other_job.mkdir(parents=True)
        counts = self.stage_counts()

        diagnostics = self.run_cli(str(self.recording))
        self.assertTrue(report.is_file(), diagnostics)
        self.assertEqual(report.read_text(), "<p>Standard generator: Remote fixture.</p>\n")
        self.assertEqual(self.stage_counts(), counts)
        for removed in (attempt, orphan, partial, job / "verified" / storage):
            self.assertFalse(removed.exists(), removed)
        for preserved in (outside / "keep.txt", unrelated, other_job):
            self.assertTrue(preserved.exists(), preserved)

    @UNIX_ONLY
    def test_restart_after_linking_report_finishes_publication_without_a_retry(self):
        report, state, entries, entry, job, storage = self.interrupted_publication()
        receipt = self.archive / (".mmr-" + storage)
        shutil.copyfile(job / "verified" / storage / "content", receipt)
        report.hardlink_to(receipt)
        inode = report.stat().st_ino
        entry["running"] = 3
        state.write_text(json.dumps(entries), encoding="utf-8")
        counts = self.stage_counts()

        self.run_cli()
        saved = json.loads(state.read_text())["recordings"][self.recording.name]
        self.assertEqual((saved["status"], saved["attempts"]), ("done", 0))
        self.assertFalse(receipt.exists())
        self.assertEqual(report.stat().st_ino, inode)
        self.assertEqual(self.stage_counts(), counts)

    @UNIX_ONLY
    def test_restart_after_saving_publication_cleans_receipt_and_artifact_idempotently(self):
        report, state, entries, entry, job, storage = self.interrupted_publication()
        content = job / "verified" / storage / "content"
        receipt = self.archive / (".mmr-" + storage)
        shutil.copyfile(content, receipt)
        report.hardlink_to(receipt)
        entry.update(status="done", placed=entry["delivery"]["route"], running=None, attempts=0)
        state.write_text(json.dumps(entries), encoding="utf-8")
        counts = self.stage_counts()

        self.run_cli()
        self.run_cli()
        saved = json.loads(state.read_text())["recordings"][self.recording.name]
        self.assertEqual(saved["status"], "done")
        self.assertNotIn("delivery", saved)
        self.assertFalse(receipt.exists())
        self.assertFalse(content.exists())
        self.assertFalse((job / "participants.wav").exists())
        self.assertEqual(report.read_text(), "<p>Standard generator: Remote fixture.</p>\n")
        self.assertEqual(report.stat().st_nlink, 1)
        self.assertEqual(self.stage_counts(), counts)

    @UNIX_ONLY
    def test_run_one_accepts_an_old_short_recording_outside_the_app_filter(self):
        old = self.add_recording("2025-12-31_10-00-00_Manual.mp4")
        self.run_cli(str(old))
        report = old.with_suffix(".html")
        self.assertTrue(report.is_file())
        self.assertEqual(report.read_text(), "<p>Standard generator: Remote fixture.</p>\n")
        self.assertFalse(self.recording.with_suffix(".html").exists())

    @UNIX_ONLY
    def test_completed_claude_result_does_not_wait_on_inherited_stdout(self):
        (self.home / "keep-claude-stdout-open").touch()
        config = json.loads(self.old_config.read_text())
        config["stage2_timeout_min"] = 4 / 60
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        self.check_report()


    def test_bundled_files_program_places_the_transcript_and_a_report_copy(self):
        self.write_processing("\n".join([
            "[destinations]",
            f"archive = {json.dumps(str(self.archive))}",
            "",
            "[[files.settings.place]]",
            'source = "transcript"',
            'destination = "archive"',
            'path = "{stem}.transcript{suffix}"',
            "",
            "[[files.settings.place]]",
            'source = "report"',
            'destination = "archive"',
            'path = "{stem}{suffix}"',
        ]) + "\n")
        if IS_WINDOWS:
            self.enable_windows_stage2()
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".html")
        self.assertTrue(report.is_file(), diagnostics)
        placed = self.archive / (self.recording.stem + ".transcript.json")
        self.assertTrue(placed.is_file(), diagnostics)
        self.assertEqual(json.loads(placed.read_text(encoding="utf-8"))["version"], 1)
        self.assertEqual((self.archive / report.name).read_bytes(), report.read_bytes())
        self.assertEqual([path.name for path in self.archive.iterdir() if path.name.startswith(".mmr-")], [])
        saved = json.loads((self.root / "state.json").read_text(encoding="utf-8"))
        entry = saved["recordings"][self.recording.name]
        self.assertEqual(entry["files"]["phase"], {"phase": "finished"})
        self.assertEqual(entry["files"]["attempts"], 1)
        self.assertTrue(self.recording.is_file())
        self.assert_originals_unchanged()

    def test_bundled_files_delete_without_permission_is_refused_before_any_recording(self):
        self.write_processing("[files.settings]\ndelete_recording = true\n")
        if IS_WINDOWS:
            self.enable_windows_stage2()
        run = self.invoke_cli(None, False)
        output = run.stdout + run.stderr
        self.assertNotEqual(run.returncode, 0, output)
        self.assertIn("files.settings.delete_recording", output)
        self.assertIn("files.allow_delete_recording", output)
        self.assertEqual(self.stage_counts(), {})
        self.assertFalse((self.root / "state.json").exists())
        self.assertFalse((self.root / "jobs").exists())
        self.assertTrue(self.recording.is_file())
        self.assert_originals_unchanged()

    def test_files_script_places_transcript_and_records_upload(self):
        script = self.copy_documented_files_example()
        uploaded = "https://example.invalid/upload/fixture-meeting"
        self.configure_files(script, {
            "destination": "archive",
            "copy_recording": True,
            "recording_path": "original-recording.mp4",
            "uploaded_url": uploaded,
        })
        if IS_WINDOWS:
            self.enable_windows_stage2()
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".html")
        self.assertTrue(report.is_file(), diagnostics)
        self.assertIn("Standard generator: Remote fixture.", report.read_text(encoding="utf-8"))
        placed = self.archive / (self.recording.stem + ".transcript.json")
        self.assertTrue(placed.is_file(), diagnostics)
        transcript = json.loads(placed.read_text(encoding="utf-8"))
        self.assertEqual(transcript["version"], 1)
        self.assertEqual(
            sorted(segment["text"] for segment in transcript["segments"]),
            ["Microphone fixture.", "Remote fixture."],
        )
        copied_recording = self.archive / "original-recording.mp4"
        self.assertTrue(copied_recording.is_file(), diagnostics)
        self.assertEqual(copied_recording.read_bytes(), self.recording.read_bytes())
        self.assertEqual([path.name for path in self.archive.iterdir() if path.name.startswith(".mmr-")], [])
        saved = json.loads((self.root / "state.json").read_text(encoding="utf-8"))
        entry = saved["recordings"][self.recording.name]
        self.assertEqual(entry["files"]["uploaded_urls"], [uploaded])
        self.assertEqual(entry["files"]["phase"], {"phase": "finished"})
        self.assertNotIn("delivery", entry)
        log_text = (self.logs / "runner.log").read_text(encoding="utf-8")
        self.assertIn(uploaded, log_text)
        self.assert_originals_unchanged()

    def test_files_delete_without_permission_is_refused_and_recording_is_unchanged(self):
        script = self.files_script_file()
        digest = hashlib.sha256(self.recording.read_bytes()).hexdigest()
        self.configure_files(script, {"delete_recording": True})
        if IS_WINDOWS:
            self.enable_windows_stage2()
        diagnostics = self.run_cli()
        self.assertTrue(self.recording.with_suffix(".html").is_file(), diagnostics)
        self.assertTrue(self.recording.is_file(), diagnostics)
        self.assertEqual(hashlib.sha256(self.recording.read_bytes()).hexdigest(), digest)
        self.assert_originals_unchanged()
        saved = json.loads((self.root / "state.json").read_text(encoding="utf-8"))
        entry = saved["recordings"][self.recording.name]
        self.assertEqual(entry["files"]["phase"], {"phase": "finished"})
        self.assertEqual(entry["files"]["attempts"], 1)
        log_text = (self.logs / "runner.log").read_text(encoding="utf-8")
        self.assertIn("delete refused", log_text)
        self.assertNotIn("Recording moved to the trash", log_text)
        self.run_cli()
        saved_again = json.loads((self.root / "state.json").read_text(encoding="utf-8"))
        self.assertEqual(saved_again["recordings"][self.recording.name]["files"], entry["files"])
        self.assert_originals_unchanged()

    def test_failing_files_script_retries_then_gives_up_with_minutes_placed(self):
        script = self.files_script_file()
        self.configure_files(script, {"fail_retryable": True})
        if IS_WINDOWS:
            self.enable_windows_stage2()
        report = self.recording.with_suffix(".html")
        for attempt in (1, 2):
            diagnostics = self.run_cli()
            self.assertTrue(report.is_file(), diagnostics)
            saved = json.loads((self.root / "state.json").read_text(encoding="utf-8"))
            entry = saved["recordings"][self.recording.name]
            self.assertEqual(entry["files"]["attempts"], attempt)
            self.assertEqual(entry["files"]["phase"], {"phase": "script"})
        diagnostics = self.run_cli()
        self.assertTrue(report.is_file(), diagnostics)
        self.assertIn("Standard generator: Remote fixture.", report.read_text(encoding="utf-8"))
        saved = json.loads((self.root / "state.json").read_text(encoding="utf-8"))
        entry = saved["recordings"][self.recording.name]
        self.assertNotEqual(entry["status"], "held")
        self.assertEqual(entry["files"]["attempts"], 3)
        phase = entry["files"]["phase"]
        self.assertEqual(phase["phase"], "finished")
        self.assertIn("fixture files failure", phase["error"])
        log_text = (self.logs / "runner.log").read_text(encoding="utf-8")
        self.assertIn("Files stage gave up", log_text)
        self.assert_originals_unchanged()
        self.run_cli()
        saved_again = json.loads((self.root / "state.json").read_text(encoding="utf-8"))
        self.assertEqual(saved_again["recordings"][self.recording.name]["files"], entry["files"])
        self.assertTrue(report.is_file())
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_windows_generate_uses_broker_and_places_html_report(self):
        self.enable_windows_stage2()
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".html")
        self.assertTrue(report.is_file(), diagnostics)
        body = report.read_text(encoding="utf-8")
        self.assertIn("Standard generator: Remote fixture.", body)
        self.assertIn("tab-minutes", body)
        counts = self.stage_counts()
        self.assertEqual(counts.get("stub Claude"), 1, counts)
        self.assertEqual(counts.get("standard transcribe"), 1, counts)
        self.assertEqual(counts.get("stub ASR"), 2, counts)
        self.assertEqual(counts.get("standard destination"), 1, counts)
        self.assertNotIn("standard generate", counts)
        original = report.read_bytes()
        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(report.read_bytes(), original)
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_windows_generate_places_markdown_report_through_broker(self):
        self.write_processing('[generate.settings]\nformat = "markdown"\n')
        self.enable_windows_stage2()
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".md")
        self.assertTrue(report.is_file(), diagnostics)
        self.assertFalse(self.recording.with_suffix(".html").exists())
        text = report.read_text(encoding="utf-8")
        self.assertTrue(text.startswith("# Fixture meeting\n\n"), text[:80])
        self.assertEqual(sum(line.startswith("# ") for line in text.splitlines()), 1)
        self.assertIn("Fixture metadata", text)
        self.assertIn("## Fixture narrative", text)
        self.assertIn("Standard generator: Remote fixture.", text)
        self.assertIn("## Transcript", text)
        transcript = text.split("## Transcript\n", 1)[1]
        turns = [line for line in transcript.splitlines() if line.startswith("- ")]
        self.assertEqual(len(turns), 2, transcript)
        self.assertIn("Remote fixture.", turns[0])
        self.assertIn("Microphone fixture.", turns[1])
        self.assertNotIn("<section", text)
        counts = self.stage_counts()
        self.assertEqual(counts.get("stub Claude"), 1, counts)
        original = report.read_bytes()
        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(report.read_bytes(), original)
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_windows_generate_places_template_report_through_broker(self):
        self.generate_file(
            "custom.html",
            "<!doctype html><html><head><title>{{TITLE}}</title>"
            "<meta name=\"fixture-template\" content=\"CUSTOM TEMPLATE MARKER\"></head>"
            "<body><header>{{SUBTITLE}}</header><main>{{MINUTES_BODY}}</main>"
            "<footer>{{TRANSCRIPT_BODY}}</footer></body></html>\n",
        )
        self.write_processing('[generate.settings]\ntemplate = "./custom.html"\n')
        self.enable_windows_stage2()
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".html")
        self.assertTrue(report.is_file(), diagnostics)
        body = report.read_text(encoding="utf-8")
        self.assertIn("CUSTOM TEMPLATE MARKER", body)
        self.assertIn("Fixture meeting", body)
        self.assertIn("Fixture metadata", body)
        self.assertIn("Standard generator: Remote fixture.", body)
        self.assertIn("Remote fixture.", body)
        self.assertIn("Microphone fixture.", body)
        self.assertNotIn("tab-minutes", body)
        counts = self.stage_counts()
        self.assertEqual(counts.get("stub Claude"), 1, counts)
        original = report.read_bytes()
        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(report.read_bytes(), original)
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_windows_budget_exhaustion_is_held_without_retry(self):
        self.enable_windows_stage2()
        (self.home / "claude-budget").touch()
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".html")
        self.assertFalse(report.exists(), diagnostics)
        saved = json.loads((self.root / "state.json").read_text(encoding="utf-8"))
        entry = saved["recordings"][self.recording.name]
        self.assertEqual(entry["status"], "held", diagnostics)
        self.assertEqual(entry["attempts"], 1, diagnostics)
        self.assertIn("budget_exceeded", entry["reason"], diagnostics)
        counts = self.stage_counts()
        self.assertEqual(counts.get("stub Claude"), 1, counts)
        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertFalse(report.exists())
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_windows_generation_accepts_a_venv_python_with_rule_characters(self):
        skill = self.home / "AppData/Local/MeetingMinutesRunner/meeting-report"
        venv_python = make_plugin_venv(self.home / "venv(unsafe)", skill)
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config["venv_python"] = str(venv_python)
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        self.enable_windows_stage2()
        diagnostics = self.run_cli()
        report = self.recording.with_suffix(".html")
        self.assertTrue(report.is_file(), diagnostics)
        self.assertIn("Standard generator: Remote fixture.", report.read_text(encoding="utf-8"))
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_windows_opt_in_minutes_customization_and_replacements_end_to_end(self):
        import uuid
        profile = f"MeetingMinutesRunner.Test.verify.w5.{os.getpid()}.{uuid.uuid4().hex[:10]}"
        self.addCleanup(delete_test_profile_if_present, profile)
        claude_script = self.root / "stage2-claude-standin.py"
        claude_script.write_text(FIXTURES.replace("FIXTURE_MODE(sys.argv[1:])", "fake_claude(sys.argv[1:])"),
                                 encoding="utf-8")
        self.env.update({
            "MMR_TEST_PROFILE": profile,
            "MMR_SCRIPT_LAUNCHER_PYTHON": str(PYTHON),
            "MMR_SCRIPT_LAUNCHER_TARGET": str(claude_script),
        })
        support = self.home / "AppData/Local/MeetingMinutesRunner"
        support_config = support / "config.json"
        initial = json.loads(self.old_config.read_text(encoding="utf-8"))
        initial.update({
            "generate": False,
            "self_name": "Before Opt In",
            "claude": "",
            "state_file": str(support / "state.json"),
            "jobs_dir": str(support / "jobs"),
            "lock_file": str(support / "runner.lock"),
            "staging_dir": str(support / "staging"),
            "log_dir": str(support / "logs"),
            "notify": False,
            "stage2_timeout_min": 0.5,
        })
        plugin_python = initial["venv_python"]
        support_config.write_text(json.dumps(initial, indent=2), encoding="utf-8")
        self.old_config = support_config
        # Backlog transcribed while minutes are off.
        self.run_cli()
        backlog = self.recording
        self.assertEqual(self.stage_counts(), {"standard transcribe": 1, "stub ASR": 2})
        add_minimal_runtime_packages(plugin_python)
        install = run_built_program(
            [self.binary, "install", "--self-name", "Fixture operator", "--claude", self.script_launcher,
             "--venv-python", plugin_python, "--recordings", str(self.recordings),
             "--since", "2026-01-01T00:00:00", "--no-autostart"],
            env=self.env, cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=300,
        )
        install_output = install.stdout + install.stderr
        self.assertEqual(install.returncode, 0, install_output)
        installed = json.loads(support_config.read_text(encoding="utf-8"))
        self.assertIs(installed["generate"], True, install_output)
        self.assertEqual(installed["self_name"], "Fixture operator", install_output)
        self.assertEqual(installed["claude"], self.script_launcher, install_output)
        self.assertEqual(installed["venv_python"], plugin_python, install_output)
        self.assertTrue((support / "self-check.json").is_file(), install_output)
        self.assertTrue((support / "confined").is_dir(), install_output)

        def finish_case(recording):
            self.run_cli()
            self.assertFalse(backlog.with_suffix(".html").exists())
            self.assertFalse(backlog.with_suffix(".md").exists())
            return recording

        # HTML with instructions, a template, a destination path pattern and a recording copy.
        self.generate_file("instructions.md", "Write the minutes with CUSTOM INSTRUCTION MARKER.\n")
        self.generate_file(
            "custom.html",
            "<!doctype html><html><head><title>{{TITLE}}</title>"
            "<meta name=\"fixture-template\" content=\"CUSTOM TEMPLATE MARKER\"></head>"
            "<body><main>{{MINUTES_BODY}}</main><footer>{{TRANSCRIPT_BODY}}</footer></body></html>\n",
        )
        self.write_processing(
            f'[destinations]\narchive = {json.dumps(str(self.archive))}\n\n'
            '[generate.settings]\ninstructions = "./instructions.md"\ntemplate = "./custom.html"\n\n'
            '[destination.settings]\ndestination = "archive"\n'
            'path = "{year}/{month}/{day}/{app}/{stem}{suffix}"\ncopy_recording = true\n'
        )
        first = self.add_recording("2026-01-02_11-00-00_GoogleMeet.mp4")
        finish_case(first)
        report = self.archive / "2026/01/02/GoogleMeet" / (first.stem + ".html")
        self.assertTrue(report.is_file(), report)
        body = report.read_text(encoding="utf-8")
        self.assertIn("CUSTOM TEMPLATE MARKER", body)
        self.assertIn("Standard generator: Remote fixture.", body)
        copy = report.with_name(first.name)
        self.assertTrue(copy.is_file(), copy)
        self.assertEqual(copy.read_bytes(), first.read_bytes())
        counts = self.stage_counts()
        self.assertEqual(counts.get("stub Claude"), 1, counts)
        self.assertNotIn("standard generate", counts)
        self.assertEqual(counts.get("standard destination"), 1, counts)
        original_report = report.read_bytes()
        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(report.read_bytes(), original_report)

        # Markdown with instructions.
        self.write_processing(
            '[generate.settings]\ninstructions = "./instructions.md"\nformat = "markdown"\n'
        )
        second = self.add_recording("2026-01-02_12-00-00_GoogleMeet.mp4")
        self.run_cli()
        markdown = second.with_suffix(".md")
        self.assertTrue(markdown.is_file(), markdown)
        text = markdown.read_text(encoding="utf-8")
        self.assertTrue(text.startswith("# Fixture meeting\n\n"), text[:80])
        self.assertIn("Standard generator: Remote fixture.", text)
        self.assertIn("## Transcript", text)
        counts = self.stage_counts()
        self.assertEqual(counts.get("stub Claude"), 2, counts)
        self.assertEqual(counts.get("standard destination"), 2, counts)

        # Replacement scripts for each stage, as .py files run by the confined runtime.
        def write_script(name, mode):
            path = self.old_config.with_name(name)
            path.write_text(FIXTURES.replace("FIXTURE_MODE(sys.argv[1:])", mode + "()"), encoding="utf-8")
            return path

        transcribe = self.add_recording("2026-01-02_13-00-00_GoogleMeet.mp4")
        write_script("transcribe-replacement.py", "custom_stage")
        self.write_processing('[transcribe]\nscript = "./transcribe-replacement.py"\n')
        self.run_cli()
        report = transcribe.with_suffix(".html")
        self.assertTrue(report.is_file(), report)
        self.assertIn("Replacement transcription.", report.read_text(encoding="utf-8"))
        counts = self.stage_counts()
        self.assertEqual(counts.get("standard transcribe"), 3, counts)
        self.assertEqual(counts.get("stub Claude"), 3, counts)
        self.assertEqual(counts.get("standard destination"), 3, counts)

        generate = self.add_recording("2026-01-02_14-00-00_GoogleMeet.mp4")
        write_script("generate-replacement.py", "custom_stage")
        self.write_processing('[generate]\nscript = "./generate-replacement.py"\n')
        self.run_cli()
        report = generate.with_suffix(".txt")
        self.assertTrue(report.is_file(), report)
        self.assertEqual(report.read_text(encoding="utf-8"), "Replacement generator: Remote fixture.\n")
        counts = self.stage_counts()
        self.assertEqual(counts.get("stub Claude"), 3, counts)
        self.assertEqual(counts.get("standard destination"), 4, counts)

        destination = self.add_recording("2026-01-02_15-00-00_GoogleMeet.mp4")
        write_script("destination-replacement.py", "custom_stage")
        self.write_processing(
            f'[destinations]\narchive = {json.dumps(str(self.archive))}\n\n'
            '[destination]\nscript = "./destination-replacement.py"\n'
        )
        self.run_cli()
        routed = self.archive / "minutes.html"
        self.assertTrue(routed.is_file(), routed)
        self.assertIn("Standard generator: Remote fixture.", routed.read_text(encoding="utf-8"))
        counts = self.stage_counts()
        self.assertEqual(counts.get("stub Claude"), 4, counts)
        self.assertEqual(counts.get("standard destination"), 4, counts)
        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertFalse(backlog.with_suffix(".html").exists())
        self.assertFalse(backlog.with_suffix(".md").exists())

        # A failed runtime self-check turns only minutes off: bundled transcription continues,
        # the failure is recorded, later runs do not rerun the check, and log/status say why.
        import time
        self.write_processing("")
        failure_recording = self.add_recording("2026-01-02_16-00-00_GoogleMeet.mp4")
        record_path = support / "self-check.json"
        failure_path = support / "self-check-failure.txt"
        record_path.unlink()
        bad_temp = self.root / "not-a-temp-folder"
        bad_temp.write_text("not a folder", encoding="utf-8")
        fail_env = {**self.env, "TEMP": str(bad_temp), "TMP": str(bad_temp)}
        failed = run_built_program(
            [self.binary, "run", "-v", "--config", str(support_config)],
            env=fail_env, cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=60,
        )
        failed_output = failed.stdout + failed.stderr
        self.assertEqual(failed.returncode, 0, failed_output)
        failed_record = json.loads(record_path.read_text(encoding="utf-8"))
        self.assertIs(failed_record["passed"], False)
        self.assertEqual(failed_record["runner_version"], windows_runner_version())
        self.assertEqual(failed_record["windows_build"], windows_build_string())
        self.assertTrue(failure_path.is_file(), failed_output)
        counts = self.stage_counts()
        self.assertEqual(counts.get("standard transcribe"), 6, counts)
        self.assertEqual(counts.get("stub ASR"), 12, counts)
        self.assertEqual(counts.get("stub Claude"), 4, counts)
        self.assertEqual(counts.get("standard destination"), 4, counts)
        self.assertFalse(failure_recording.with_suffix(".html").exists())
        failed_job = support / "jobs" / ".processing-v1" / failure_recording.stem
        self.assertTrue((failed_job / "asr" / "transcript.json").is_file(), failed_output)
        state = json.loads((support / "state.json").read_text(encoding="utf-8"))
        entry = state["recordings"][failure_recording.name]
        self.assertEqual(entry["status"], "minutes")
        self.assertIs(entry["manual_minutes"], True)
        log_text = (support / "logs" / "runner.log").read_text(encoding="utf-8")
        self.assertIn("minutes are off:", log_text)
        self.assertIn("self-check", log_text)
        status = run_built_program(
            [self.binary, "status", "--config", str(support_config)],
            env=self.env, cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=60,
        )
        status_output = status.stdout + status.stderr
        self.assertEqual(status.returncode, 0, status_output)
        self.assertIn("minutes off:", status_output)
        self.assertIn("self-check", status_output)

        record_modified = record_path.stat().st_mtime_ns
        failure_modified = failure_path.stat().st_mtime_ns
        time.sleep(0.05)
        repeat = run_built_program(
            [self.binary, "run", "-v", "--config", str(support_config)],
            env=fail_env, cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=60,
        )
        self.assertEqual(repeat.returncode, 0, repeat.stdout + repeat.stderr)
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(record_path.stat().st_mtime_ns, record_modified)
        self.assertEqual(failure_path.stat().st_mtime_ns, failure_modified)
        self.assertFalse(failure_recording.with_suffix(".html").exists())

        # Running install again reruns the check and clears the failure; the waiting recording is
        # still named-only, as when generation is off.
        recovery = run_built_program(
            [self.binary, "install", "--self-name", "Fixture operator", "--claude", self.script_launcher,
             "--venv-python", plugin_python, "--recordings", str(self.recordings),
             "--since", "2026-01-01T00:00:00", "--no-autostart"],
            env=self.env, cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=300,
        )
        recovery_output = recovery.stdout + recovery.stderr
        self.assertEqual(recovery.returncode, 0, recovery_output)
        recovered_record = json.loads(record_path.read_text(encoding="utf-8"))
        self.assertIs(recovered_record["passed"], True)
        self.assertFalse(failure_path.exists())
        self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertFalse(failure_recording.with_suffix(".html").exists())
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_transcription_only_produces_the_transcript_and_keeps_the_recording(self):
        diagnostics = self.run_cli()
        job = self.root / "jobs" / ".processing-v1" / self.recording.stem
        transcript = job / "asr" / "transcript.json"
        self.assertTrue(transcript.is_file(), diagnostics)
        data = json.loads(transcript.read_text(encoding="utf-8"))
        self.assertEqual((data["version"], data["language"]), (1, "en"))
        self.assertEqual(
            sorted((s["source"], s["text"]) for s in data["segments"]),
            [("microphone", "Microphone fixture."), ("remote", "Remote fixture.")],
        )
        self.assertEqual({s["source"] for s in data["speakers"]}, {"remote", "microphone"})
        self.assertTrue((job / "asr" / "asr_participants.json").is_file())
        self.assertTrue((job / "asr" / "asr_me.json").is_file())
        self.assertEqual(list(job.rglob("*.wav")), [])
        self.assertFalse(self.recording.with_suffix(".html").exists())
        counts = self.stage_counts()
        self.assertEqual(counts, {"standard transcribe": 1, "stub ASR": 2})
        self.assert_originals_unchanged()

        status = run_built_program([self.binary, "status", "--config", str(self.old_config)],
                                   env=self.env, cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=60)
        self.assertEqual(status.returncode, 0, status.stderr)
        output = status.stdout + status.stderr
        self.assertIn(f"transcribed {transcript}", output)
        self.assertNotIn("generation requires run-one", output)
        self.assertNotIn("generation disabled", output)
        self.assertNotIn("run-one", output)
        self.assertNotIn("agent", output.lower())

        content = transcript.read_text(encoding="utf-8")
        diagnostics = self.run_cli()
        self.assertEqual(self.stage_counts(), counts)
        self.assertEqual(transcript.read_text(encoding="utf-8"), content)
        shown = self.run_cli(str(self.recording))
        self.assertIn(f"transcribed {transcript}", shown)
        self.assertNotIn("generation requires run-one", shown)
        self.assertNotIn("generation disabled", shown)
        self.assertNotIn("run-one", shown)
        self.assertEqual(self.stage_counts(), counts)
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_generate_true_is_refused_before_the_recording_is_touched(self):
        config = json.loads(self.old_config.read_text(encoding="utf-8"))
        config["generate"] = True
        self.old_config.write_text(json.dumps(config), encoding="utf-8")
        run = run_built_program([self.binary, "run", "-v", "--config", str(self.old_config)],
                                env=self.env, cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=60)
        output = run.stdout + run.stderr
        self.assertNotEqual(run.returncode, 0, output)
        self.assertIn("self-check", output.lower(), output)
        self.assertNotIn("stage 1", output)
        self.assertFalse((self.root / "jobs").exists())
        self.assertFalse((self.root / "state.json").exists())
        self.assertFalse(self.fixture_events.exists())
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_a_configured_custom_script_is_refused_before_the_recording_is_touched(self):
        self.configure("transcribe")
        run = run_built_program([self.binary, "run", "-v", "--config", str(self.old_config)],
                                env=self.env, cwd=self.home, text=True, encoding="utf-8", capture_output=True, timeout=60)
        output = run.stdout + run.stderr
        self.assertNotEqual(run.returncode, 0, output)
        self.assertIn("transcribe.script", output)
        self.assertIn("Windows", output)
        self.assertNotIn("stage 1", output)
        self.assertFalse((self.root / "jobs").exists())
        self.assertFalse((self.root / "state.json").exists())
        self.assertEqual(self.stage_counts(), {})
        self.assert_originals_unchanged()

    @WINDOWS_ONLY
    def test_install_writes_no_recordings_unless_given_and_uses_the_installed_recorder(self):
        for explicit in (False, True):
            label = "with" if explicit else "without"
            clean = self.root / f"install-{label}-recordings"
            home = clean / "home"
            home.mkdir(parents=True)
            env = isolated_env(home)
            local = home / "AppData" / "Local"
            support = local / "MeetingMinutesRunner"
            skill = support / "meeting-report"
            venv_python = make_plugin_venv(home / ".cache/meeting-report/venv", skill)
            app = local / "Programs" / "MeetingAssistant" / "meeting-assistant.exe"
            app.parent.mkdir(parents=True)
            shutil.copy2(self.standin, app)
            answer = clean / "recordings 会議"
            calls = clean / "calls.log"
            env.update({
                "MMR_STANDIN_CALLS": str(calls),
                "MMR_STANDIN_MODE": "ok",
                "MMR_STANDIN_PATH": str(answer),
            })
            recordings = clean / "explicit recordings"
            args = [self.binary, "install", "--transcription-only", "--no-autostart",
                    "--venv-python", str(venv_python)]
            if explicit:
                recordings.mkdir()
                args += ["--recordings", str(recordings)]
            install = run_built_program(args, env=env, cwd=home, text=True, encoding="utf-8",
                                        capture_output=True, timeout=120)
            output = install.stdout + install.stderr
            self.assertEqual(install.returncode, 0, output)
            config_path = support / "config.json"
            config = json.loads(config_path.read_text(encoding="utf-8"))
            if explicit:
                self.assertEqual(config["recordings"], str(recordings))
                self.assertFalse(calls.exists(), "explicit recordings asked the recorder")
            else:
                self.assertNotIn("recordings", config, output)
                self.assertNotIn("meeting_assistant", config, output)
                self.assertFalse(answer.exists(), "install created an absent discovered folder")
                self.assertEqual(calls.read_text(encoding="utf-8").splitlines(), ["--show-paths"])
                program = support / "bin" / "meeting-minutes-runner.exe"
                status = run_built_program([str(program), "status"], env=env, cwd=home, text=True,
                                           encoding="utf-8", capture_output=True, timeout=60)
                status_output = status.stdout + status.stderr
                self.assertEqual(status.returncode, 0, status_output)
                self.assertEqual(calls.read_text(encoding="utf-8").splitlines(),
                                 ["--show-paths", "--show-paths"])

    @WINDOWS_ONLY
    def test_install_transcription_only_from_a_clean_folder_then_run_one(self):
        clean = self.root / "clean"
        home = clean / "home"
        home.mkdir(parents=True)
        env = isolated_env(home)
        local = home / "AppData" / "Local"
        skill = local / "MeetingMinutesRunner" / "meeting-report"
        venv_python = make_plugin_venv(home / ".cache/meeting-report/venv", skill)
        recordings = clean / "recordings"
        recordings.mkdir()
        recording = recordings / "2026-01-02_11-00-00_GoogleMeet.mp4"
        recording.write_bytes(bytes.fromhex("000000186674797069736f6d0000020069736f6d6d703431")
                              + b"synthetic recording install")
        original = (hashlib.sha256(recording.read_bytes()).hexdigest(),
                    recording.stat().st_size, recording.stat().st_mtime_ns)

        install = run_built_program([self.binary, "install", "--transcription-only", "--no-autostart",
                                     "--recordings", str(recordings), "--venv-python", str(venv_python)],
                                    env=env, cwd=home, text=True, encoding="utf-8", capture_output=True, timeout=120)
        output = install.stdout + install.stderr
        self.assertEqual(install.returncode, 0, output)
        self.assertIn("meeting-minutes-runner run", output)
        self.assertIn("run-one", output)
        support = local / "MeetingMinutesRunner"
        config_path = support / "config.json"
        self.assertTrue(config_path.is_file(), output)
        config = json.loads(config_path.read_text(encoding="utf-8"))
        self.assertIs(config["generate"], False)
        self.assertEqual(config["self_name"], "")
        self.assertEqual(config["claude"], "")
        self.assertTrue(Path(config["venv_python"]).is_file())
        self.assertTrue((support / "meeting-report" / "SKILL.md").is_file())
        program = support / "bin" / "meeting-minutes-runner.exe"
        self.assertTrue(program.is_file())
        self.assertTrue((support / "bin" / "meeting-minutes.exe").is_file())
        config["notify"] = False
        config_path.write_text(json.dumps(config, indent=2), encoding="utf-8")

        run = run_built_program([str(program), "run-one", recording.name],
                                env=env, cwd=home, text=True, encoding="utf-8", capture_output=True, timeout=120)
        output = run.stdout + run.stderr
        self.assertEqual(run.returncode, 0, output)
        job = support / "jobs" / ".processing-v1" / recording.stem
        transcript = job / "asr" / "transcript.json"
        self.assertTrue(transcript.is_file(), output)
        data = json.loads(transcript.read_text(encoding="utf-8"))
        self.assertEqual([s["text"] for s in data["segments"] if s["source"] == "remote"], ["Remote fixture."])
        self.assertEqual([s["text"] for s in data["segments"] if s["source"] == "microphone"],
                         ["Microphone fixture."])
        self.assertEqual(list(job.rglob("*.wav")), [])
        self.assertEqual((hashlib.sha256(recording.read_bytes()).hexdigest(),
                          recording.stat().st_size, recording.stat().st_mtime_ns), original)

        status = run_built_program([str(program), "status"], env=env, cwd=home,
                                   text=True, encoding="utf-8", capture_output=True, timeout=60)
        output = status.stdout + status.stderr
        self.assertEqual(status.returncode, 0, output)
        self.assertIn(str(transcript), output)
        self.assertNotIn("agent", output.lower())
        self.assertIn("not running", output)
        self.assertIn("does not start by itself", output)

        uninstall = run_built_program([str(program), "uninstall"], env=env, cwd=home,
                                      text=True, encoding="utf-8", capture_output=True, timeout=60)
        output = uninstall.stdout + uninstall.stderr
        self.assertEqual(uninstall.returncode, 0, output)
        self.assertIn("stays and can be deleted once this command has ended", output)
        self.assertFalse(program.exists())
        self.assertFalse((support / "bin").exists())
        self.assertFalse((support / "meeting-report").exists())
        leftovers = [item for item in support.iterdir() if "leftover" in item.name]
        self.assertEqual(len(leftovers), 1, output)


def main():
    if IS_WINDOWS:
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
        sys.stderr.reconfigure(encoding="utf-8", errors="replace")
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--scripts-only", action="store_true", help="run the embedded scripts without building Rust")
    mode.add_argument("--runner", type=Path, help="test this binary built with the checkout's embedded skill")
    parser.add_argument("--macos", action="store_true", help="require macOS for this verification")
    args = parser.parse_args()
    os_name = platform.system()
    if os_name not in ("Darwin", "Linux", "Windows") or (args.macos and os_name != "Darwin"):
        parser.error(f"unsupported verification host for this mode: {os_name}")

    print(f"Verification host: {os_name} ({platform.machine()})", flush=True)
    print("Upstream substitutes: probe, audio extraction, frames, ASR/diarization and Claude. "
          "The media fixture has no video stream. No launchd or services.", flush=True)
    loader = unittest.TestLoader()
    suite = loader.loadTestsFromTestCase(StandardScripts)
    suite.addTests(loader.loadTestsFromTestCase(SetupPipCommands))
    suite.addTests(loader.loadTestsFromTestCase(SetupEncoding))
    suite.addTests(loader.loadTestsFromTestCase(SetupCheck))
    suite.addTests(loader.loadTestsFromTestCase(SetupSecurity))
    if not args.scripts_only:
        if args.runner is None:
            subprocess.run(["cargo", "build", "--offline", "--target-dir", ROOT / "target"],
                           cwd=ROOT, check=True)
            name = "meeting-minutes-runner.exe" if IS_WINDOWS else "meeting-minutes-runner"
            args.runner = ROOT / "target/debug" / name
        RunnerIntegration.binary = args.runner.resolve(strict=True)
        suite.addTests(loader.loadTestsFromTestCase(RunnerIntegration))
    return 0 if unittest.TextTestRunner(verbosity=2).run(suite).wasSuccessful() else 1


if __name__ == "__main__":
    raise SystemExit(main())
