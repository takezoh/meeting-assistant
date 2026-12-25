#!/usr/bin/env python3
"""Example destination stage. Return a route to a private archive."""
import json
import sys


def main():
    response = {"version": 1, "stage": "destination"}
    try:
        request = json.load(sys.stdin)
        if request["version"] != 1 or request["stage"] != "destination":
            raise ValueError("expected a version 1 destination request")
        folder = request["settings"]["subdirectory"]
        if not isinstance(folder, str) or not folder.isascii() or not folder.isalnum():
            raise ValueError("subdirectory must contain only ASCII letters and digits")
        if not any(item["id"] == "archive" for item in request["destinations"]):
            raise ValueError("archive destination is not available")
        response["result"] = {
            "destination": "archive",
            "path": f'{folder}/{request["artifact"]["filename"]}',
        }
    except (KeyError, TypeError, ValueError) as error:
        response["error"] = {"code": "invalid_request", "message": str(error), "retryable": False}
    print(json.dumps(response))
    return int("error" in response)


if __name__ == "__main__":
    raise SystemExit(main())
