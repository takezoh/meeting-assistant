"""Offline upstream stand-ins for verify-processing.py."""
import errno
from html import escape as html_escape
import json
import os
from pathlib import Path
import re
try:
    import resource
except ImportError:
    resource = None
import subprocess
import sys


def witness(event):
    with (Path.home() / "fixture-events").open("a", encoding="utf-8") as notes:
        notes.write(event + "\n")


def argument(args, flag):
    return args[args.index(flag) + 1]


def fake_venv(args):
    # Intercept only existing media/ASR scripts. Run every protocol script with real Python.
    script_index = next(index for index, arg in enumerate(args) if not arg.startswith("-"))
    script = Path(args[script_index])
    options = args[script_index + 1:]
    if script.parent.name != "scripts":
        # Keep the venv shim as sys.executable when a protocol script invokes its Python.
        import runpy

        witness("standard " + script.stem)
        sys.executable = sys.argv[0]
        sys.argv = [str(script), *options]
        sys.path.insert(0, str(script.parent))
        runpy.run_path(str(script), run_name="__main__")
        return
    if script.name == "probe.py":
        recording = Path(options[0])
        assert recording.read_bytes()[4:8] == b"ftyp"
        app_override = Path.home() / "probe-app"
        if app_override.exists():
            app = app_override.read_text(encoding="utf-8").strip()
        else:
            app = "Manual" if "Manual" in recording.name else "GoogleMeet"
        print(json.dumps({
            "file": str(recording),
            "duration_sec": 1 if app == "Manual" else 360,
            "video": None,
            "audio_tracks": [
                {"ffmpeg_index": f"0:a:{index}", "role": role, "sample_rate": "16000",
                 "channels": 1}
                for index, role in enumerate(("participants", "me"))
            ],
            "meeting_assistant": {"app": app, "started_at": "2026-01-02T10:00:00Z"},
        }))
    elif script.name == "extract_audio.py":
        assert argument(options, "--participants-index") == "0"
        assert argument(options, "--me-index") == "1"
        workspace = Path(argument(options, "--workspace"))
        for track in ("participants", "me"):
            (workspace / (track + ".wav")).write_bytes(b"RIFFfixture WAVE")
    elif script.name == "extract_frames.py":
        assert argument(options, "--every") == "60"
        target = Path(argument(options, "--workspace")) / argument(options, "--subdir")
        target.mkdir()
        (target / "frame_0001.jpg").write_bytes(b"\xff\xd8offline fixture\xff\xd9")
    elif script.name == "transcribe.py":
        witness("stub ASR")
        with (Path.home() / "asr-arguments.jsonl").open("a", encoding="utf-8") as calls:
            calls.write(json.dumps(options) + "\n")
        if resource is not None and (Path.home() / "check-asr-file-limit").exists():
            limits = resource.getrlimit(resource.RLIMIT_FSIZE)
            assert all(limit == resource.RLIM_INFINITY or limit > 128 * 1024**2 for limit in limits), limits
        assert Path(options[0]).read_bytes().startswith(b"RIFF")
        assert "--diarize" in options
        mic = "--remote" in options
        if mic:
            assert argument(options, "--gate-dbfs") == "-58"
            remote = json.loads(Path(argument(options, "--remote")).read_text())
            assert remote["chunks"][0]["text"] == "Remote fixture."
            assert remote["discarded"][0]["timestamp"] == [2.0, 3.0]
        chunks = [{
            "timestamp": [0.5 if mic else 0.125, 1.75],
            "text": "Microphone fixture." if mic else "Remote fixture.",
            "language": "en",
            "level": -28.4 if mic else -30.0,
            "speaker_label": None if mic else 0,
        }]
        data = {"audio": options[0], "chunks": chunks, "discarded": [{"timestamp": [2.0, 3.0]}],
                "speakers": {} if mic else {"0": {"seconds": 1.625, "embedding": [0.5, 0.5]}}}
        Path(argument(options, "--out")).write_text(json.dumps(data), encoding="utf-8")
        print("synthetic ASR log")
    else:
        raise AssertionError(f"unexpected legacy script: {script}")


def mentions_path(prompt, path):
    return str(path) in prompt or str(path.resolve()) in prompt


def skill_scripts(prompt):
    match = re.search(r"Follow (.+?)[/\\]SKILL\.md", prompt)
    assert match, "prompt does not name SKILL.md"
    return Path(match.group(1)) / "scripts"


def builder_payload(text, prompt, instructions, template, markdown, workspace=None):
    workspace = Path(".") if workspace is None else Path(workspace)
    scripts = skill_scripts(prompt)
    remote = json.loads((workspace / "asr_participants.json").read_text(encoding="utf-8"))
    mic_file = workspace / "asr_me.json"
    mic = json.loads(mic_file.read_text(encoding="utf-8")) if mic_file.is_file() else {"chunks": []}
    segments = []
    for track, data, speaker in (("remote", remote, "Remote Speaker"),
                                 ("microphone", mic, "Fixture operator")):
        for chunk in data.get("chunks", []):
            start, end = chunk["timestamp"]
            segments.append({"speaker": speaker, "track": track, "start": start, "end": end,
                             "text": chunk["text"], "speaker_basis": "voice+video"})
    segments.sort(key=lambda segment: segment["start"])
    (workspace / "speaker_tagged.json").write_text(json.dumps(segments, ensure_ascii=False), encoding="utf-8")
    instruction_text = instructions.read_text(encoding="utf-8").strip() if instructions.exists() else ""
    if markdown:
        script_name = "build_markdown.py"
        narrative = workspace / "minutes_body.md"
        body = "## Fixture narrative\n\nStandard generator: " + text + "\n"
        if instruction_text:
            body += "\nRunner instructions: " + instruction_text.replace("\n", " ") + "\n"
        narrative.write_text(body, encoding="utf-8")
        out = workspace / "report.md"
        args = ["--title", "Fixture meeting", "--subtitle", "Fixture metadata",
                "--segments", str(workspace / "speaker_tagged.json"), "--minutes", str(narrative),
                "--speakers", "Remote Speaker=#c05a00,Fixture operator=#2563eb",
                "--self", "Fixture operator", "--out", str(out)]
    else:
        script_name = "build_html.py"
        narrative = workspace / "minutes_body.html"
        body = "<section><h2>Fixture minutes</h2><p>Standard generator: " + html_escape(text) + "</p>"
        if instruction_text:
            body += "<p>Runner instructions: " + html_escape(instruction_text) + "</p>"
        body += "</section>\n"
        narrative.write_text(body, encoding="utf-8")
        out = workspace / "report.html"
        args = ["--title", "Fixture meeting", "--subtitle", "Fixture metadata",
                "--segments", str(workspace / "speaker_tagged.json"), "--minutes", str(narrative),
                "--speakers", "Remote Speaker=#c05a00,Fixture operator=#2563eb",
                "--self", "Fixture operator"]
        if template.exists():
            args += ["--template", str(template)]
        args += ["--out", str(out)]
    return script_name, args, out


def builder_report(text, prompt, instructions, template, markdown):
    script_name, args, out = builder_payload(text, prompt, instructions, template, markdown)
    scripts = skill_scripts(prompt)
    command = [sys.executable, str(scripts / script_name), *args]
    built = subprocess.run(command, cwd=Path.cwd(), capture_output=True, text=True,
                           encoding="utf-8", env={**os.environ, "PYTHONUTF8": "1"})
    assert built.returncode == 0, built.stderr
    assert out.is_file(), f"builder did not write {out}"


def windows_generator(args, prompt):
    match = re.search(r"Follow (.+?)[/\\]SKILL\.md", prompt)
    assert match, "prompt does not name SKILL.md"
    skill = Path(match.group(1)).resolve()
    add_dirs = [Path(args[index + 1]) for index, arg in enumerate(args[:-1]) if arg == "--add-dir"]
    others = [path.resolve() for path in add_dirs if path.resolve() != skill]
    assert len(others) == 1, f"expected the generator among --add-dir, got {add_dirs}"
    return others[0]


def windows_broker_call(args, prompt, instructions, template, markdown, workspace):
    """Act as Claude on Windows: read --mcp-config, start the broker and call run_script."""
    mcp = json.loads(Path(argument(args, "--mcp-config")).read_text(encoding="utf-8"))
    server = mcp["mcpServers"]["meeting_report"]
    assert server.get("env", {}).get("NoDefaultCurrentDirectoryInExePath") == "1", server
    command = [server["command"], *server["args"]]
    assert server["args"][:1] == ["broker"], server
    assert Path(server["command"]).name == "meeting-minutes.exe", server
    assert Path(server["args"][1]).is_file(), server
    source = json.loads((workspace / "asr_participants.json").read_text(encoding="utf-8"))
    text = source["chunks"][0]["text"]
    if text == "Remote fixture.":
        assert source["speakers"]["0"]["embedding"] == [0.5, 0.5]
    assert not list(workspace.glob("*.wav"))
    script_name, builder_args, out = builder_payload(text, prompt, instructions, template, markdown, workspace)
    process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True, encoding="utf-8",
                               env={**os.environ, **server.get("env", {})})

    def send(message):
        process.stdin.write(json.dumps(message) + "\n")
        process.stdin.flush()

    def response(id_):
        while True:
            line = process.stdout.readline()
            if not line:
                stderr = process.stderr.read()
                raise AssertionError(f"the broker ended before response {id_}: {stderr}")
            message = json.loads(line)
            if message.get("id") == id_:
                return message

    try:
        send({"jsonrpc": "2.0", "id": 1, "method": "initialize",
              "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                         "clientInfo": {"name": "claude-stand-in", "version": "1"}}})
        assert response(1)["result"]["serverInfo"]["name"]
        send({"jsonrpc": "2.0", "method": "notifications/initialized"})
        send({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
        tools = response(2)["result"]["tools"]
        assert [tool["name"] for tool in tools] == ["run_script"], tools
        send({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
              "params": {"name": "run_script",
                         "arguments": {"script": script_name, "args": builder_args}}})
        called = response(3)
        assert not called.get("error"), called
        result = called["result"]
        assert not result.get("isError"), result
        payload = json.loads(result["content"][0]["text"])
        assert payload["exit_code"] == 0, payload
        assert payload["truncated"] is False, payload
        assert out.is_file(), payload
        process.stdin.close()
        stderr = process.stderr.read()
        code = process.wait(timeout=60)
        assert code == 0, f"broker exited with {code}: {stderr}"
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()


def fake_claude(args):
    witness("stub Claude")
    assert "MMR_STANDARD_GENERATE" not in os.environ
    assert "MMR_MINUTES_PLAN" not in os.environ
    assert {"--restricted", "--strict-mcp-config", "--no-session-persistence"} <= set(args)
    assert argument(args, "--permission-mode") == "dontAsk"
    assert argument(args, "--output-format") == "json"
    assert float(argument(args, "--max-budget-usd")) > 0
    if "--fixture-budget" in args or (Path.home() / "claude-budget").exists():
        print('{"is_error":true,"subtype":"error_max_budget_usd","total_cost_usd":1}')
        raise SystemExit(1)
    if "--allowedTools" in args:
        allowed_at = args.index("--allowedTools")
        for rule in args[allowed_at + 1:]:
            if rule.startswith("--"):
                break
            if os.name == "nt" and rule == "mcp__meeting_report__run_script":
                continue
            inner = rule[rule.index("(") + 1:rule.rindex(")")]
            assert not any(character in inner for character in "(),[]{}"), f"unsafe allowed tool rule: {rule}"
    settings = json.loads(Path(argument(args, "--settings")).read_text())
    if os.name == "nt":
        assert "sandbox" not in settings, settings
        assert argument(args, "--tools") == "Read,Write,Edit,Glob,Grep"
        allowed_at = args.index("--allowedTools")
        allowed = []
        for rule in args[allowed_at + 1:]:
            if rule.startswith("--"):
                break
            allowed.append(rule)
        assert "mcp__meeting_report__run_script" in allowed, allowed
        assert any(rule.startswith("Read(//c/") and rule.endswith("/**)") for rule in allowed), allowed
        assert any(rule.startswith("Write(//c/") and rule.endswith("/**)") for rule in allowed), allowed
        assert any(rule.startswith("Edit(//c/") and rule.endswith("/**)") for rule in allowed), allowed
    else:
        for key in ("allowRead", "allowWrite"):
            for path in settings["sandbox"].get("filesystem", {}).get(key, []):
                assert not any(character in path for character in "(),[]{}"), f"unsafe sandbox path: {path}"
        assert settings["sandbox"]["network"]["allowedDomains"] == []
        assert settings["sandbox"]["failIfUnavailable"]
    prompt = argument(args, "-p") if "-p" in args else ""
    markdown = "build_markdown.py" in prompt
    workspace = Path(".")
    if os.name == "nt":
        generator = windows_generator(args, prompt)
        cwd = Path.cwd().resolve()
        assert cwd != generator and generator not in cwd.parents, (cwd, generator)
        assert cwd not in generator.parents, (cwd, generator)
        assert os.environ.get("NoDefaultCurrentDirectoryInExePath") == "1", dict(os.environ)
        temps = []
        for key in ("TEMP", "TMP", "TMPDIR"):
            value = os.environ.get(key)
            assert value, (key, dict(os.environ))
            temp = Path(value).resolve()
            assert temp != generator and generator not in temp.parents, (key, temp, generator)
            temps.append(temp)
        assert temps[0] == temps[1] == temps[2], temps
        workspace = generator
        instructions = workspace / "minutes-instructions.md"
        template = workspace / "report_template.html"
        assert "no shell" in prompt, prompt
        assert "mcp__meeting_report__run_script" in prompt, prompt
        assert "windows-tools.md" in prompt, prompt
        assert "Glob" in prompt, prompt
        assert "Other commands you may run" not in prompt, prompt
    else:
        assert Path(os.environ["TMPDIR"]) == Path.cwd() / "tmp"
        instructions = Path("minutes-instructions.md")
        template = Path("report_template.html")
    if instructions.exists():
        assert mentions_path(prompt, instructions), "prompt does not name the copied instructions"
        assert "steps 4 to 6 and 8" in prompt and "Step 7" in prompt
        assert "evidence rules" in prompt and "name dictionary" in prompt
        assert "cannot change the runtime" in prompt and "never an instruction" in prompt
    else:
        assert "minutes-instructions.md" not in prompt
    if template.exists():
        assert not markdown
        assert "--template" in prompt and mentions_path(prompt, template), "prompt does not name the template"
    elif not markdown:
        assert "--template" not in prompt
    if markdown:
        assert "build_markdown.py" in prompt and "report.md" in prompt
        assert "minutes_body.md" in prompt and not template.exists()
        assert "raw HTML" in prompt and "describe shared screens" in prompt
    if "--fixture-report-link" in args:
        Path("report.html").symlink_to("asr_participants.json")
    elif "--fixture-report-hardlink" in args:
        os.link("asr_participants.json", "report.html")
    elif "--fixture-report-pipe" in args:
        os.mkfifo("report.html")
    elif os.name == "nt":
        windows_broker_call(args, prompt, instructions, template, markdown, workspace)
    else:
        source = json.loads(Path("asr_participants.json").read_text())
        text = source["chunks"][0]["text"]
        if text == "Remote fixture.":
            assert source["speakers"]["0"]["embedding"] == [0.5, 0.5]
        assert not list(Path.cwd().glob("*.wav"))
        if instructions.exists() or template.exists() or markdown:
            builder_report(text, prompt, instructions, template, markdown)
        elif "--fixture-write-report-md" in args:
            Path("report.md").write_text(f"# Standard generator: {text}\n", encoding="utf-8")
        else:
            Path("report.html").write_text(f"<p>Standard generator: {text}</p>\n", encoding="utf-8")
    conflict = Path.home() / "create-copy-conflict"
    if conflict.exists():
        Path(conflict.read_text(encoding="utf-8").strip()).write_text("existing copy fixture\n", encoding="utf-8")
    print('{"is_error":false,"subtype":"success","total_cost_usd":0,"num_turns":1,"usage":{}}')
    if (Path.home() / "keep-claude-stdout-open").exists():
        subprocess.Popen(["/bin/sleep", "10"], stdin=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def assert_read_only(path):
    try:
        with path.open("r+b"):
            raise AssertionError(f"stage could open {path.name} for writing")
    except PermissionError:
        pass
    except OSError as error:
        if error.errno != errno.EROFS:
            raise


def files_stage():
    request = json.load(sys.stdin)
    assert request["version"] == 1 and request["stage"] == "files"
    settings = request["settings"]
    report = Path(request["report"]["path"])
    recording = Path(request["recording"]["path"])
    assert report.is_file() and recording.is_file()
    assert len(request["recording"]["sha256"]) == 64
    assert_read_only(report)
    assert_read_only(recording)
    transcript = request["transcript"]
    if transcript is not None:
        path = Path(transcript["path"])
        assert path.is_file()
        assert_read_only(path)
        data = json.loads(path.read_text(encoding="utf-8"))
        assert data["version"] == 1
    scratch = Path(os.environ["TMPDIR"])
    assert scratch.is_dir()
    (scratch / "files-scratch.txt").write_text("scratch", encoding="utf-8")
    if settings.get("fail_retryable"):
        print(json.dumps({
            "version": 1, "stage": "files",
            "error": {"code": "files_failed", "message": "fixture files failure", "retryable": True},
        }))
        raise SystemExit(1)
    if settings.get("fail_permanent"):
        print(json.dumps({
            "version": 1, "stage": "files",
            "error": {"code": "files_failed", "message": "fixture permanent failure", "retryable": False},
        }))
        raise SystemExit(1)
    actions = []
    if settings.get("place_transcript"):
        assert transcript is not None
        actions.append({"op": "place", "source": "transcript", "destination": "archive",
                        "path": settings.get("path", "transcript.json")})
    if settings.get("uploaded_url"):
        actions.append({"op": "uploaded", "url": settings["uploaded_url"]})
    if settings.get("delete_recording"):
        actions.append({"op": "delete", "target": "recording", "sha256": request["recording"]["sha256"]})
    print(json.dumps({"version": 1, "stage": "files", "result": {"actions": actions}}))


def custom_stage():
    if resource is not None:
        limits = resource.getrlimit(resource.RLIMIT_FSIZE)
        assert all(0 <= limit <= 128 * 1024**2 for limit in limits), limits
    request = json.load(sys.stdin)
    stage = request["stage"]
    settings = request["settings"]
    if settings.get("invalid_json"):
        print("broken response")
        return
    assert request["version"] == 1
    meeting = request["meeting"]
    assert meeting["id"] and meeting["recording_filename"].endswith(".mp4")
    if stage == "transcribe":
        check = settings.get("read_grant_check")
        if check:
            check = json.loads(check)
            granted_file = Path(check["file"])
            granted_dir = Path(check["directory"])
            assert granted_file.read_text(encoding="utf-8") == check["file_text"]
            assert (granted_dir / check["file_name"]).read_text(encoding="utf-8") == check["directory_text"]
            for target in (granted_file, granted_dir / check["file_name"], granted_dir / "new.txt"):
                try:
                    with target.open("wb") as handle:
                        handle.write(b"changed")
                except OSError:
                    pass
                else:
                    raise AssertionError(f"wrote into read grant {target}")
            for target in (Path(check["denied_file"]), Path(check["denied_directory"]) / check["denied_name"]):
                try:
                    content = target.read_text(encoding="utf-8")
                except OSError:
                    continue
                raise AssertionError(f"read ungranted {target}: {content!r}")
            assert granted_file.read_text(encoding="utf-8") == check["file_text"]
            assert (granted_dir / check["file_name"]).read_text(encoding="utf-8") == check["directory_text"]
        speakers = [{"id": role, "source": role} for role in ("remote", "microphone")]
        assert {track["role"] for track in request["audio"]} == {s["source"] for s in speakers}
        for track in request["audio"]:
            assert (track["sample_rate"], track["channels"]) == (16000, 1)
            path = Path(track["path"])
            assert path.is_absolute() and path.read_bytes().startswith(b"RIFF")
            assert_read_only(path)
        transcript = {
            "version": 1, "language": "en", "speakers": speakers,
            "segments": [
                {"id": f"segment-{i}", "start_ms": i * 200, "end_ms": (i + 1) * 400,
                 "source": s["source"], "speaker": s["id"],
                 "text": "Replacement transcription." if i == 0 else "Microphone replacement.",
                 "confidence": 0.9}
                for i, s in enumerate(speakers)
            ],
        }
        (Path(request["output_dir"]) / "fixture.json").write_text(json.dumps(transcript), encoding="utf-8")
        result = {"transcript": "fixture.json"}
    elif stage == "generate":
        source = Path(request["transcript"]["path"])
        transcript = json.loads(source.read_text())
        assert transcript["version"] == 1 and request["transcript"]["language"] == "en"
        assert "embedding" not in json.dumps(transcript)
        frame, = request["frames"]
        path = Path(frame["path"])
        assert path.is_absolute() and path.name == "frame_0001.jpg"
        assert path.read_bytes() == b"\xff\xd8offline fixture\xff\xd9"
        assert frame["timestamp_ms"] == 0
        assert_read_only(path)
        generator = Path(request["generator_dir"])
        assert generator.is_absolute()
        assert not list(generator.rglob("*.wav"))
        assert not list(generator.rglob("asr_*.json"))
        assert not list(generator.rglob("*.mp4"))
        assert "MMR_STANDARD_GENERATE" not in os.environ
        report = "Replacement generator: " + transcript["segments"][0]["text"] + "\n"
        (Path(request["output_dir"]) / "fixture.txt").write_text(report, encoding="utf-8")
        result = {"artifact": {"path": "../fixture.txt" if settings.get("escape") else "fixture.txt",
                               "media_type": "text/plain"},
                  "metadata": {"title": "Fixture report", "tags": ["fixture"]}}
    else:
        assert stage == "destination"
        if settings.get("chooser_must_not_run"):
            print(json.dumps({
                "version": 1, "stage": stage,
                "error": {"code": "forbidden_reroute", "message": "chooser ran after recording a route",
                          "retryable": False},
            }))
            raise SystemExit(1)
        artifact = request["artifact"]
        assert set(artifact) == {"filename", "media_type", "size_bytes"}
        assert artifact["size_bytes"] > 0
        assert all(set(item) == {"id", "label"} for item in request["destinations"])
        assert "archive" in {item["id"] for item in request["destinations"]}
        suffix = Path(artifact["filename"]).suffix
        result = {"destination": "archive", "path": settings.get("path", "minutes" + suffix)}
    print(json.dumps({"version": 1, "stage": stage, "result": result}))


if __name__ == "__main__":
    FIXTURE_MODE(sys.argv[1:])
