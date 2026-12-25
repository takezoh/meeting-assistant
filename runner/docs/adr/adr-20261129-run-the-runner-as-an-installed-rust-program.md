---
id: adr-20261129-run-the-runner-as-an-installed-rust-program
kind: adr
title: Run the runner as a Rust program installed apart from the checkout
status: accepted
created: '2026-11-29'
decision_makers:
- user
tags: []
owners: []
relations:
- {type: references, target: adr-20261129-derive-the-queue-from-the-recordings-folder}
source_paths:
- Cargo.toml
- src/cli.rs
- src/platform/unix/launchagent.rs
- src/config.rs
summary: The runner is a Rust program that install copies out of the checkout and
  the LaunchAgent starts directly, so Login Items names it and it needs neither the
  Command Line Tools nor the checkout.
updated: '2026-11-29'
---

## Context

On 2026-11-29 the runner went into operation as Python scripts. They used only the standard library and ran on the `/usr/bin/python3` of macOS (3.9). Its LaunchAgent started `/usr/bin/python3 -I <checkout>/bin/meeting-minutes-runner run`.

- **What the user saw:** System Settings listed the agent under Login Items as `python3`.
  - `sfltool dumpbtm` showed the reason: macOS names a legacy agent after the program its property list starts (`Executable Path: /usr/bin/python3`).
  - The ZeroTier agent shows as `launch.sh` for the same reason.
  - The meeting-assistant app is signed with a local identity of its own. Login Items shows it as "Meeting Assistant", and its developer is unknown too. Only a Developer ID signature names a developer.
- **Two more weaknesses:**
  - `/usr/bin/python3` is the Python of the Command Line Tools (`/Library/Developer/CommandLineTools`). Without them the agent cannot start.
  - The agent ran the files of the checkout. An edit or a `git pull` changed the running runner at its next start.
- **meeting-assistant:** it is written in Rust and keeps code that decides apart from code that acts, as the runner does.

## Decision

- **The language:** the runner is a Rust program in this repository. It depends on `serde`, `serde_json` and `libc` only.
- **The installed copy:** `install` copies the program it is run from to `~/Library/Application Support/MeetingMinutesRunner/bin/meeting-minutes-runner`. The property list starts that copy directly. A new build reaches the agent only through `install`.
- **What the port keeps:**
  - The settings file, with the same keys. The state file, in the same layout: a modification time that the Python runner stored compares equal to the one the Rust runner reads.
  - The LaunchAgent's label, triggers and log files.
  - Stage 1's commands. Stage 2's sandbox settings, allow rules and `claude` arguments.
  - How the runner treats what stage 2 may have changed: the clone, the rename, `O_NOFOLLOW`, single-name regular files, and killing leftovers by their own IDs.
- **What the port changes:**
  - **Leaving early while a recording is made:** a recording whose report exists no longer counts as waiting for minutes. Before, once a report was placed, no later run left early while a recording was made, as the [queue decision](adr-20261129-derive-the-queue-from-the-recordings-folder.md) intends.
  - **A report that could not be placed:** it waits for a later run. Before, the same run started stage 2 on it again, against the rule that failures wait for a later run.
  - **Opening the report:** it is opened without waiting, so that a pipe in its place cannot block the runner.
  - **Stage 2's prompt:** it calls the recording in the job folder a copy, as it has been since the clone replaced the hard link.
  - **`--config <file>`:** `run`, `run-one` and `status` can use another settings file, for trying the runner on a copy of the recordings.
- **The stage 2 probe:** `experiments/stage2-sandbox/probe.rs` builds stage 2's settings with the runner's own code, as `probe.py` did.

The port was checked against the Python runner on real recordings; that note is not published.

## Options not taken

| Option | Why not |
| --- | --- |
| Keep Python, and start the script itself from the property list | Login Items would show the script's name. But the runner would still need the Command Line Tools and would still run the checkout |
| Go | A third language besides meeting-assistant's Rust and the skill's Python, sharing nothing with either |
| An app bundle registered with `SMAppService` | Login Items would show an app with its icon. It needs a bundle and a signing setup of its own, and without a Developer ID the developer stays unknown |
| A Developer ID signature | The only way to show a developer's name. It needs a paid Apple Developer Program membership and does not depend on the language |

## Consequences

- Positive: the runner needs neither the Command Line Tools nor a Python of its own. Stage 1 still runs the skill's venv Python.
- Positive: the installed program changes only through `install`.
- Positive: the runner shares the toolchain, the formatting and the split of deciding from acting code with meeting-assistant.
- Negative: building needs a Rust toolchain, and a change must be built and installed again before the agent runs it.
- Negative: Login Items still lists the agent under an unknown developer.
- Neutral: the other experiments stay Python and shell scripts. None of them uses the runner's code.


{% transition from="proposed" to="accepted" date="2026-11-29" %}
The user chose to port the runner to Rust on 2026-11-29
{% /transition %}
