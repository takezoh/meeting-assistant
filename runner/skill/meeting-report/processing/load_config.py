"""Convert an adjacent processing.toml into the runner's JSON input."""
import argparse
import json
from pathlib import Path
import sys
import tomllib


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("toml", type=Path)
    path = parser.parse_args().toml
    try:
        with path.open("rb") as config:
            data = tomllib.load(config)
        print(json.dumps(data, ensure_ascii=False, allow_nan=False))
    except (OSError, ValueError, TypeError) as error:
        print(f"{path}: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
