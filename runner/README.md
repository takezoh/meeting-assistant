# Meeting Assistant: the minutes runner

The part of [Meeting Assistant](../README.md) that turns its finished recordings into minutes without being asked. The recorder is the rest of this repository (`crates/`, `extension/`), a separate program: it holds no transcription or minutes code, and recordings pass from the recorder to the programs here only through the recordings folder. This folder holds the program that runs the steps in order (the runner), the transcription and minutes it starts, and the file operations a person can add; see [Programs](#programs). On a Mac a LaunchAgent watches the recordings folder: the runner transcribes each new meeting and has Claude write the minutes with the `meeting-report` skill, which lives in this repository under [`skill/meeting-report`](skill/meeting-report/SKILL.md). The report appears next to the recording as `<recording>.html`, and a notification says so. On Windows a small watcher transcribes recordings by default; after opting in it also makes minutes with the same skill, confined in an AppContainer. See [Windows](#windows).

## Programs

Each step is a program of its own. The runner starts them one after another and passes each one JSON on standard input ([the stage protocol](docs/processing.md#stage-protocol-version-1)). Each step except recording can be replaced by a script in `processing.toml`; see [Replace meeting processing stages](docs/processing.md).

| Step | Program | What the bundled one does | Replace it with |
| --- | --- | --- | --- |
| Recording | `meeting-assistant`, the rest of this repository | Records each meeting into the recordings folder | — |
| Order, retries and placement | `meeting-minutes-runner` and, on Windows, `meeting-minutes-runner-watch` (`src/`) | Watches the folder, starts each step, places what they make | — |
| Transcription | `skill/meeting-report/processing/transcribe.py` and the skill's `scripts/` (Python) | Two-track speech recognition and diarization | `[transcribe] script` |
| Minutes | `skill/meeting-report/processing/generate.py` on macOS and Linux; `meeting-minutes` (`src/minutes.rs`) on Windows, which runs Claude in the confined lane and serves its one tool. Both run Claude Code with the `meeting-report` skill | An HTML report from `skill/meeting-report/assets/report_template.html` | `[generate] script`, or `[generate.settings]` `instructions`, `template` and `format` |
| Where the report goes | `skill/meeting-report/processing/destination.py` | Beside the recording | `[destination] script` |
| File operations | `skill/meeting-report/processing/files.py`, when `[files.settings]` is set | Chooses copies of the report, transcript or recording to place, and whether to ask for the recording to go to the trash | `[files] script`, which can also record uploads |

Each program can be run and tested alone: it reads one request on standard input and writes one response. The programs decide; only the runner writes into the destinations and moves a recording to the trash, after its own checks, so a replaced step cannot get around them ([File operations after a recording](docs/processing.md#file-operations-after-a-recording)).

Two templates are provided: [`minutes-template.md`](docs/processing/minutes-template.md) for the content of the minutes and the skill's [`report_template.html`](skill/meeting-report/assets/report_template.html) for their look.

## What it processes

A recording qualifies when all of these hold:

- it started after the time the runner was installed (`since` in the settings);
- its app tag is one of `apps`, by default `GoogleMeet` and `ZoomWeb`, the two apps whose tiles the skill can read;
- it has two audio tracks;
- it is at least `min_minutes` long, by default 5;
- it has no report yet.

Manual recordings, Slack huddles and self-tests are left alone. `run-one` processes the recording it is given whatever its app, length and start time; it still needs two audio tracks.

Recordings keep the names meeting-assistant gives them: `<date>_<time>_<label>.mp4`, with `_<n>` when the name was taken. Labels may contain Unicode, dots, hyphens and underscores, so names such as `2026-01-05_09-03-07_会議.mp4` and `2026-01-05_09-03-07_Zoom-2.mp4` are processed. Recordings whose names contain `(`, `)`, `,`, `[`, `]`, `{` or `}` get a job folder with those characters replaced by `-` and a short hash of the name appended, so the job folder is safe for stage 2's permission rules. The recorder's temporary `<stem>.merging.mp4` and other files are ignored. A genuine label ending in `.merging` has the same name as that temporary file and is skipped too.

Deleting the report beside a recording makes the runner write it again. That holds only while reports go to the default place and the minutes were made automatically. With a destination of your own, finished minutes are never made again by themselves, also when the report is deleted or moved, or the destination changes: each time costs up to `max_budget_usd`. A report made by a named run, such as `run-one` on a recording transcribed while `generate` was false, or by `run-one --redo`, is not made again by itself when it is deleted either; `run-one <recording>` makes a deleted default-place report again, and `run-one <recording> --redo` makes one at another destination again. [The decision](docs/adr/adr-20261223-record-completion-apart-from-the-report.md) says why. Run the runner once before moving old adjacent reports: it records only the reports it sees.

## How it works

1. meeting-assistant writes a recording in `<recordings>/in-progress/` and moves it into `<recordings>` when it is finished.
2. The LaunchAgent `local.meeting-minutes-runner` starts the runner:
   - whenever the recordings folder changes;
   - every 10 minutes;
   - at login.
3. The runner takes a lock, so only one runner works at a time. Then it builds its queue from the folder and its state file. It processes one recording at a time, oldest first, and looks at the folder again after each one.
4. **Stage 1** (local, GPU) runs the skill's scripts:
   - probe;
   - audio extraction;
   - transcription of both tracks with diarization;
   - one frame per minute.

   It does not start while a recording is being made, that is, while a file in `in-progress/` was written within the last minute. When a recording starts, it stops; finished steps keep their output.
5. **Stage 2** runs `claude -p` on the job folder. Claude follows steps 4 to 8 of the skill: tile names, speaker assignment, shared screens, the minutes and the HTML. It may run during a meeting.
6. The runner copies the report next to the recording, removes the audio and the copy of the video from the job folder, and notifies.

A failure is retried by a later run, up to 3 attempts. Running out of budget is not retried. A recording that gave up is held and notified. A destination that cannot be reached, such as an unplugged disk, uses up no attempt: the report is kept and placed by a later run. The reasons for this design are in [the decision](docs/adr/adr-20261129-derive-the-queue-from-the-recordings-folder.md).

### What stage 2 may do

Stage 2 reads meeting content, which is untrusted text and images, with a model that can run commands. It runs like this:

- `--restricted`: the user's Claude Code settings, hooks and plugins are not loaded, nor settings left in the job folder.
- No MCP servers (`--strict-mcp-config`).
- `--permission-mode dontAsk`: any tool call that no rule allows is refused.
- The tools are Bash, Read, Write, Edit, Glob and Grep.
  - Bash may run only the skill's venv Python, `ls`, `ffmpeg` and `ffprobe`.
  - Read, Glob and Grep are allowed only in the job folder and the skill.
  - Write and Edit are allowed only inside the job folder.
- A sandbox with its own settings:
  - **network:** none;
  - **reading:** system folders, Homebrew, the skill, its venv and Python, and the job folder;
  - **writing:** the job folder only.
- The runner makes a video-only copy of the recording in the job folder with `ffmpeg` (`-map 0:v:0 -c:v copy -an`), so stage 2 never reads the recordings folder. A write to the copy cannot reach the recording.
- The runner places the report only if it is a regular file with a single name, opened without following links or waiting. It keeps stage 2's logs outside the job folder. When stage 2 ends, the runner kills what is left of its process group.
- Stage 1 runs unconfined, so it never starts on what stage 2 left: when a recording is new or has changed, its job folder is removed first.
- `--max-budget-usd` caps each run, by default 10 USD, and a run is stopped after 90 minutes.

Stage 2 sends the transcript and the screen frames it reads to Anthropic, as an interactive run of the skill does. [The sandbox check](docs/note/note-20261129-stage-2-confinement.md) shows what was refused, and [the check of what stage 2 leaves](docs/note/note-20261130-what-stage-2-leaves-for-a-later-attempt.md) what a later attempt makes of it.

On Windows, stage 2 is confined differently: Claude runs outside an AppContainer with `--restricted`, `--strict-mcp-config`, `--permission-mode dontAsk` and a budget cap, with tools `Read`, `Write`, `Edit`, `Glob`, `Grep` and one MCP tool. Claude has no Bash or PowerShell tool. That tool asks a broker, served by the minutes program `meeting-minutes.exe`, to run one of the skill's helpers with the copied Python inside a zero-capability AppContainer, with no network and only the attempt's folders granted. See [Windows](#windows) and [the Windows confinement decision](docs/adr/adr-20261224-confine-windows-generation-and-replaceme.md).

### Where the recordings folder comes from

`recordings` in the settings names the folder explicitly; when it is set, it wins and meeting-assistant is never asked. Without it, the runner runs the installed meeting-assistant with `--show-paths` and uses the folder it reports:

- on Windows, `%LOCALAPPDATA%\Programs\MeetingAssistant\meeting-assistant.exe`;
- on macOS, `~/Applications/Meeting Assistant.app/Contents/MacOS/meeting-assistant`, or `/Applications/Meeting Assistant.app/Contents/MacOS/meeting-assistant` when the first is absent.

The runner asks again on every `run`, `run-one` and `status` and on `install`. It passes no config to the app and does not read the app's own TOML settings. If meeting-assistant is started with its own `--config`, its `--show-paths` describes the default configuration's folder, so set the folder that recorder uses explicitly in the runner's `recordings` setting when they differ. `meeting_assistant` in the runner settings can name another absolute executable to ask instead, for example a stand-in on Linux; a bare name is refused and PATH is never searched. If the app is missing, exits nonzero, times out or answers with anything but one valid `{"version":1,"recordings":"<absolute path>"}` line, the command stops with one message and no recording uses an attempt. An absent folder reported by the app is treated as empty and is not created; an existing folder that cannot be read is an error. A runner from before this setting (460dbd6) requires `recordings` and refuses the unknown key `meeting_assistant`.

## Install

### Check and install with `setup`

`meeting-minutes-runner setup [--check] [--assistant <path to meeting-assistant.exe>]` checks what the recorder and the runner still need and, where it can, installs it. Run it again until it says every item is ready. `--check` only looks: it changes no file, setting, log, download, registry value or process, and can report model access unverified because it does not contact Hugging Face. Without `--check` it does what is ready and reports the rest.

Each item is reported as one of:

- `ready`: the item is present and usable;
- `missing`: something only the person can do first, with the next step;
- `failed`: an operation tried and failed; fix the error and run the same command again.

The exit code is `0` when every item is ready, `2` when something is missing and waits for the person, and `1` when an operation failed. If the runner is working on a recording, apply changes nothing and asks you to try again when it has finished. A second run continues where the first stopped: it does not rerun the recorder installer, rewrite the runner programs or skill, or restart an already armed watcher. When the tools are present, apply still runs the installed skill's `scripts/setup.py` on every run to check the venv and current model access; that checks pip and installed packages (installing nothing when they are satisfied), switches pyannote telemetry off, and checks Hugging Face metadata and gated-model access, so it may refresh Hugging Face cache metadata and the pyannote telemetry setting.

The items are:

- `recorder`: on Windows, `meeting-assistant` at `%LOCALAPPDATA%\Programs\MeetingAssistant\meeting-assistant.exe` exists and matches the package payload; `setup --assistant <path>` runs that payload's `--install` whenever the installed executable is missing or differs. A small receipt in the runner's support folder records a successful install of that payload, but readiness still requires the installed executable to exist and match. On a Mac it checks that the app installed from its signed disk image is present; `setup` never installs the app.
- `runner`: on Windows, the runner programs, the `meeting-report` skill and settings are installed. A new install writes transcription-only settings (`"generate": false`); existing settings, including an opt-in, are kept. The watcher is not started while anything is missing. On a Mac `setup` does not install the runner; it ends with the install command for the configured mode.
- `recordings`: the recordings folder resolves with the same `resolve_recordings` the runner uses: an explicit `recordings` setting, or the just-installed recorder's `--show-paths` reply. A failure, such as a missing or broken recorder, prints the runner's hint to set `recordings` in the settings or `meeting_assistant` for a recorder elsewhere, and stops the watcher from being armed.
- `ffmpeg` and `ffprobe`: found on `PATH`. Missing items say how to install them and to open a new terminal before running `setup` again (for example `winget install Gyan.FFmpeg` on Windows or `brew install ffmpeg` on a Mac).
- `python`: Python 3.12 or later on `PATH`. Missing items say how to install it and to reopen the terminal.
- `venv`: the skill's venv at the configured `venv_python` path, or `~/.cache/meeting-report/venv` by default, with pip and the skill's Python packages. When the tools are present, setup runs the installed skill's `scripts/setup.py` to create or resume it; a venv whose pip is missing is repaired on the next run. A configured custom venv is checked and explained, never replaced.
- `model access`: access to the gated Cohere and pyannote models, as `scripts/setup.py` reports it. Missing access prints the enrollment links and the venv-local `hf auth login` command, and stops before the watcher is armed. The Nemotron diagnostic is kept but does not block readiness because pyannote can be used instead. `--check` only reports whether a local Hugging Face token is present and marks model access unverified.
- `claude`: when minutes are wanted (the default on a Mac, or existing `"generate": true` on Windows, or `--self-name` at install). Setup looks for the executable and explains that login status is not checked here, that minutes send the transcript and screen frames to Anthropic, and that each run is capped by `max_budget_usd`. It never sends a test prompt. Transcription-only setup skips this item.
- `container`: on Windows, only when minutes or a `processing.toml` replacement script is wanted. Setup reports whether the `MeetingMinutesRunner` AppContainer profile, the runner-owned runtime copies and the offline self-check pass record are ready. `--check` only reports; apply creates and provisions the lane, runs the self-check and writes the pass record before minutes or replacements are enabled. A failure leaves the lane off and says why.
- `watcher`: on Windows, whether the watcher is running and starts at logon. Setup registers and starts it only once every other item is ready; an already armed watcher is left alone.

On Windows the package's `Setup.cmd` runs `meeting-minutes-runner setup --assistant "%~dp0meeting-assistant.exe"` and pauses so the output stays visible. On a Mac run `meeting-minutes-runner setup` (or `--check` first); when the checks pass it ends by printing the install command for the configured mode: `meeting-minutes-runner install --self-name "<your name as on your own tile>"` for minutes, or `meeting-minutes-runner install --transcription-only`.

Prerequisites:

- the skill's environment, set up once: from the checkout, `bash skill/meeting-report/scripts/setup.sh` on macOS or Linux, or `python skill\meeting-report\scripts\setup.py` on Windows, builds its venv in `~/.cache/meeting-report/venv`. Two of its models are gated: accept their terms on Hugging Face and run the venv's `hf auth login` once, as [the skill](skill/meeting-report/SKILL.md) says in step 0. A venv that the `work` plugin's `meeting-report` built is the same and is used as it is;
- `ffmpeg` and `ffprobe` (on Windows, install them for example with `winget install Gyan.FFmpeg`, then open a new terminal);
- Claude Code, logged in;
- a Rust toolchain, to build the runner.

```
cargo build --release
target/release/meeting-minutes-runner install --self-name "<your name as on your own tile>"
```

`install` does four things:

- It writes the `meeting-report` skill that the program was built with to `~/.local/share/meeting-minutes-runner/meeting-report`, replacing the one there. When the skill there is missing or differs from the one the program carries, a run stops before it looks at any recording, logs why and notifies, so the program and the skill are always the same version. [The decision](docs/adr/adr-20261210-keep-the-skill-in-the-runner.md) says why the skill is built in and why it is not under Application Support.
- It copies the program to `~/Library/Application Support/MeetingMinutesRunner/bin/meeting-minutes-runner`. The agent starts that copy, so a new build reaches the agent only when it is installed.
- The first time, it writes the settings to `~/Library/Application Support/MeetingMinutesRunner/config.json`. Later it keeps them.
- It loads the LaunchAgent from `~/Library/LaunchAgents/local.meeting-minutes-runner.plist`, replacing a loaded one. macOS names such an agent in Login Items after the program it starts, here `meeting-minutes-runner`.

`install --transcription-only` needs neither `--self-name` nor a `claude` program: the first settings get `"generate": false`, and running it again over settings with `"generate": true` changes that setting to `false` and says so. Without the option, later installs keep the settings as they are. On Windows `install --self-name` opts in to minutes once the container lane passes, and `--transcription-only` turns the minutes lane off and removes the container artifacts when no replacement script remains; see [Windows](#windows).

Before installing again, check that no recording is being made and that the runner is not working (`status`): reloading the agent ends a run it started.

The commands, run with the installed program or the one in `target/release/`:

| Command | Does |
| --- | --- |
| `meeting-minutes-runner setup [--check]` | Check prerequisites and the recorder on a Mac, and print the install command for the configured mode; on Windows install what is ready and arm the watcher only when everything is ready |
| `meeting-minutes-runner status` | What the runner knows about each recording. For finished minutes: `report placed`, `report missing` or `report location unavailable` |
| `meeting-minutes-runner run-one <recording.mp4>` | Process one recording now, also one from before `since`, of another app or shorter than `min_minutes`, or one transcribed while `generate` was false |
| `meeting-minutes-runner run-one <recording.mp4> --redo` | Make finished minutes again. While the old report is still in its place it refuses, before anything is spent: move or delete the report first |
| `meeting-minutes-runner run -v` | One run, as the agent does, with the log on the terminal |
| `meeting-minutes-runner uninstall` | Unload the agent and remove the installed program and skill. On Windows also remove the AppContainer profile, its read grants, runtime copies and self-check record. Settings, state, logs and the skill's venv stay |

`run`, `run-one` and `status` take `--config <file>` to use another settings file, for example one that points at a copy of the recordings and other state, job and log folders.

The settings file holds these values:

- `recordings` (optional; discovered from meeting-assistant when absent) and `meeting_assistant` (optional absolute executable used only to ask where recordings are saved);
- `apps`, `min_minutes`, `since`, `generate` (default `true` on macOS and Linux; on Windows `false` when absent, and written explicitly once opted in);
- `model` (default `opus`), `max_budget_usd`, `max_attempts`;
- `recording_threshold_sec`;
- `notify`.

A new install writes no `recordings` unless `--recordings <folder>` is given, so the runner follows the installed app's folder. On a Mac the LaunchAgent's `WatchPaths` holds the folder resolved at install time, and its 10-minute interval asks meeting-assistant again on each run; rerun `install` after changing the app's folder so `WatchPaths` follows it too.

With `generate: false`, the runner stops after transcription, removes the extracted audio, notifies `Transcript ready` and never calls Claude. `status` prints where the transcript is: `transcribed <path>`, with the path `.processing-v1/<recording>/asr/transcript.json` below `jobs_dir`, or `transcribed, transcript missing`. On a Mac `jobs_dir` is under `~/Library/Caches`, which macOS may empty, so set `jobs_dir` elsewhere to keep transcripts; without a transcript, `run-one` transcribes that recording again. Each recording transcribed this way waits for `run-one` only: switching `generate` back to `true` makes minutes only for recordings transcribed from then on, and recordings transcribed in the meantime wait until you ask for one with `meeting-minutes-runner run-one <recording.mp4>`, showing `transcribed <path>; generation requires run-one` in `status`. Each generation, automatic or by `run-one`, costs up to `max_budget_usd`. The same holds for recordings waiting for minutes when you upgrade from an earlier version: the first run of this version keeps untouched ones for `run-one` instead of spending on them.

An optional `processing.toml` beside the JSON settings can replace transcription, report generation, or destination selection independently. It can also choose the bundled transcriber's `engine`, `diarizer` and `languages`, give a custom transcription script read access to extra files and folders with `read`, set the bundled generator's `instructions` file, `format` (`html` or `markdown`) and HTML `template`, choose the bundled destination, report `path` pattern and whether a copy of the recording goes beside the report, and add optional file operations after a placement with the `[files]` table. See [Replace meeting processing stages](docs/processing.md) for configuration, the script protocol, and offline verification, and [File operations after a recording](docs/processing.md#file-operations-after-a-recording) for the files stage.

Files:

- **Settings and state:** `~/Library/Application Support/MeetingMinutesRunner/`.
- **Job folders:** `~/Library/Caches/MeetingMinutesRunner/jobs/<recording>/`, with the transcripts and frames.
- **The skill:** `~/.local/share/meeting-minutes-runner/meeting-report/`, written by `install`. Its venv and name dictionary: `~/.cache/meeting-report/`, made by its `setup.py`.
- **Logs:** `~/Library/Logs/MeetingMinutesRunner/runner.log`. Each job's logs are in `jobs/<recording>/` there: every stage's output, and stage 2's result and cost.

## Windows

### Install from the package

Build the package, or get the zip from whoever builds it. First build the recorder from this repository with its own script, which writes `target\windows\Meeting-Assistant-<version>.exe` at the repository root, and take its SHA-256:

```
powershell -ExecutionPolicy Bypass -File ..\packaging\windows\build.ps1
Get-FileHash ..\target\windows\Meeting-Assistant-<version>.exe -Algorithm SHA256
powershell -ExecutionPolicy Bypass -File packaging\windows\build-package.ps1 -AssistantExe <path to meeting-assistant.exe> -AssistantSha256 <64 hex>
```

The script refuses a mismatched or malformed SHA-256 before building anything. It builds the release `meeting-minutes-runner.exe`, `meeting-minutes-runner-watch.exe` and `meeting-minutes.exe` and writes one zip, normally `target\windows\Meeting-Assistant-Minutes-<version>.zip`, holding exactly five files: those three programs, the recorder's `meeting-assistant.exe` byte for byte unchanged, and `Setup.cmd`. The recorder's sources are not changed. `packaging\windows\test-build.ps1` checks the hash refusal and the zip with a stand-in recorder.

Unpack the zip into a folder of its own and open `Setup.cmd`. It pauses at the end so the report stays visible. Open it again until every item is ready:

1. It installs `meeting-assistant.exe` with its own `--install` when the installed copy differs from the packaged recorder, and checks the exit code before continuing.
2. It installs the runner programs, the skill and settings without writing the logon entry or starting the watcher while something is missing. A first setup writes transcription-only settings (`"generate": false`, with a first-run cutoff saved in `config.json`) and creates no AppContainer profile, runtime copy or pass record. Existing settings that ask for minutes (`"generate": true`) keep that setting.
3. It checks `ffmpeg` and `ffprobe`, Python 3.12 or later, the skill's venv (running the installed skill's `scripts/setup.py` when the tools are there), and access to the gated models as `setup.py` reports it. Missing tools print what to install and ask you to open a new terminal and run `Setup.cmd` again; missing model access prints the enrollment links and the venv's `hf auth login` command.
4. If minutes or a `processing.toml` replacement script are wanted, it prepares and checks the container lane (see below). The watcher is armed only once every item, including `claude` when minutes are wanted, is ready. Running it again when the same versions are already installed does not rerun the recorder installer, rewrite the runner or restart either program; it still runs the skill's `setup.py` to check packages and model access when the tools are present.

Exit codes are `0` ready, `2` waiting for the person, and `1` an error.

### Opting in to minutes and replacement scripts

Windows stays transcription-only by default. A person who does not opt in gets no AppContainer profile, no runtime copies and no self-check record. To opt in to minutes, install Claude Code, run `claude` once to log in, and run the installed `meeting-minutes-runner.exe` with:

```
meeting-minutes-runner install --self-name "<your name as on your own tile>"
```

Pass `--venv-python "<venv>\Scripts\python.exe"` (and `--recordings <folder>` when it is not discovered). Or write `"generate": true` in an existing `config.json` and run `setup`; a hand-written `"generate": true` from before this version is treated as opting in once the self-check passes. Setup checks that `claude` is present when minutes are wanted. It says that login status is not checked there, that minutes send the transcript and screen frames to Anthropic, and that each run is capped by `max_budget_usd`; it never sends a prompt. `setup --check` is read-only and reports the readiness of the `container` and `claude` items.

Turning a lane on (minutes, or a script in `processing.toml`) runs these steps in order:

1. Create the `MeetingMinutesRunner` AppContainer profile.
2. Copy Python, ffmpeg, ffprobe and a small confined skill venv into runner-owned storage under `%LOCALAPPDATA%\MeetingMinutesRunner\confined\<revision>\`.
3. Grant that profile read/execute access to the runtime copies and the installed skill.
4. Run the offline AppContainer self-check with no Claude and no external sending.
5. Write the pass record `self-check.json`, naming the runner version and the Windows build (major.minor.build).

Only then does the runner write `"generate": true` or let replacement scripts run. If any step fails, the lane stays off, the partially created profile, grants, runtime copies and record are removed, and the command says why; the transcription-only installation keeps working. When a run with an opted-in lane finds the pass record missing, invalid, or for another runner version or Windows build, it reruns the offline self-check first. When that passes it writes the record and continues; when it fails it records the failure with the runner version and Windows build and does not rerun it until one of those changes or setup/install runs again. Minutes wait as they do while generation is off and bundled transcription continues; configured replacement scripts are refused; the run log and `status` say why minutes or replacements are off. Turning the last lane off (`install --transcription-only` when no replacement script remains, or a setup with neither minutes nor a replacement script) and `uninstall` remove the read grants, runtime copies, pass record and profile.

### What leaves the PC and the cost cap

Minutes send the transcript and the screen frames Claude reads to Anthropic through Claude Code, as an interactive run of the skill does. The meeting audio and video stay on the machine; stage 2 reads a video-only copy in the job folder, never the original recording. No other external service is used. Each Claude run is capped by `max_budget_usd` (default 10 USD in `config.json`) and stopped after `stage2_timeout_min` (default 90 minutes). Running out of budget holds the recording and is not retried.

### How stage 2 is confined

Claude runs outside the AppContainer so it can reach Anthropic, with `--restricted`, `--strict-mcp-config`, `--permission-mode dontAsk` and tools `Read`, `Write`, `Edit`, `Glob`, `Grep` only. Claude has no Bash or PowerShell tool. It starts in a runner-owned working folder in the attempt outside the generator folder, with its own TEMP, TMP and TMPDIR in another runner-owned folder outside the generator; the generator folder is given with `--add-dir` and named explicitly in the prompt and reference page. Runner children on Windows set `NoDefaultCurrentDirectoryInExePath=1`, so a program written into the generator folder is never found by a current-folder search. The runner starts the minutes program `meeting-minutes.exe` with the plan it wrote, and that program starts Claude. One MCP tool, `mcp__meeting_report__run_script`, asks the broker, which is the same program started by Claude as its MCP server, to run one of the skill's helpers with the copied venv Python inside a zero-capability AppContainer. The container has no network and no grants outside the attempt's staged inputs, output, scratch and read-only generator folder. The runner and broker never start a shell for stage 2 or replacement calls; `cmd.exe` can start in an AppContainer and the offline self-check uses it. The broker empties the profile folder before each call, runs one call at a time, keeps the MCP config, settings and broker context outside the generator folder, checks the generator folder for links or reparse points and refuses executable or script files (`.exe`, `.com`, `.cmd`, `.bat`, `.ps1`, `.vbs`, `.vbe`, `.js`, `.jse`, `.wsf`, `.wsh`, `.msc`, `.scr`, `.pif`, `.cpl`, `.lnk`, `.dll`) after each call. A fatal broker failure is written beside the plan, and the minutes program refuses the attempt when it finds it; it checks the generator folder again and copies the report through a directory handle without following links, and the runner verifies that copy before placing it. [The decision](docs/adr/adr-20261224-confine-windows-generation-and-replaceme.md) gives the reasons and measurements.

### Replacement scripts on Windows

A `processing.toml` script turns on the same container lane. Setup reads `processing.toml` with the installed skill's own loader so the documented `[transcribe] script = "./file.py"` form (and `[generate]`/`[destination]`/`[files]`, inline tables and dotted keys) is recognized like runs do; if the settings, skill or venv needed to read it are missing or the TOML is invalid, setup reports the `container` item as not ready instead of ready. Use an explicit local `.exe` (started directly) or `.py` (started with the copied confined venv Python `-B -E -s -X utf8`). Command strings, `.cmd`, `.bat`, `.ps1` and other shell or interpreter files, links, reparse points and non-regular files are refused before any recording or attempt. Each stage copies its script into attempt staging and gets read-only staged inputs plus attempt-local writable output and scratch. For `[transcribe] read`, the runner copies the source once per source identity under runner-owned staging and exposes it at `%MMR_TRANSCRIBE_READ_ROOT%\reads\<zero-based-index>\<basename>`; the original source is never granted. The container's own registry storage (`HKCU\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Storage\<SID>`) is writable by the container; the runner and bundled helpers do not read it, only a person's own replacement script could, and the docs say so. See [Replace meeting processing stages](docs/processing.md) for the full Windows rules.

### Installing and uninstalling by hand

Install the skill, the programs and settings for transcription only:

```
cargo build --release
target\release\meeting-minutes-runner.exe install --transcription-only --venv-python "<venv>\Scripts\python.exe"
```

Pass `--recordings <recordings folder>` to name the folder explicitly; without it the first settings omit `recordings` and the runner asks the installed meeting-assistant, whose executable is then expected at `%LOCALAPPDATA%\Programs\MeetingAssistant\meeting-assistant.exe`. The explicit option keeps the existence check for the folder.

Prerequisites are `ffmpeg` and `ffprobe` on `PATH`, the skill's venv (which `python skill\meeting-report\scripts\setup.py` makes as described under Install), and Claude Code when minutes are wanted. On Windows `install` without `--self-name` or `--transcription-only` is transcription-only: it writes `"generate": false` in first settings and needs neither a name nor `claude`. `--self-name` opts in to minutes, asks for `claude` (from `PATH` or `--claude`) and provisions the container lane before writing `"generate": true`. `--transcription-only` writes `"generate": false` over an existing opt-in and removes the last lane's artifacts. It takes the runner's lock before changing anything; if a run holds it, `install` changes nothing, says a recording is being worked on and asks to try again later. Otherwise it ends a running watcher, puts the settings, the skill and the programs in place, writes the value `MeetingMinutesRunner` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, and starts the watcher now. Running `install` again ends in the same state. It says that new recordings are transcribed by themselves from now on and at every logon (and that minutes are made too when opted in).

The installed watcher is `%LOCALAPPDATA%\MeetingMinutesRunner\bin\meeting-minutes-runner-watch.exe`. The logon entry starts it at every logon, and `install` starts it immediately. It runs without a window in a loop: it starts the installed `meeting-minutes-runner.exe run` without a window, waits for it, waits 60 s and starts it again. Each run is its own process, as under launchd, and the queue comes from the recordings folder. Only one watcher runs: it holds `watch.lock` of its own. If the watcher crashes, nothing starts it again before the next logon.

To see it, run `meeting-minutes-runner status` with the installed program: it prints whether the watcher is running and whether the logon entry names this installation's watcher (which makes it start by itself at logon), along with each recording, its transcript path and whether minutes are waiting. The watcher writes to `logs\runner.log` only when its state changes, not every minute.

To stop it, run `meeting-minutes-runner uninstall`. It refuses while a run holds the runner's lock; otherwise it ends the watcher, removes the logon entry only when it names this installation's watcher (another program's value is left alone and `uninstall` says so), removes the programs and the skill, removes the AppContainer profile, its read grants, the runtime copies and the self-check pass record, and keeps settings, state, logs and transcripts. When `uninstall` runs from the installed program itself, a running program is moved aside as a leftover inside `%LOCALAPPDATA%\MeetingMinutesRunner\`; it stays until the next `install` deletes it, or it can be deleted once the command has ended.

For a person who starts runs by hand, `install --no-autostart` installs the settings, the skill and the programs without the logon entry or the watcher, and removes an existing entry of this installation and its loop. `status` then says that it does not start by itself at logon. The option is refused on other systems.

Run it with the installed program, for example `%LOCALAPPDATA%\MeetingMinutesRunner\bin\meeting-minutes-runner.exe`:

| Command | Does |
| --- | --- |
| `meeting-minutes-runner run` | Process waiting recordings once; after opting in, also make minutes and place reports |
| `meeting-minutes-runner run-one <recording.mp4>` | Transcribe one recording now; after opting in, make its minutes too |
| `meeting-minutes-runner status` | Show whether the watcher runs and starts at logon, and what the runner knows about each recording, including the transcript path |
| `meeting-minutes-runner install --no-autostart` | Install without the logon entry or watcher for starting by hand; add `--self-name` to opt in to minutes or `--transcription-only` to turn them off |
| `meeting-minutes-runner uninstall` | Stop the watcher and remove its logon entry, the programs, the skill, the AppContainer profile, its read grants, the runtime copies and the self-check pass record. Settings, state, logs and transcripts stay |

Places on Windows:

- **Everything the runner keeps:** `%LOCALAPPDATA%\MeetingMinutesRunner\` holds `config.json`, `state.json`, `runner.lock`, `watch.lock`, `jobs\`, `staging\`, `logs\`, `bin\meeting-minutes-runner.exe`, `bin\meeting-minutes-runner-watch.exe`, `bin\meeting-minutes.exe`, `meeting-report\`, an optional `processing.toml`, and after opting in `self-check.json`, `self-check-failure.txt` (after a failed runtime check) and `confined\<revision>\`. Each transcript is `.processing-v1\<recording>\asr\transcript.json` below `jobs\`.
- **The AppContainer profile and its OS-managed storage:** the profile named `MeetingMinutesRunner` (mapping under `HKCU\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Mappings` and storage under `%LOCALAPPDATA%\Packages\MeetingMinutesRunner\`), created only when a lane is turned on and removed when the last lane is turned off or on `uninstall`. Its own registry storage is under `HKCU\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppContainer\Storage\<SID>`.
- **The logon entry:** the value `MeetingMinutesRunner` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, naming the installed watcher.
- **The skill's venv:** `%USERPROFILE%\.cache\meeting-report\venv\Scripts\python.exe`.
- **The recordings folder:** `recordings` in `config.json` when set; otherwise the folder the installed meeting-assistant reports through `--show-paths` (by default `MeetingAssistant` in the person's Videos folder).

The recordings folder and the report's destination may be on a volume that cannot hold hard links, such as Google Drive for desktop's drive, which reports itself as FAT32 and gives every file a link count of 0. The runner asks the volume whether it supports hard links. A link count of 0 counts as a file of its own only where the volume says it does not support them; on NTFS a file still needs a link count of exactly 1. On such a volume the report is placed by renaming its copy to the target name without replacing an existing file, and no `.mmr-` receipt is left. A retry accepts an existing target only when it holds exactly the report's bytes.

## Develop

The runner is a Rust program that depends on `serde`, `serde_json` and `libc`, plus `windows-sys` on Windows only ([the Windows backend decision](docs/adr/adr-20261218-use-windows-sys-for-the-windows-backend.md)). [The decision](docs/adr/adr-20261129-run-the-runner-as-an-installed-rust-program.md) says why it is not Python.

```
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test
```

- **Deciding code:** `src/time.rs`, `decide.rs`, `state.rs`, `stages.rs` and `runner.rs`. It is pure, or acts only through the `System` trait, and its tests use a fake system.
- **Acting code:** `src/system.rs` is the real system, and `src/processing.rs` holds its stage methods. Operations that depend on the operating system sit behind `src/platform/`, selected at compile time: `src/platform/unix/` for macOS and Linux (paths, directory handles, processes, the clock, the lock, launchd and file modes) and `src/platform/windows/` for Windows transcription, the watcher loop, the logon entry, toasts and installation. `files.rs`, `log.rs`, `config.rs`, `skill.rs` and `cli.rs` also act on the machine.
- **The skill:** `skill/meeting-report` is the `meeting-report` skill, moved from a private skills repository; its earlier history is not public. `build.rs` builds its files into the program and `src/skill.rs` installs and checks them. A test checks that every script and option stage 1 uses is in it. Of its Python, `scripts/verify-processing.py` runs the processing scripts with stand-ins for the media tools, the models and Claude, and tests the packages `setup.py` chooses and the encoding of what it starts; the media check below runs three scripts with a real ffmpeg; the rest is checked only by running it.
- **Media check:** `scripts/verify-media.py` checks the skill's probe, audio extraction and frame extraction against a synthetic 130 s recording made with a real ffmpeg, in a temporary folder, without a model or network. Run `python scripts/verify-media.py --ffmpeg <folder holding ffmpeg and ffprobe>` (or the path to the ffmpeg program, with ffprobe in the same folder) on Windows, macOS or Linux.
- **`tests/mac.rs`:** the Unix integration suite for the real system's handling of links, pipes and leftover processes, and for installing the skill, in temporary folders. The tests that refuse links, pipes and existing reports in the live publication code are in `src/platform/unix/directory.rs`.
- **`tests/windows.rs`:** the Windows integration suite for junctions, hard links, the lock, state and installing the skill, in temporary folders. The watcher loop, install and uninstall order with the in-memory port and the registry against a private hive are in unit tests under `src/platform/windows/`.

## Experiments

Each experiment writes its results under its own `results/` folder.

| Experiment | What it measures | Run |
| --- | --- | --- |
| `experiments/launchd-triggers` | When launchd starts a job for `WatchPaths` and `StartInterval`. It loads two temporary LaunchAgents and unloads them when it ends | `experiments/launchd-triggers/run.sh` |
| `experiments/in-progress-activity` | How often each file in `in-progress/` is written while a recording is made. It only reads the folder | `python3 -I experiments/in-progress-activity/observe.py <recordings> <results-file>` |
| `experiments/stage2-sandbox` | What stage 2's claude may and may not do, with a cheap model and the runner's own stage 2 settings, and what it makes of settings left in its job folder | `cargo run --example stage2-probe -- <claude> <venv-python> <skill> <job> <results-file> [control \| nothing-left]` |
