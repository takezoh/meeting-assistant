"""Select the recording's directory and a report filename."""
from datetime import datetime
from pathlib import PurePosixPath
import re
from unicodedata import category

from protocol import invalid_request, run


SUFFIX_BY_TYPE = {
    "application/json": ".json",
    "application/pdf": ".pdf",
    "text/html": ".html",
    "text/markdown": ".md",
    "text/plain": ".txt",
}
TOKENS = ("year", "month", "day", "app", "stem", "suffix")
RECORDING_TIME = re.compile(r"^(\d{4})-(\d{2})-(\d{2})_(\d{2})-(\d{2})-(\d{2})_")
DEVICE_NAMES = {"CON", "PRN", "AUX", "NUL"} | {f"COM{i}" for i in range(10)} | {f"LPT{i}" for i in range(10)}


def filename(value):
    if (not isinstance(value, str) or value in ("", ".", "..") or len(value.encode("utf-8")) > 255
            or any(char in "/\\:" or category(char) == "Cc" for char in value)):
        raise invalid_request("expected a single filename")
    return PurePosixPath(value)


def sanitize_component(value):
    return "".join("-" if char in '/\\:*?"<>|' or category(char) == "Cc" else char for char in value)


def validate_component(component):
    if component in ("", ".", "..") or len(component.encode("utf-8")) > 255:
        raise invalid_request(f"invalid path component {component!r}")
    if component.lower().startswith(".mmr-"):
        raise invalid_request(f"path component {component!r} uses the reserved placement prefix .mmr-")
    if component.endswith(".") or component.endswith(" "):
        raise invalid_request(f"path component {component!r} must not end with a dot or space")
    if component.split(".", 1)[0].upper() in DEVICE_NAMES:
        raise invalid_request(f"path component {component!r} is a reserved Windows device name")


def validate_path(path):
    if len(path.encode("utf-8")) > 4096:
        raise invalid_request("expected a safe relative path")
    if any(char in "\\:" or category(char) == "Cc" for char in path):
        raise invalid_request("expected a safe relative path")
    for component in path.split("/"):
        validate_component(component)
    return path


def parse_pattern(pattern):
    if not isinstance(pattern, str) or not pattern:
        raise invalid_request("destination path pattern must not be empty")
    if any(char in "\\:" or category(char) == "Cc" for char in pattern):
        raise invalid_request(
            "destination path pattern must be a slash-separated relative path without control characters, "
            "backslashes or colons"
        )
    parsed = []
    for component in pattern.split("/"):
        if component == "":
            raise invalid_request("destination path pattern must not contain an empty path component")
        if component in (".", ".."):
            raise invalid_request("destination path pattern must not contain a . or .. path component")
        parts = []
        literal = []
        index = 0
        while index < len(component):
            char = component[index]
            if char == "{":
                if literal:
                    parts.append(("literal", "".join(literal)))
                    literal = []
                end = component.find("}", index + 1)
                if end < 0:
                    raise invalid_request("destination path pattern has an unclosed placeholder")
                token = component[index + 1:end]
                if "{" in token or token not in TOKENS:
                    raise invalid_request(f"destination path pattern has an unknown placeholder {{{token}}}")
                parts.append(("token", token))
                index = end + 1
            elif char == "}":
                raise invalid_request("destination path pattern has an unexpected }")
            else:
                literal.append(char)
                index += 1
        if literal:
            parts.append(("literal", "".join(literal)))
        parsed.append(parts)
    return parsed


def recording_date(recording):
    match = RECORDING_TIME.match(recording.name)
    if not match:
        raise invalid_request("recording filename has no start time")
    numbers = [int(value) for value in match.groups()]
    try:
        datetime(*numbers)
    except ValueError as error:
        raise invalid_request("recording filename has no start time") from error
    return numbers


def expand_path(pattern, meeting, recording, suffix):
    """Expand a path pattern for one recording; the files program uses it too."""
    parsed = parse_pattern(pattern)
    year, month, day, _, _, _ = recording_date(recording)
    app = meeting.get("application")
    if not isinstance(app, str) or not app.strip():
        app = "unknown"
    values = {
        "year": f"{year:04d}",
        "month": f"{month:02d}",
        "day": f"{day:02d}",
        "app": sanitize_component(app),
        "stem": recording.stem,
        "suffix": suffix,
    }
    path = "/".join(
        "".join(values[value] if kind == "token" else value for kind, value in parts)
        for parts in parsed
    )
    return validate_path(path)


def route(request):
    meeting = request["meeting"]
    recording = filename(meeting["recording_filename"])
    artifact = request["artifact"]
    name = filename(artifact["filename"])
    settings = request.get("settings") or {}
    unknown = sorted(set(settings) - {"destination", "path", "copy_recording"})
    if unknown:
        raise invalid_request(f"unknown destination setting {unknown[0]!r}")
    if not isinstance(settings.get("copy_recording", False), bool):
        raise invalid_request("copy_recording must be a boolean")
    destination = settings.get("destination", "recordings")
    if (not isinstance(destination, str) or not destination.strip()
            or any(category(char) == "Cc" for char in destination)):
        raise invalid_request("invalid destination ID")
    if not any(item["id"] == destination for item in request["destinations"]):
        raise invalid_request(f"destination {destination!r} is not available")
    suffix = name.suffix or SUFFIX_BY_TYPE.get(artifact["media_type"]) or ""
    pattern = settings.get("path")
    if pattern is not None:
        return {"destination": destination, "path": expand_path(pattern, meeting, recording, suffix)}
    path = recording.stem + suffix if suffix else name.name
    if path == recording.name:
        # Use a report marker even if a custom generator returns a .mp4 artifact.
        path = recording.stem + ".report" + recording.suffix
    if len(path.encode("utf-8")) > 255:
        path = name.name
    return {"destination": destination, "path": path}


if __name__ == "__main__":
    raise SystemExit(run("destination", route))
