# Replace meeting processing stages

The runner selects recordings and runs three stages in order. `transcribe` produces a transcript, `generate` produces one report, and `destination` selects where the runner publishes it. An optional fourth `files` stage can run file operations after the report is placed, with the bundled files program or a script; see [File operations after a recording](#file-operations-after-a-recording). To run only transcription and never generate reports, set `"generate": false` in the runner's JSON settings (see [the runner README](../README.md)). A recording transcribed this way is marked for named generation only: switching `generate` back to `true` makes minutes for recordings transcribed from then on, not for that backlog, and `status` shows such a waiting recording as `transcribed <path>; generation requires run-one` (or `transcribed, transcript missing; generation requires run-one`). Ask for one recording with `run-one <recording>`; it uses the kept transcript or transcribes the recording again when the transcript is missing. On the first run of this version, untouched pre-upgrade `minutes` entries become named-only too, also when generation is already on; entries that show a started generation keep their retry. A pending delivery of an already generated report still finishes while generation is off.

## Configure a replacement

Place `processing.toml` beside the runner's JSON configuration. With `--config /path/to/config.json`, the runner reads `/path/to/processing.toml`. You can continue to use the existing JSON config and state.

| TOML table | Settings |
| --- | --- |
| `[transcribe]` | Optional `script`; `read` lists extra files and directories a custom transcription script may read |
| `[generate]` | Optional `script` |
| `[destination]` | Optional `script` |
| `[transcribe.settings]` | For the bundled stage: optional `engine`, `diarizer` and `languages`; for a custom script: the raw table passed to the script as a JSON object |
| `[generate.settings]` | For the bundled stage: optional `instructions` and `template` paths and `format` (`html` or `markdown`); for a custom script: the raw table passed to the script as a JSON object |
| `[destination.settings]` | For the bundled stage: optional `destination`, `path` and `copy_recording`; for a custom script: the raw table passed to the script as a JSON object |
| `[files]` | Optional `script`, `network` and `allow_delete_recording`; see [File operations after a recording](#file-operations-after-a-recording) |
| `[files.settings]` | For the bundled files program: `place` and `delete_recording`; for a custom script: the raw table passed to the script as a JSON object |
| `[destinations]` | IDs mapped to absolute paths of private local output roots |

A script path is absolute or relative to `processing.toml`. On macOS and Linux the runner starts a replacement directly as an executable, so a script needs an executable bit and a shebang for an interpreter available under the runner's isolation. On Windows only an explicit local `.exe` or `.py` file is accepted; see [Windows replacement scripts](#windows-replacement-scripts). Pass options in its settings table. Use JSON-compatible TOML values, such as a quoted string for a date. A stage with no `script` uses its bundled implementation; the files stage runs only when `[files]` has a `script` or a nonempty `[files.settings]` table, and otherwise does nothing. `[files]` accepts only `script`, `settings`, `network` and `allow_delete_recording`; `read` is refused there like for the other stages besides transcribe. `network` present at all, even as `false`, requires `files.script`, and `allow_delete_recording` requires `files.script` or `[files.settings]`. Unknown keys are refused naming `files` and the key. The runner always supplies the reserved `recordings` destination, whose root is the recordings folder: the explicit `recordings` setting, or the folder meeting-assistant reports when that setting is absent.

### Bundled transcription settings

Without settings the bundled transcriber runs the same commands as before. `[transcribe.settings]` can choose its engine, diarizer and languages:

```toml
[transcribe.settings]
engine = "cohere"
diarizer = "pyannote"
languages = ["ja", "en"]
```

- `engine` is `"cohere"` (the default) or `"reazon"`.
- `diarizer` is `"nemotron"` (the default) or `"pyannote"`.
- `languages` is a nonempty list of unique, case-sensitive codes. With Cohere, one code becomes `--language CODE` and must be one of `en`, `fr`, `de`, `it`, `es`, `pt`, `el`, `nl`, `pl`, `zh`, `ja`, `ko`, `vi` or `ar`. Two or more entries become `--languages CODE,...` and must use `ja`, `en`, `zh` and `ko`; the first entry is the fallback when detection finds no candidate in the list. Reazon is Japanese-only, so it accepts no `languages` or `["ja"]` and passes no language option.

Omitted fields pass no option. Unknown keys, unknown engines or diarizers, and invalid language lists are refused when the settings are loaded, naming the stage and key, before any recording is considered. A custom script is not restricted to these keys and receives its raw settings table as before. A runner from before these settings (460dbd6) accepts the table, but its bundled transcriber ignores it and runs with its defaults.

### Bundled generation settings

Without settings the bundled generator writes HTML with the skill's default template and the
skill's own Step 7 procedure. `[generate.settings]` can supply a Step 7 instructions file, an
HTML template, or Markdown output:

```toml
[generate.settings]
instructions = "./minutes-instructions.md"
format = "html"
template = "./report_template.html"
```

Two templates are provided to start from. [`minutes-template.md`](processing/minutes-template.md)
holds the skill's default Step 7 outline as an instructions file: copy it next to
`processing.toml`, edit the sections and point `instructions` at the copy. The skill's own
[`report_template.html`](../skill/meeting-report/assets/report_template.html) is the default HTML
template: copy it, change its look and point `template` at the copy.

- `instructions` is a file path, absolute or relative to `processing.toml`. It replaces only the
  content-and-structure outline of Step 7. The prompt keeps steps 4–6 and 8, the evidence and
  name-dictionary rules, the runner's tool and write rules, and treating meeting content as
  data. Instructions cannot change the runtime, add reads, alter tool rules, or override the
  output format.
- `format` is `"html"` (the default) or `"markdown"`. Markdown writes one `report.md` with an
  H1 title, metadata line, minutes narrative, and `## Transcript` with every tagged turn in
  order, and places it as `<recording stem>.md`.
- `template` is an HTML template path, absolute or relative to `processing.toml`. It is
  refused with `format = "markdown"`. A template must contain exactly one `{{MINUTES_BODY}}`
  and one `{{TRANSCRIPT_BODY}}`; `{{TITLE}}`, `{{SUBTITLE}}`, `{{SPEAKER_CSS}}` and
  `{{SPEAKER_KEY}}` are optional, and unknown `{{UPPER_CASE}}` tokens are refused.

Both files must be nonempty regular UTF-8 files of at most 1 MiB and are read once when the
settings load. The runner copies them into the generator folder as `minutes-instructions.md`
and `report_template.html` before Claude starts, and the prompt names them. With a custom
template Claude passes `--template` to the skill's `build_html.py`; with Markdown it runs
`build_markdown.py` with the same meeting inputs instead. Unknown keys and invalid files or
placeholders are refused before any recording is considered. On Windows these settings take
effect once the container lane is ready (see [Windows replacement scripts](#windows-replacement-scripts)
and the README); while minutes are off they are validated and left unused. A runner from before
these settings (460dbd6) accepts the table, but its bundled generator ignores it and writes the
default HTML report.

### Bundled destination settings

Without settings the bundled destination stage keeps the report beside the recording as before.
`[destination.settings]` can choose another root from `[destinations]`, a path pattern below it,
and a copy of the recording beside the report:

```toml
[destinations]
archive = "/path/to/private/meeting-reports"

[destination.settings]
destination = "archive"
path = "{year}/{month}/{day}/{app}/{stem}{suffix}"
copy_recording = true
```

- `destination` is an ID from `[destinations]`, or `recordings` (the default).
- `path` is a slash-separated relative path below the destination root. It expands
  `{year}`, `{month}`, `{day}`, `{app}`, `{stem}` and `{suffix}` in one pass. The date
  tokens are zero-padded from the recording's local start time in its file name. `app` is the
  probed application metadata, or `unknown`; filesystem delimiters, control characters and
  Windows-invalid characters in it are replaced with `-`. `stem` is the recording's original
  stem, and `suffix` is the artifact extension including its dot, with the usual MIME fallback.
  Without `path` the default `<recording stem><suffix>` naming and its report-marker and length
  fallbacks are used. Missing folders below an existing root are made one directory handle at a
  time without following links, with mode 0700 on macOS and Linux. A missing root waits and is
  never created; a link below the root is refused. Expanded names, including the reserved
  `.mmr-` placement prefix, a trailing dot or space, and Windows device names, are checked before
  generation is started when the inputs are known. A known report or copy target collision found
  before generation uses an attempt on each run; after `max_attempts` the recording is held and is
  not retried automatically, and `run-one` does not clear a held entry.
- `copy_recording` (default `false`) publishes a copy of the original recording under the
  report's parent with the recording's original basename. If that path is the original itself,
  the recording is already in place and no copy is made. Otherwise the copy is placed after the
  report with its own no-overwrite receipt and receipt ID (the report artifact's receipt ID with
  `-recording` appended), streaming from the opened recording and checking its size and
  modification time again before sealing. The original recording is never moved, changed or
  deleted. A conflicting target is a visible copy error and is never overwritten. The report's
  completion is kept together with the pending copy; move or remove the conflicting file and run
  `run-one <recording>` or the next run to place the copy without generating the minutes again.
  After an interruption before or after the copy's link, the next run or `run-one` resumes only
  the copy from the kept verified report and its receipt, without calling generation again. When
  the copy disposition is saved, both the report and copy receipts are removed idempotently.

Both the destination ID and the static pattern grammar are checked when `processing.toml` is
loaded. Unknown keys, unknown destination IDs and unsafe path components are refused with the
stage and key named. A custom destination script is not restricted to these keys and receives
its raw settings table as before; the runner still does not create folders below a path returned
by a custom script. On Windows these settings take effect once the container lane is ready; while
minutes are off they are checked and left unused. A runner from before these settings (R3b, or
460dbd6) accepts the table, but its bundled destination stage ignores it, so the report goes to
the default place beside the recording. An
earlier runner (R3b or 460dbd6) also reads a state entry with a pending copy but ignores
`make_parents` and `copy`, cleans up the published delivery and drops those fields when it next
saves the state, so the copy is not made.

### File operations after a recording

`[files]` adds an optional fourth stage after the report is placed and its completion is recorded. Without a files script or `[files.settings]` nothing changes. The program that runs, bundled or a script, does not write to the recording, destinations or job folder itself: it returns file operations and the runner carries them out. Only the runner writes into destinations and moves a recording to the trash, so its checks below hold whichever program decided ([the decision](adr/adr-20261225-run-each-step-as-a-program-of-its-own.md)).

The bundled files program, `skill/meeting-report/processing/files.py`, runs when `[files.settings]` is set and no `files.script` is. It returns one `place` for each entry of `place`, and a `delete` of the recording when `delete_recording = true`. It reads none of the inputs, needs no network and records no upload:

```toml
[destinations]
archive = "/path/to/private/meeting-archive"

[files]
allow_delete_recording = true

[files.settings]
delete_recording = true

[[files.settings.place]]
source = "transcript"
destination = "archive"
path = "{year}/{stem}.transcript{suffix}"

[[files.settings.place]]
source = "recording_copy"
destination = "archive"
path = "{year}/{stem}{suffix}"
```

Each `place` entry needs `source` (`report`, `transcript` or `recording_copy`), `destination` (a configured destination or `recordings`) and `path`, a pattern with the bundled destination's placeholders. `{suffix}` is the source's own suffix: the report's, `.json` for the transcript, and the recording's for a recording copy. `delete_recording = true` requires `allow_delete_recording = true`. The runner refuses unknown keys, unknown sources or destinations and invalid patterns when it reads `processing.toml`, before any recording. A `transcript` place for a recording without a cached transcript fails that recording's files stage without retrying, and nothing of its plan is carried out.

A files script instead takes its own settings, and it can also record uploads:

```toml
[files]
script = "./after.py"
network = false
allow_delete_recording = false

[files.settings]
destination = "archive"
path = "transcript.json"
uploaded_url = "https://example.invalid/upload"
```

The files stage runs after the primary report is published, its completion is saved, and any planned recording copy beside the report has been placed. It runs even while generation is off, and pending files work is resumed from state even when the recording is no longer in its folder. Like transcription, it does not start while a recording is being made, by the same check (a file in `in-progress/` written within `recording_threshold_sec`): a report placed during a meeting keeps its files work for a later run. A files script that is running when a recording starts is stopped, and so is the copy of the recording made for it; that stop does not use up an attempt, and the stage starts again from the script after the recording. The script receives one `files` request containing read-only staged copies of the report, the cached transcript when one exists (`transcript` is `null` otherwise), and the original recording; the recording path is a staged byte copy on every system, and its SHA-256 is computed while that copy is made. The script runs with a private writable scratch folder as `TMPDIR`, no writable grant on the inputs, destinations or recordings folder, and the same process limits and confinement as the other confined stages. The runner validates the whole response before applying any action: places may name only a configured destination (including `recordings`) and a supplied source (`report`, `transcript`, or `recording_copy`), may not create folders below the root, and may not target the original recording's path; a transcript place is refused when no transcript was supplied.

Actions are applied in response order except that all places run before deletes (a stable partition preserves order within each kind):

- `place` publishes a copy of the report, the cached transcript or the original recording under a configured destination, using receipt ID `<artifact id>-files-<index>` and never overwriting an existing file. After a placement succeeds the runner saves the cursor advance and then cleans that action's receipt; a cleanup failure is only a warning. An interrupted placement is reconciled with its receipt on a later run, and temporary placement files are removed before retrying. A recording copy checks the saved size and modification time and the SHA-256 before sealing. No folders are made below the destination root.
- `uploaded` records an opaque nonempty URL of at most 2048 bytes without control characters in state and the log. The runner does not send anything or retry uploads; a script that uploads should use `meeting.id` as its idempotency key where the service accepts one.
- `delete` asks the runner to move the original recording to the operating-system trash. It is refused, and does not fail the stage, unless the files stage is still configured (a `files.script` or `[files.settings]`), `allow_delete_recording = true` is set live and was also recorded in the saved plan, the completion record exists and the primary report is still at its recorded place, the requested SHA-256 is 64 hexadecimal digits matching the staged recording, and the opened original still has the saved size, modification time and SHA-256. A successful move is logged and notified as `Recording moved to the trash`. On macOS the runner opens the recording and the user's existing private `~/.Trash` without following links and moves it with an exclusive descriptor-relative rename, using a fresh name on collision; it refuses cross-device moves and any error and never unlinks or copies-then-unlinks. On Linux a delete is refused with `moving a recording to the trash is not supported on this system yet`. On Windows the runner opens the recording without following links and checks its saved size, modification time and SHA-256. It goes on only when the volume is a fixed local drive, its file system is NTFS or ReFS, and its Recycle Bin is set to keep files: the `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\BitBucket\Volume\{GUID}` key has `NukeOnDelete` = 0 and `MaxCapacity` larger than the file size rounded up to MiB, neither the `HKCU` nor the `HKLM` `Software\Microsoft\Windows\CurrentVersion\Policies\Explorer` key sets `NoRecycleFiles` = 1, and querying the bin succeeds. Missing or malformed values and a volume without a Recycle Bin that keeps files (for example Google Drive for desktop, network or removable drives) are refused. The runner does not ask the Shell to delete: the Shell erases a file it decides it cannot recycle, without asking, also with undo requested. Instead the runner renames the recording on its own volume, without copying and without replacing anything, into the user's Recycle Bin folder `<volume>\$Recycle.Bin\<user SID>\$R<id><ext>`, and writes beside it the `$I<id><ext>` record from which the Recycle Bin lists the recording with its original folder and restores it. The folder is used only when it is owned by the user, SYSTEM or Administrators and its access list allows nobody else, as the folders Windows makes are, and when `$Recycle.Bin` has such an owner and gives nobody else a right to delete, delete children or change its owner or permissions; any user can create folders in `$Recycle.Bin`, so one made by someone else is refused. Both folders are held open, without allowing them to be deleted or renamed, until the move has finished. If that folder does not exist yet (Windows creates it the first time something on the volume is deleted in File Explorer), is not private, or the record or the rename fails, the delete is refused, the record is removed and the recording stays in its folder. A delete on Windows therefore either puts the recording in the Recycle Bin or leaves it where it was; it never erases it.

`network` defaults to `false`, and all other processing stages stay offline. `network = true` is not limited to the Internet on macOS and Linux; there the script can reach what your own account can reach over the network, so turn it on only for a script you trust as much as your account:

- On Linux the script shares the host's network namespace (Bubblewrap runs without `--unshare-net`), and the system resolver and CA paths are mounted read-only. It can connect to the Internet, to the local network, to services listening on loopback (`127.0.0.1`, `::1`) and to abstract Unix-domain sockets. Unix-domain sockets that live as files stay out of reach unless their path is among the script's mounted inputs.
- On macOS the sandbox profile allows every outbound network operation (`network-outbound` without a filter), sockets, the DNS, trust and configuration services, and the resolver, hosts and SSL files. The script can connect to the Internet, to the local network, to services on loopback and to Unix-domain sockets by path, for example Docker Desktop's `~/.docker/run/docker.sock`.
- Neither of these was run on a Mac or a Linux host; the descriptions follow the sandbox arguments the runner passes.

On Windows the files script runs in the ready container lane with the one enabled `internetClient` AppContainer capability when `network = true`, and with no capabilities when it is `false`. Only that files script call receives the capability; every other replacement stage, the stage 2 broker and the offline self-check keep zero capabilities, and the shared profile, ACLs and firewall are unchanged. A failure to build the capability refuses the script before it starts. It can connect to the Internet; Windows' AppContainer network isolation keeps loopback and the local network out of reach, which would need the `privateNetworkClientServer` capability and a loopback exemption that the runner does not give. Measured on this project's Windows PC on 2026-12-25: a confined Python reached `example.com:443` with the capability and not without it; loopback and the local network were not tried.

Each files invocation charges one attempt before its effects and saves that attempt, so a crash leaves the attempt charged and the next run starts another. A place action whose destination root cannot be opened waits for a later run: the attempt charged for that invocation is given back, and the saved plan and cursor stay where they were, like a report waiting for its destination. A retryable script error, timeout, placement action failure or interruption waits for a later run and does not run again in the same invocation. The files script is stopped after 90 minutes, the same limit as transcription. A non-retryable script error, the attempt limit (`max_attempts`), or a files stage removed (no script and no settings) before the plan is saved ends in a terminal finished state with its error, logs and notifies `Files stage gave up`, and leaves the placed minutes and their status as they are. If pending files work is found without its saved delivery record, it also ends as finished with that error in a log line, leaving the recording's status and completion alone. The files marker stays on the entry after finishing, so report recreation and `run-one --redo` never run the files stage twice for the same recording. The verified report and placement receipts are retained until files work finishes, then the usual delivery cleanup runs. The [example script](processing/after.py) places the transcript as `<recording stem>.transcript.json` by default, optionally places a recording copy, records an uploaded URL, and, when `delete_recording` is true, asks to move the recording to the trash; copy it beside `processing.toml` and make it executable on macOS and Linux.

### Read access for a custom transcriber

`[transcribe] read` grants a custom transcription script read-only access to extra existing paths, such as its own virtual environment and model cache. Each entry is an absolute path or a path relative to `processing.toml`. It requires a transcribe `script`.

```toml
[transcribe]
script = "./transcribe_local.py"
read = ["../models", "/path/to/venv"]
```

The runner resolves the paths once. On macOS it allows literal-file or subpath reads for the listed files or directories; on Linux it mounts them read-only while the output folder remains the only writable mount. On Windows the runner copies each file or directory into a read-only snapshot under `staging\transcribe-reads\<hash>\reads\<zero-based-index>\<basename>` and gives the attempt a read grant only on that snapshot. The snapshot is made once for each source identity (path, size, modification time and file ID) and reused while the source is unchanged. The attempt receives `MMR_TRANSCRIBE_READ_ROOT` pointing at the folder containing `reads\`, so entry `i` named `b` is at `%MMR_TRANSCRIBE_READ_ROOT%\reads\<i>\<b>`; the environment is not otherwise passed through. On Windows missing paths, non-local or device paths, reparse points, hard-linked files, non-regular entries, and sources overlapping the recordings folder, jobs, staging, logs, support folder, state file or lock file are refused before any recording is considered; directory walks also refuse links and hard links. On all systems the script cannot write to the granted paths, keeps the stripped environment and no network, and has the existing limits. Paths overlapping the writable output or system and device roots are refused. The other stages accept no `read` setting. A runner from before `read` (460dbd6) refuses a `processing.toml` that contains it as an unknown key.

### Windows replacement scripts

Windows replacement scripts run only after the installation's container lane is ready. A `processing.toml` with a `script` in `transcribe`, `generate`, `destination` or `files` is a lane: `install` or `setup` creates the `MeetingMinutesRunner` AppContainer profile, copies Python and ffmpeg/ffprobe into runner-owned storage, grants the profile read access to those copies and the installed skill, runs the offline self-check, and writes the `self-check.json` pass record before the script can run. `setup --check` reports that readiness without changing anything. Setup reads `processing.toml` with the installed skill's own `load_config.py` loader (Python `tomllib`, run with `-B` so the check stays read-only), so the documented form

```toml
[transcribe]
script = "./replacement.py"
```

and the same form under `[generate]`, `[destination]` or `[files]`, as well as inline tables and dotted keys the loader accepts, are recognized the same way runs recognize them. If the settings, installed skill or skill venv needed to read the file are missing, or the TOML is invalid, setup reports the lane as not prepared instead of ready. When a run finds the pass record missing, invalid, or for another runner version or Windows build, and the lane is provisioned, it reruns the offline self-check first. On success it writes the record and continues. On failure it records the failure with the runner version and Windows build and does not run the check again until one of those changes or setup/install runs again: for a configured replacement script the run is refused with the pass-record message and the script's stage and `script` key before any recording, job or state file is touched; when only minutes are opted in, minutes wait as they do while generation is off and bundled transcription continues. The run log and `status` say why minutes or replacements are off. Turning the last lane off and `uninstall` remove the grants, runtime copies, record, failure record and profile; a transcription-only install creates none of them.

Accepted script forms:

- an explicit local drive path ending in `.exe`, started directly; or
- an explicit local drive path ending in `.py`, started with the copied confined venv Python as `python -B -E -s -X utf8 <staged script>`.

A `.py` file with a shebang is accepted because it always runs with the copied Python. The runner refuses, naming the stage and `script` key: command strings (a nonexistent path with whitespace or quotes), `.cmd`, `.bat`, `.ps1`, `.psm1`, `.com`, `.vbs`, `.js` and `.sh`, shell or interpreter executable names (`cmd.exe`, `powershell.exe`, `pwsh.exe`, `bash.exe`, `sh.exe`, `zsh.exe`, `wsl.exe`, `cscript.exe`, `wscript.exe`, `python.exe`, `pythonw.exe`, `py.exe`), extensionless scripts with `#!`, links, reparse points and non-regular files.

Each attempt copies its validated script into `attempt\script\` and starts it there without a shell. The request is one JSON object on stdin and the response is one JSON object on stdout, as in the protocol below. The container has no network by default: only the files stage call with `[files] network = true` receives the `internetClient` capability, and every other stage, the stage 2 broker and the offline self-check run with zero capabilities. The runner and broker never start a shell for stage 2 or replacement calls (`cmd.exe` can start in an AppContainer and the offline self-check uses it). The runner grants per attempt read/execute on the staged inputs, script and read-only generator folder (for generate), and read/write/create/delete only on the attempt's output and scratch folders (not for destination); `TMPDIR` points at scratch and `PATH` at the copied media folder. The container's own writable storage includes the profile package folder emptied before each call and its own registry storage, `HKCU\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Storage\<SID>`. The runner and bundled helpers never read or trust that registry storage; only a person's own replacement script could read or write it, and it persists across attempts until the profile is removed. Do not keep secrets or cross-meeting state there. The runner validates and copies outputs after the process tree has stopped and alone publishes destination files.


The configured recordings, jobs, and destination roots can be symlink aliases. The runner resolves them at startup. Generated paths and report routes below those roots are still opened without following links.

To try a destination replacement, copy `processing.example.toml` as `processing.toml` and place `archive.py` beside it. Make `archive.py` executable and replace the example archive root with a private directory. Create its `team` subdirectory before running the example. The script selects that subdirectory and keeps the artifact's filename. [Example TOML](processing/processing.example.toml) · [Example script](processing/archive.py)

Use this command with an isolated configuration and a synthetic recording in its recordings folder.

```sh
meeting-minutes-runner run-one /path/to/synthetic/2026-01-02_10-00-00_Manual.mp4 --config /path/to/test/config.json
```

Use `meeting-minutes-runner run -v --config /path/to/test/config.json` to exercise automatic recording selection. See [the runner README](../README.md) for prerequisites and the legacy JSON settings.

## Stage protocol, version 1

Each script reads one UTF-8 JSON object from stdin and writes one UTF-8 JSON object to stdout. Write logs to stderr. The [JSON Schema](processing/protocol.schema.json) describes requests, responses, and the transcript file.

Every request carries `version: 1`, `stage`, `settings`, and `meeting` at the top level, alongside the fields for that stage. `meeting` carries `id` (stable across retries), `started_at` (RFC 3339), `duration_ms`, `recording_filename`, and optional `title`, `application`, and `ended_at` (RFC 3339).

On success, exit zero and write `version`, `stage`, and `result`. The example destination selects a route in the archive.

```json
{"version":1,"stage":"destination","result":{"destination":"archive","path":"team/report.html"}}
```

On failure, exit nonzero and write `version`, `stage`, and `error`. Set `retryable` if a later runner invocation can try again. The example destination rejects an invalid setting with this response.

```json
{"version":1,"stage":"destination","error":{"code":"invalid_request","message":"subdirectory must contain only ASCII letters and digits","retryable":false}}
```

### Transcribe

The request includes `audio` and `output_dir`. `audio` has exactly one `remote` and one `microphone` track. Each item provides its `role`, absolute `path`, `sample_rate` in Hz, and `channels`.

Write a transcript JSON file under `output_dir` and return its relative path as `result.transcript`. Use these fields in the transcript.

- `version` is `1`. `language` is a language tag or `null` if unknown or mixed.
- `speakers` is an array of unique `id` values with `source` (`remote` or `microphone`) and optional `name`.
- `segments` is an array of `id`, `start_ms`, `end_ms`, `source`, `speaker` (a speaker ID), and `text`, with optional `confidence` between 0 and 1. Segment IDs are unique. Each segment's source must match its speaker's source. Times are relative to the recording start and the end must be at or after the start. Overlap and gaps are valid. Use empty arrays for silence.
- `metadata` is an optional JSON object. Its contents travel with the transcript.

The standard stage uses the skill's existing two-track ASR and diarization. Its public transcript includes source-qualified speaker labels. Private ASR sidecars preserve data such as speaker embeddings and microphone levels for the standard generator's speaker assignment. Its `settings` table has the optional bundled transcription fields described above.

### Generate

The request includes `transcript: {path, language}`, `frames: [{timestamp_ms, path}]`, `generator_dir`, and `output_dir`. The transcript and frame paths are absolute, with frame timestamps relative to the recording start. A replacement generator gets the validated transcript and frames. Its inputs exclude the recording, the extracted audio tracks, and the standard transcription's private sidecars.

Write a single report under `output_dir`. Return `result.artifact` with a relative `path` and a `media_type` such as `text/html`, `text/markdown` or `application/pdf`. Optional `result.metadata` fields are `title`, `summary`, `participants` (array of strings), `tags` (array of strings), and `custom` (object). The standard stage runs the bundled skill with the runner's restricted Claude arguments and produces HTML by default, or Markdown when `[generate.settings] format = "markdown"` is set; the generation plan names the report file and media type.

### Destination

The request includes `artifact: {filename, media_type, size_bytes}`, `metadata`, and `destinations: [{id, label}]`. Return a `result.destination` from the supplied IDs and a `result.path` relative to that destination's root, including the target filename. The runner owns all writes to the destination. The script gets report metadata and size.

The standard stage selects `recordings` and uses the recording's stem and the artifact's suffix. When the artifact has no suffix, it uses a suffix for known media types or keeps the artifact's filename. Standard HTML is published as `<recording stem>.html` and standard Markdown as `<recording stem>.md`.

### Files

The request includes `report`, `transcript`, `recording` and `destinations`. `report` has the staged readable `path`, `filename` (the artifact's original leaf), `media_type`, `size_bytes`, `metadata`, `destination`, and the informational absolute host `placed_path` from the saved completion. `transcript` is `{path}` for the staged cached transcript or `null` when none exists. `recording` has the staged `path`, its `filename`, `size_bytes`, and its `sha256`; the path is a staged byte copy of the original on every system. All staged inputs are read-only copies in the attempt. `destinations` lists `{id, label}` as for the destination stage.

On success, return `result.actions`, an array of actions. Each action is one object with an `op`: `place` with `source` (`report`, `transcript` or `recording_copy`), `destination`, and `path`; `uploaded` with a nonempty opaque `url` of at most 2048 bytes without control characters; or `delete` with `target: "recording"` and a 64-digit hexadecimal `sha256` (checked case-insensitively at the delete gate). Unknown fields and unknown ops are refused. The whole response is validated before any action runs. The example files script records an upload.

```json
{"version":1,"stage":"files","result":{"actions":[{"op":"place","source":"transcript","destination":"archive","path":"transcript.json"},{"op":"uploaded","url":"https://example.invalid/upload"}]}}
```

## Publication and retries

Inputs are read-only. Put returned files in the invocation's private `output_dir`. Return slash-separated relative paths. Paths must stay within their assigned directory, use regular single-link files, and avoid empty, `.` and `..` components, symlinks, backslashes, colons, and control characters. Each component is at most 255 UTF-8 bytes and the whole path is at most 4096 bytes. The runner verifies paths and files before using them.

The runner leaves the original recording in place and publishes without overwriting an existing file. Once generation succeeds, a publication failure can retry from the verified artifact. An existing adjacent HTML report marks the recording as processed.

The state file records where each report was placed, in `completed`. With a replaced destination stage, a finished recording is not generated again by itself: not when its report is deleted or moved, not when its destination ID points at another folder, and not after a switch from the default destination. `run-one <recording> --redo` generates it again with the current settings. A report made by a named run (including `run-one` on a recording transcribed while `generate` was false) or by `run-one --redo` is not generated again by itself when it is deleted, also at the default destination: `run-one <recording>` generates a deleted default-place report again, and `run-one <recording> --redo` generates one at another destination again. Before you switch from the default destination and tidy away the old HTML files, let the runner run once while they are still there. It can only record the reports it sees.

Custom scripts receive a 128 MiB per-file process limit. Bundled scripts inherit the runner's file-size limit so ASR can populate its model cache. Output streams, returned files, and stage runtime have separate limits.

After a runner interruption, the next run removes abandoned attempts and orphaned verified artifacts from jobs it knows about. `run-one` does this for the named recording. An unfinished delivery keeps its verified artifact and sealed receipt so publication can resume. The runner reserves the hidden names `.mmr-copy-artifact-*` and `.mmr-artifact-*` beside a report during publication, and the corresponding names with `-recording` appended for a recording copy, and uses the recorded artifact ID and route to remove those files. It keeps the cleanup record until the verified artifact and both receipts, when a copy was planned, have been removed. A completed report with a pending copy is resumed as delivery-only work, also while generation is off.

The runner can only clean up locations it can still reach through the current config and state. Known jobs remain eligible for cleanup even if their recording is absent. Earlier copy files named independently of the artifact and receipts whose delivery records were already discarded cannot be attributed safely and may remain. A moved destination may leave files at its old location, and an unfinished delivery may keep its sealed receipt and artifact while the recording is missing or held. An inaccessible destination can defer cleanup until it is available again.

While the root of a destination cannot be opened, the generated report waits. No attempt is used, and a later run places it. For a custom destination script a missing folder below the root is a failure like any other, because the runner does not make folders there; with a bundled `path` pattern the runner makes the folders below the root as described above.

## Verify offline

Use Python 3.12 or later and a checkout with the Cargo dependencies already cached.

```sh
python3 scripts/verify-processing.py --macos
```

This command requires a Mac and runs the standalone script tests and the runner CLI against isolated recordings, config, state, jobs, and destinations. On Linux, run `python3 scripts/verify-processing.py` with Bubblewrap and working user and network namespaces. On Windows, run `python scripts/verify-processing.py`: it uses a throwaway venv, runs the transcription cases and, in a temporary account with a temporary `MeetingMinutesRunner.Test.*` profile, exercises the opt-in setup/install lane, HTML/Markdown generation with instructions and a template, a destination path pattern and recording copy, confined replacement scripts for each stage, and the files stage cases; cases about report link attacks, collisions and redo stay Unix-only. All of these build with `cargo build --offline` unless `--runner` is passed. To use a binary built with the same checked-out skill, pass `--runner /path/to/meeting-minutes-runner`. To run only the bundled scripts and configuration example, pass `--scripts-only`.

The verifier reports the operating system it ran on. It uses a synthetic MP4-shaped input and substitutes media probing, WAV and frame extraction, ASR and diarization, and Claude. The fixture has no video stream. The runner and processing scripts are real. It covers the default pipeline, each script replaced individually, all replacements together, invalid JSON and paths, existing reports, finished minutes that are not generated again, `--redo`, recreation of a deleted default report, an unreachable destination, collisions and publication-only retries, SHA-256 preservation of originals, and `run-one`. This exercise uses no external service and starts no LaunchAgent.
