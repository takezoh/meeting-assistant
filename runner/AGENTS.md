# Meeting Assistant minutes runner: development guidance

Write all documentation, code comments, identifiers, log and error messages and test names in English. Respond to the user in the language they ask for.

Read [README.md](README.md) and the decisions under `docs/adr/` before changing behavior.

## Programs in this repository

- This folder is the part of Meeting Assistant that turns recordings into minutes: the runner (`src/`), a Cargo project of its own, and the programs it starts for each step, the `meeting-report` skill's `processing/` programs (`skill/meeting-report`) and, on Windows, the minutes program `meeting-minutes` (`src/minutes.rs`). The rest of this file is about them. Run its checks from this folder.
- The recorder is the rest of the repository (`../crates`, `../extension`), with its own dependencies, documents and checks; [its AGENTS.md](../AGENTS.md) governs changes there.
- The recorder holds no transcription or minutes code, and the runner does not build or link the recorder. The runner starts the recorder only as another program: `--show-paths` to learn the recordings folder, and on Windows `setup` runs the packaged recorder's own `--install`. Recordings reach the runner only through the recordings folder. Keep it that way.

## Code

- The runner is Rust (`src/`). Keep its dependencies to `serde`, `serde_json` and `libc` unless a decision says otherwise. `windows-sys` is allowed for `cfg(windows)` only, by [the Windows backend decision](docs/adr/adr-20261218-use-windows-sys-for-the-windows-backend.md); add no other dependency.
- Each step is a program of its own that answers one version 1 request and can be run alone ([the decision](docs/adr/adr-20261225-run-each-step-as-a-program-of-its-own.md)). The programs decide; only the runner writes into destinations or moves a recording to the trash.
- Code that decides is separate from code that acts.
  - `time`, `decide`, `state`, `stages` and `runner` are pure, or act only through the `System` trait. Test them with the fake system in `runner.rs`.
  - `system` is the real system, with its stage methods in `processing`. Operations that depend on the operating system sit in `platform`, selected at compile time: `platform/unix` for macOS and Linux, and `platform/windows` for Windows transcription. The clock, processes, the lock, the LaunchAgent or installation and directory handles sit there, while `files`, `log`, `config`, `skill`, `cli` and the Windows minutes program `minutes` act on the machine.
- The settings and state files are read by the installed runner. A change to their layout must still read the files it finds.
- Stage 2 can write anything in its job folder. Code that reads or moves what is there must not follow links, wait on a pipe or trust a hard link. `tests/mac.rs` and the tests in `src/platform/unix/directory.rs` cover those cases; `tests/windows.rs` covers junctions and hard links on Windows.
- Stage 1 runs unconfined. It must never start on a job folder that stage 2 may have written in.
- Stage 2's later attempts rely on `--restricted` ignoring the settings in the job folder. After a Claude Code update, run the stage 2 probe in all three modes.

Before handing over a change, run:

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Passing tests do not show that the skill's scripts, claude or launchd work. Say which of those you ran.

## The meeting-report skill

`skill/meeting-report` is the skill the runner runs. `build.rs` builds it into the program, so a change to it reaches the agent only through a build and `install`.

- Triggers, arguments and procedures belong in its `SKILL.md`. Material it loads on demand belongs in its `references/`.
- Keep the measured reasons for a design choice next to the step they justify (`SKILL.md` or the script's docstring), with what was measured, where and when.
- The skill is standalone: its scripts, assets and references are addressed relative to its own folder, never by an absolute or user-specific path. Examples use placeholders such as `<the recording the user gave>.mp4`. Its venv and name dictionary live in its cache folder, which its scripts derive from the environment; do not rename that folder.
- Meeting audio stays on the machine. Do not add steps that send audio or transcripts to an external service without the user's explicit approval. Stage 2 sending the transcript and frames to Anthropic is the step the user agreed to.
- Do not commit recordings, extracted audio, frames with faces, transcripts, name dictionaries or minutes of real meetings.
- When a change to the skill changes a script's options, change `stages::stage1_steps` with it; a test checks that every option stage 1 passes is in the script.

## Documents

- Documents under `docs/` with YAML front matter are managed with the dev-docs `docs` CLI.
  - Create them with `docs create`.
  - Change their status and relations through the CLI.
  - Run `docs lint` after writing.
  - Do not edit `docs/index/` or `docs/schemas/`.
- Where documents go:
  - A decision and its reasons is an ADR.
  - A dated observation or measurement is a note. Name the machine, the versions and the date it was made on.
  - Work that is known but not started is an issue.
- Do not turn one observation into a guarantee.

## Working on the developer's Mac

- The installed meeting-assistant may be recording at any time.
  - Never stop it, restart it or run another instance of it unless the user asks.
  - Experiments only read the recordings folder.
- The recordings folder holds real meetings.
  - Do not copy, upload or send recordings, transcripts or reports anywhere except through the step the user agreed to (stage 2).
- `install` reloads the runner's agent, which ends a run it started. Install only when the user asks, and first check that no recording is being made and that the runner is not working.
- To try the runner end to end, use `--config` with settings that point at a test folder and a recording made for the test, not at the real recordings.
- An experiment that loads a LaunchAgent:
  - loads it from a temporary path, not `~/Library/LaunchAgents`;
  - gives it a label under `local.meeting-minutes-runner.experiment.`;
  - unloads it when it exits, also on failure.
- Scripts take paths as arguments or derive them. They contain no user name, home directory or version-pinned plugin path.
