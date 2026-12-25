"""The bundled files program: choose the file operations to run after a report is placed.

It answers the version 1 files request with `place` and `delete` actions taken from its settings. It
only decides: the runner checks the whole response and carries the actions out, as it does for a
replacement files script, so the program needs no write access and no network. It reads none of the
staged inputs. Uploads need a replacement script with `network = true`.

Settings (`[files.settings]` in processing.toml):

- `place`: a list of tables with `source` (`report`, `transcript` or `recording_copy`), `destination`
  (a configured destination ID, or `recordings`) and `path`, a pattern with the destination stage's
  placeholders. `{suffix}` is the source's own suffix: the report's, `.json` for the transcript, the
  recording's for a recording copy.
- `delete_recording`: `true` asks the runner to move the original recording to the trash. The runner
  does so only when `[files] allow_delete_recording = true` and its own checks pass.
"""
from pathlib import PurePosixPath

from destination import expand_path, filename
from protocol import StageError, invalid_request, run


SOURCES = ("report", "transcript", "recording_copy")
PLACE_KEYS = {"source", "destination", "path"}


def source_suffix(source, request, recording):
    if source == "report":
        return PurePosixPath(filename(request["report"]["filename"])).suffix
    if source == "transcript":
        return ".json"
    return recording.suffix


def place_action(index, place, request, recording, available):
    where = f"place[{index}]"
    if not isinstance(place, dict):
        raise invalid_request(f"{where} must be a table")
    unknown = sorted(set(place) - PLACE_KEYS)
    if unknown:
        raise invalid_request(f"{where}: unknown key {unknown[0]!r}")
    source = place.get("source")
    if source not in SOURCES:
        raise invalid_request(f"{where}.source must be one of {', '.join(SOURCES)}")
    if source == "transcript" and request["transcript"] is None:
        raise invalid_request(f"{where}: the transcript is not available")
    destination = place.get("destination")
    if not isinstance(destination, str) or destination not in available:
        raise invalid_request(f"{where}.destination {destination!r} is not available")
    pattern = place.get("path")
    if not isinstance(pattern, str):
        raise invalid_request(f"{where}.path must be a path pattern")
    try:
        path = expand_path(pattern, request["meeting"], recording, source_suffix(source, request, recording))
    except StageError as error:
        raise invalid_request(f"{where}.path: {error}") from error
    return {"op": "place", "source": source, "destination": destination, "path": path}


def plan(request):
    settings = request.get("settings") or {}
    unknown = sorted(set(settings) - {"place", "delete_recording"})
    if unknown:
        raise invalid_request(f"unknown files setting {unknown[0]!r}")
    places = settings.get("place", [])
    if not isinstance(places, list):
        raise invalid_request("place must be a list of tables")
    delete_recording = settings.get("delete_recording", False)
    if not isinstance(delete_recording, bool):
        raise invalid_request("delete_recording must be a boolean")
    recording = filename(request["meeting"]["recording_filename"])
    available = {item["id"] for item in request["destinations"]}
    actions = [
        place_action(index, place, request, recording, available)
        for index, place in enumerate(places)
    ]
    if delete_recording:
        actions.append({"op": "delete", "target": "recording", "sha256": request["recording"]["sha256"]})
    return {"actions": actions}


if __name__ == "__main__":
    raise SystemExit(run("files", plan))
