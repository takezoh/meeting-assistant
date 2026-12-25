"""The standard processing scripts' UTF-8 JSON envelope."""
import json
from pathlib import Path
import sys


class StageError(Exception):
    def __init__(self, code, message, retryable=False):
        super().__init__(message)
        self.code = code
        self.retryable = retryable


def invalid_request(message):
    return StageError("invalid_request", message)


def absolute_path(value):
    if not isinstance(value, str) or "\x00" in value or not Path(value).is_absolute():
        raise invalid_request("expected an absolute path")
    return Path(value)


def run(stage, process):
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    envelope = {"version": 1, "stage": stage}
    try:
        try:
            request = json.load(sys.stdin)
        except (ValueError, RecursionError) as error:
            raise invalid_request(f"invalid request JSON: {error}") from error
        if (not isinstance(request, dict) or type(request.get("version")) is not int
                or request["version"] != 1 or request.get("stage") != stage):
            raise invalid_request(f"expected a version 1 {stage} request")
        envelope["result"] = process(request)
    except StageError as error:
        envelope["error"] = {"code": error.code, "message": str(error), "retryable": error.retryable}
    except (KeyError, TypeError, ValueError) as error:
        envelope["error"] = {"code": "invalid_request", "message": str(error), "retryable": False}
    except OSError as error:
        envelope["error"] = {"code": f"{stage}_io", "message": str(error), "retryable": True}

    print(json.dumps(envelope, ensure_ascii=False, allow_nan=False))
    return int("error" in envelope)
