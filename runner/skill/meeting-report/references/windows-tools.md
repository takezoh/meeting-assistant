# Windows helper tool

On Windows this run has no shell. Do not expect Bash or PowerShell, `cd`, pipes,
redirection, shell variables or glob expansion. To run any skill helper, call the MCP
tool `mcp__meeting_report__run_script` with one JSON object:

```json
{"script": "<helper>.py", "args": ["<arg>", "..."]}
```

The tool runs one helper with the confined venv Python inside the AppContainer, with the
generator folder as its working folder and the only writable folder. It has no network
and returns a text result containing a JSON object with `exit_code`, `stdout`, `stderr`
and `truncated`. Check `exit_code` and the output before continuing.

Where `SKILL.md` shows `$VENV_PY scripts/<x>.py ...` or `python3 scripts/<x>.py ...`,
use `mcp__meeting_report__run_script` instead. Pass the script file name as `script`
and the arguments after the script path as `args`, each as its own string. Do not pass
the Python executable or the script path in `args`. `$VENV_PY` here means the confined
venv Python that the tool selects itself.

Examples (use the absolute paths in the generator folder):

- `$VENV_PY scripts/build_name_refs.py --app meet --frame <frame> --mapping 'TL=...,TR=...' --out <workspace>/name_refs.npz`
  is `script: "build_name_refs.py"`, `args: ["--app", "meet", "--frame", "<frame>", "--mapping", "TL=...,TR=...", "--out", "<workspace>/name_refs.npz"]`.
- `python3 scripts/extract_frames.py <mp4> --workspace <dir> --times "00:01:30"` is
  `script: "extract_frames.py"` with the same arguments after the script name.
- `$VENV_PY scripts/check_frame.py --app meet --frame ... --refs ... --self ...` is
  `script: "check_frame.py"` with those arguments.
- `$VENV_PY scripts/assign_speakers.py --video ... --participants ... --me ... --refs ... --self ... --workspace ... --out ...`
  is `script: "assign_speakers.py"` with those arguments.
- `python3 scripts/crop_shared.py <frame> --out <workspace>/share.jpg` is
  `script: "crop_shared.py"` with those arguments.
- `$VENV_PY scripts/lexicon.py seed --names "..."`, `... suggest --segments ... --out ...`
  and `... add ...` use `script: "lexicon.py"` with the same arguments.
- `$VENV_PY scripts/build_html.py --title ... --subtitle ... --segments ... --minutes ... --out ...`
  is `script: "build_html.py"` with those arguments. For a custom template add
  `--template <generator>/report_template.html`; keep `--out` at the report path named in
  the prompt.
- `$VENV_PY scripts/build_markdown.py` takes the same meeting inputs as `build_html.py`
  and writes `report.md`; use `script: "build_markdown.py"` and do not pass `--template`.

`propose_tiles.py` is not available on Windows (it needs macOS modules). Read one frame
of each layout with the Read tool and measure the mapping by hand; use neutral labels when
the tile names cannot be read. Everything else in steps 4 to 8 follows `SKILL.md`.

Your working folder and temporary folder are outside the generator folder. Name the
generator folder explicitly in every tool path: use the Glob tool to list frames, for
example pattern `minutes/*.jpg` with the generator folder as the path, and pass explicit
file paths to the helpers. The tool does not expand globs, and there is no shell for
pipes, command chaining or ad hoc Python. Write intermediate text and JSON files with the
Write and Edit tools inside the generator folder. The helpers call `ffmpeg` and `ffprobe`
from the prepared runtime themselves.
