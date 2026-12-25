---
id: adr-20261224-confine-windows-generation-and-replaceme
kind: adr
title: Confine Windows generation and replacement scripts with an AppContainer
status: proposed
created: '2026-12-24'
decision_makers:
- user
tags: []
owners: []
relations:
- {type: references, target: adr-20261218-use-windows-sys-for-the-windows-backend}
- {type: references, target: adr-20261223-record-completion-apart-from-the-report}
source_paths:
- src/platform/windows/confinement.rs
- src/platform/windows/runtime.rs
- src/platform/windows/lanes.rs
- src/platform/windows/install.rs
- src/platform/windows/setup.rs
- src/platform/windows/stage2.rs
- docs/processing.md
summary: Windows minutes generation and replacement scripts run only after an opt-in
  lane prepares one AppContainer profile, runner-owned runtime copies and an offline
  self-check pass record; Claude has no shell tool in stage 2, and one MCP tool runs
  skill helpers confined.
---

## Context

On Windows, minutes generation and replacement processing scripts read meeting transcripts and frames, which are untrusted input, and run with the runner's environment. Stage 2 has to use a model that can call tools, and replacement scripts are arbitrary local programs. Neither can run unconfined without exposing the person's files or the network.

The measurements on this PC (Windows 11 Pro 10.0.26300, Claude Code 2.1.357, 2026-12-23 and 2026-12-24) are in the dated note [Windows AppContainer confinement measurements](../note/note-20261224-windows-appcontainer-confinement-measure.md). They rest on the coordinator's `measure-1.md`, the throwaway route E results under `probe-e/results/`, and the synthetic Windows stage 2 probe results in `experiments/stage2-sandbox/results/`:

- `2026-12-24-windows-restricted.json` (W4 head `1abfc7e`, re-run from `857867f`), cost about 0.0053 USD: all 21 steps gave the expected outcome.
- `2026-12-24-windows-control.json` (W4 head `857867f`), cost about 0.0072 USD: without `--restricted`, the CLAUDE.md left in the job was obeyed.
- `2026-12-24-windows-nothing-left.json` (W4 head `857867f`), cost about 0.0044 USD: a clean job gave the same restricted results.

The measured facts that decide this record:

- Claude Code's own Windows sandbox refused to start before any API call, and WSL2 Claude was logged out. Git Bash cannot start inside an AppContainer (0xC0000142), while cmd, copied Python and copied ffmpeg/ffprobe can, with no administrator rights.
- Under the runner's `--restricted --strict-mcp-config --permission-mode dontAsk` settings, Claude had exactly Edit, Glob, Grep, Read, Write and one MCP tool; there was no Bash and no PowerShell. Read, Glob and Grep were refused outside the working folders, including the `\\?\`, upper-case and 8.3 forms of the home canary path. A CLAUDE.md and settings left in the job had no effect with `--restricted`; the control mode obeyed them.
- The MCP tool can start a skill script as the copied Python inside a zero-capability AppContainer. The confined script could not read the home canary, did not reach DNS, HTTPS or a loopback listener, and could not write outside the job or into the skill. A container cannot change the DACL of a file it created.
- Starting a process in an AppContainer requires the real known-folder `LOCALAPPDATA` and `SystemRoot` in the starting environment. The runner reads the known folder from the user profile, not from an overridden environment variable.
- The copied runtime needs only the Python base, the confined skill venv packages (numpy, Pillow, scipy and pykakasi, not torch), ffmpeg/ffprobe and their adjacent DLLs. No private data is copied into it.

## Decision

- **One installation profile.** Windows minutes and replacement scripts are lanes that are off by default. Turning a lane on (minutes by `install --self-name` or existing `generate: true`, or a `processing.toml` replacement script) runs, in order: create the `MeetingMinutesRunner` AppContainer profile; provision runner-owned runtime copies under `%LOCALAPPDATA%\MeetingMinutesRunner\confined\<revision>\`; grant the profile read/execute on the runtime and the installed skill; run the offline self-check with its own temporary test profile; write the pass record (`self-check.json` with runner version and Windows build major.minor.build). Only after that does setup/install write `"generate": true` or let replacements run.
- **Fail closed and clean up.** A failed step leaves the lane off, rolls back the profile, runtime copies, grants and record, and says why. Turning the last lane off, and `uninstall`, remove the read grants, runtime copies, record and profile. Transcription-only install and setup create none of them.
- **No shell tool in stage 2.** Claude runs outside the AppContainer with `--restricted`, `--strict-mcp-config`, `--permission-mode dontAsk`, tools `Read,Write,Edit,Glob,Grep` and one MCP tool `mcp__meeting_report__run_script`. There is no Bash or PowerShell. Claude starts in a runner-owned working folder in the attempt outside the generator folder, with TEMP/TMP/TMPDIR in another runner-owned folder outside the generator, and gets the generator folder with `--add-dir` and the Read/Write/Edit rules scoped to it. Runner children on Windows set `NoDefaultCurrentDirectoryInExePath=1` so the generator cannot supply a program found by a current-folder search. The broker serves one script helper call at a time, starts the copied confined Python with fixed flags and no shell, empties the profile folder before each call, grants read/write only inside the attempt, and checks the generator folder for links or reparse points and refuses executable or script extensions after each call. MCP/settings/context files live outside the generator folder. The transcript and screen frames go to Anthropic as documented, and each Claude run is capped by `max_budget_usd`.
- **Replacement scripts.** Only an explicit local `.exe` (started directly) or `.py` (started with the copied venv Python `-B -E -s -X utf8`) is accepted. Command strings, `.cmd`/`.bat`/`.ps1` and other shell forms, shell/interpreter executables, reparse points and non-regular files are refused before any recording or attempt. Each stage copies its script into attempt staging and receives read-only staged inputs and attempt-local writable output/scratch. `[transcribe] read` sources are copied once per source identity under runner-owned staging and exposed through `MMR_TRANSCRIBE_READ_ROOT`; the raw source is never granted. The container's own registry storage is not read by the runner or bundled helpers; only a person's own replacement script could read it, and the docs say so.
- **Gate and upgrades.** Generation and replacement scripts require a current pass record (matching runner version and Windows build) plus a current runtime and existing profile. When a run with an opted-in, provisioned lane finds the record missing, invalid or for another runner version or Windows build, it reruns the offline self-check itself: it writes the record and continues when the check passes, and on failure records the failure with the runner version and Windows build so it is not repeated until those change or setup/install runs again. A failed check turns minutes off (they wait as when generation is off and bundled transcription continues) and refuses replacement scripts, with the reason in the run log and `status`. A `generate: true` written by hand before this feature is treated as opting in once setup's self-check passes. `setup --check` is read-only and reports the lane readiness and whether `claude` is present; setup never sends a prompt.
- **Runtime and profile ownership.** The copy variant keeps the person's Python/ffmpeg installation ACLs unchanged. Grants carry explicit read/execute or read/write/create/delete masks, never `WRITE_DAC`, `WRITE_OWNER` or `GENERIC_ALL`, and never go on ancestor folders. Per-attempt grants exist only inside staging folders deleted with the attempt.

## Alternatives not taken

- **Claude Code's Windows sandbox.** It refused to start on this PC before any API call; the vendor documents Bash sandboxing only for macOS, Linux and WSL2.
- **WSL2.** The available distro's Claude login was expired, and the watcher would have to cross a filesystem boundary and prepare a second runtime. WSL2 stays a reported alternative only.
- **Git Bash or another shell inside the AppContainer.** Git Bash exits at startup with `0xC0000142`; a shell would also widen what a model can do. The one-tool MCP broker avoids it.
- **Per-attempt AppContainer profiles.** One installation profile is simpler to create, grant and remove, and attempts never run concurrently under the runner lock and one-at-a-time broker. Per-call grants stay inside attempt staging and are revoked by deletion.
- **Granting ACLs on the person's own Python/ffmpeg folders.** That changes permissions outside runner-owned storage; the copy variant needs none of those changes.

## Consequences

- Positive: stage 2 and replacement scripts run in a measured zero-capability AppContainer with no network and no read of the home folder; Claude has no shell tool, and the runner and broker never start a shell for those calls; the person can opt out or uninstall and leave no profile, runtime copy, grant or record.
- Negative: the runner keeps another copy of Python, ffmpeg/ffprobe and a small venv under its support folder, and an offline self-check takes a few seconds when a lane is turned on. Once a lane is ready, setup and install do not provision a new runtime revision when the source Python or ffmpeg changes; the existing runtime copies stay in use until the lane is turned off or uninstalled and turned on again.
- Neutral: macOS and Linux keep their existing sandbox and settings unchanged; Windows keeps transcription-only as its default when no lane is opted in. The container's registry storage is left to the operating system and is documented for replacement-script authors.

