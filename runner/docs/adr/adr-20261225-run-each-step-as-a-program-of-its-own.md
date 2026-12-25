---
id: adr-20261225-run-each-step-as-a-program-of-its-own
kind: adr
title: Run each processing step as a program of its own
status: proposed
created: '2026-12-25'
decision_makers:
- user
tags: []
owners: []
relations:
- {type: references, target: adr-20261224-confine-windows-generation-and-replaceme}
source_paths:
- src/minutes.rs
- src/minutes_main.rs
- src/processing.rs
- src/config.rs
- skill/meeting-report/processing/files.py
summary: Transcription, minutes, destination and file operations are programs of their
  own that answer one version 1 request; they decide, and only the runner writes into
  destinations or moves a recording to the trash.
---

## Context

- The owner of Meeting Assistant settled that recording, transcription, minutes and file operations are separate programs, and that each step can be defined by a script.
- Before this decision, transcription (`processing/transcribe.py`), minutes on macOS and Linux (`processing/generate.py`) and the destination (`processing/destination.py`) were already programs that answer one version 1 request. On Windows the runner started Claude itself and served the broker as a subcommand of `meeting-minutes-runner.exe`. File operations had no bundled program: only a replacement script could ask for them.
- The checks before a recording is moved to the trash use the runner's state: the completion record, the saved files plan, the attempts, and the handles the runner holds while it moves the file.

## Decision

- Each step is a program of its own. It reads one version 1 request on standard input, writes one response on standard output, and can be run and tested alone.
  - Transcription: `processing/transcribe.py`.
  - Minutes: `processing/generate.py` on macOS and Linux. On Windows, `meeting-minutes.exe` (`src/minutes.rs`). The runner writes the plan (Claude's arguments, its working and temporary folders, the generator folder) into the attempt and starts the program with `MMR_MINUTES_PLAN` naming it. The program starts Claude. Claude starts the same program as its MCP server with `broker <context>`. A fatal broker failure is written beside the context, and the program refuses the attempt when it finds it. Before it accepts the report, it checks the generator folder again and copies the report through a directory handle without following links.
  - Destination: `processing/destination.py`.
  - File operations: `processing/files.py`, set by `[files.settings]` `place` and `delete_recording`.
- The programs decide and the runner acts. Only the runner writes into destinations and moves a recording to the trash, and only after it has checked the whole response and, for a delete, its gate: `allow_delete_recording` set now and in the saved plan, the completion record, the report still at its place, and the SHA-256 of the staged copy and of the original. A replacement script gets the same checks as a bundled program.
- Internal names keep their values so that installed copies keep working: the `meeting-minutes-runner` program, the `MeetingMinutesRunner` folders, AppContainer profile and logon value, and the LaunchAgent label `local.meeting-minutes-runner`.

Checked on this project's Windows PC on 2026-12-25: the five cases in `tests/minutes.rs` run `meeting-minutes.exe` alone with a stand-in Claude, and `scripts/verify-processing.py` passes its Windows generation cases through the broker and its bundled files cases through the runner.

## Alternatives not taken

- **A files program that writes and moves to the trash itself.** The delete checks need the runner's state and the handles it holds. A second program carrying out the actions would need that state and write access to the recordings folder and destinations, and a replacement script could then skip the checks.
- **Windows minutes inside the runner.** The minutes step could not be run or tested alone, against the settled separation.
- **Internal names renamed after Meeting Assistant.** Installed copies keep their settings, state and logon entry under the current names; a rename needs a migration of those.

## Consequences

- Positive: each step can be run and tested alone; copies of the report, transcript or recording can be placed and the recording sent to the trash without writing a script.
- Negative: on Windows the package and the installation carry a third program, `meeting-minutes.exe`, built with the runner. The plan file is a contract between two programs of the same build.
- Neutral: the version 1 protocol, the confinement and the delete checks are unchanged. Uploads still need a replacement script with `network = true`.
