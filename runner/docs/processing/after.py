#!/usr/bin/env python3
"""Example files stage: place the transcript in an archive and record an upload."""
import json
from pathlib import Path
import sys


def main():
    response = {"version": 1, "stage": "files"}
    try:
        request = json.load(sys.stdin)
        if request["version"] != 1 or request["stage"] != "files":
            raise ValueError("expected a version 1 files request")
        for key in ("report", "recording"):
            path = Path(request[key]["path"])
            if not path.is_file():
                raise ValueError(f"{key} path is not readable")
        transcript = request["transcript"]
        if transcript is not None and not Path(transcript["path"]).is_file():
            raise ValueError("transcript path is not readable")
        settings = request["settings"]
        destination = settings.get("destination", "archive")
        recording_filename = request["recording"]["filename"]
        if not isinstance(recording_filename, str) or not recording_filename:
            raise ValueError("recording filename must be a nonempty string")
        path = settings.get("path", f"{Path(recording_filename).stem}.transcript.json")
        if not isinstance(destination, str) or not isinstance(path, str):
            raise ValueError("destination and path must be strings")
        if not any(item["id"] == destination for item in request["destinations"]):
            raise ValueError("the requested destination is not available")
        if transcript is None:
            raise ValueError("transcript is not available")
        actions = [{"op": "place", "source": "transcript", "destination": destination, "path": path}]
        if settings.get("copy_recording"):
            recording_path = settings.get("recording_path", request["recording"]["filename"])
            if not isinstance(recording_path, str):
                raise ValueError("recording_path must be a string")
            actions.append({"op": "place", "source": "recording_copy",
                            "destination": destination, "path": recording_path})
        uploaded_url = settings.get("uploaded_url")
        if uploaded_url is not None:
            if not isinstance(uploaded_url, str) or not uploaded_url.strip():
                raise ValueError("uploaded_url must be a nonempty string")
            actions.append({"op": "uploaded", "url": uploaded_url})
        delete_recording = settings.get("delete_recording")
        if delete_recording is not None:
            if not isinstance(delete_recording, bool):
                raise ValueError("delete_recording must be a boolean")
            if delete_recording:
                actions.append({
                    "op": "delete",
                    "target": "recording",
                    "sha256": request["recording"]["sha256"],
                })
        response["result"] = {"actions": actions}
    except (KeyError, TypeError, ValueError) as error:
        response["error"] = {"code": "invalid_request", "message": str(error), "retryable": False}
    print(json.dumps(response))
    return int("error" in response)


if __name__ == "__main__":
    raise SystemExit(main())
