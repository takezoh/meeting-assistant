"""Run the runner's restricted Claude command and return its HTML report."""
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile

from protocol import StageError, absolute_path, invalid_request, run


MAX_RESULT = 1024 * 1024
MAX_REPORT = 128 * 1024 * 1024


def generation_failed(message):
    return StageError("generation_failed", message, True)


def claude_result(command, directory, output):
    env = {**os.environ, "TMPDIR": str(directory / "tmp")}
    del env["MMR_STANDARD_GENERATE"]
    # A descendant may inherit stdout. Read a bounded snapshot when Claude exits
    # so the runner can clean up its process group.
    with tempfile.TemporaryFile(dir=output) as result_file:
        process = subprocess.run(command, cwd=directory, env=env, stdin=subprocess.DEVNULL,
                                 stdout=result_file)
        stdout = os.pread(result_file.fileno(), MAX_RESULT + 1, 0)
    if len(stdout) > MAX_RESULT:
        raise generation_failed("Claude result exceeds the size limit")
    try:
        result = json.loads(stdout)
    except (ValueError, RecursionError) as error:
        raise generation_failed(f"Claude printed no valid JSON result (exit {process.returncode})") from error
    if not isinstance(result, dict):
        raise generation_failed("Claude result must be a JSON object")

    print(json.dumps(result, ensure_ascii=True), file=sys.stderr)
    subtype = result.get("subtype")
    if subtype == "error_max_budget_usd":
        raise StageError("budget_exceeded", "Claude reached the configured spending limit")
    if process.returncode or subtype != "success" or result.get("is_error") is True:
        raise generation_failed(f"Claude ended with {subtype or 'no subtype'} (exit {process.returncode})")


def copy_report(directory_fd, output, report_name):
    try:
        fd = os.open(report_name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory_fd)
        with os.fdopen(fd, "rb") as source:
            info = os.fstat(source.fileno())
            if (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or info.st_uid != os.geteuid()
                    or not 0 < info.st_size <= MAX_REPORT):
                raise generation_failed("Claude report must be a nonempty regular file of its own")
            with (output / report_name).open("xb") as destination:
                remaining = MAX_REPORT
                while block := source.read(64 * 1024):
                    remaining -= len(block)
                    if remaining < 0:
                        raise generation_failed("Claude report exceeds the size limit")
                    destination.write(block)
    except OSError as error:
        raise generation_failed(f"cannot copy Claude report: {error}") from error


def generate(request):
    directory = absolute_path(request["generator_dir"])
    output = absolute_path(request["output_dir"])
    try:
        plan = json.loads(os.environ["MMR_STANDARD_GENERATE"])
        command = plan["command"]
        report = plan["report"]
        media_type = plan.get("media_type", "text/html")
        if (not isinstance(command, list) or not command
                or not all(isinstance(arg, str) and "\x00" not in arg for arg in command)
                or not Path(command[0]).is_absolute()
                or not isinstance(media_type, str) or "/" not in media_type
                or any(ord(char) < 32 for char in media_type)):
            raise invalid_request("invalid runner command, report or media type")
        report_path = absolute_path(report)
        if report_path.parent != directory or report_path.name in ("", ".", ".."):
            raise invalid_request("invalid runner command or report path")
        report_name = report_path.name
    except (KeyError, TypeError, ValueError) as error:
        raise invalid_request("missing or malformed runner generation plan") from error

    directory_fd = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        try:
            os.mkdir("tmp", mode=0o700, dir_fd=directory_fd)
        except FileExistsError:
            os.close(os.open("tmp", os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=directory_fd))
        claude_result(command, directory, output)
        copy_report(directory_fd, output, report_name)
    finally:
        os.close(directory_fd)
    return {"artifact": {"path": report_name, "media_type": media_type}}


if __name__ == "__main__":
    raise SystemExit(run("generate", generate))
