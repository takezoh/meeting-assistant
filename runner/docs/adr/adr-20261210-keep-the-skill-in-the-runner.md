---
id: adr-20261210-keep-the-skill-in-the-runner
kind: adr
title: Keep the meeting-report skill in the runner and install it with the program
status: accepted
created: '2026-12-10'
decision_makers:
- user
tags: []
owners: []
relations:
- {type: references, target: adr-20261129-run-the-runner-as-an-installed-rust-program}
source_paths:
- build.rs
- src/skill.rs
- src/config.rs
- src/cli.rs
- src/system.rs
- src/platform/unix/mod.rs
- skill/meeting-report
summary: The runner carries the meeting-report skill, built in from skill/meeting-report,
  and install writes it to a fixed folder, so the runner and the skill are always
  the same version.
updated: '2026-12-10'
---

## Context

Until now the runner ran the `meeting-report` skill of the `work` plugin, kept in a private skills repository:

- It found the skill through `~/.claude/plugins/installed_plugins.json`, under `work@agent-module-work`.
- Stage 1 ran the skill's scripts with the options of the plugin's version 0.5.0, and the README asked for "0.5.0 or later". A later plugin version that changed a script's options would have broken stage 1 without anything in the runner changing.
- The plugin and the runner were updated apart: a plugin update changed what the installed runner ran at its next start.
- The runner was the only user of the skill outside that repository. The user does not use the skill interactively any more (2026-12-10).

The user asked to remove `meeting-report` from that repository and to integrate it into the runner.

## Decision

- **Where the skill lives:** `skill/meeting-report` in this repository, copied unchanged from that repository (the same blobs and file modes). Its name stays `meeting-report`.
- **How it ships:** `build.rs` builds every file of that folder into the program. `install` writes them to `~/.local/share/meeting-minutes-runner/meeting-report`, beside the old copy first and then in its place. `uninstall` removes it.
- **How the runner uses it:** at the start of every run, and again before probing, stage 1 and stage 2, the runner compares the installed skill with the one it carries, file by file. When any file is missing or differs, the run stops before it looks at a recording, so that no recording uses up an attempt; it logs the reason and notifies "run `meeting-minutes-runner install`". Files the skill does not carry, such as Python's `__pycache__`, are not compared.
- **Why that folder:** stage 2's sandbox settings and permission rules name the skill's folder. They have been tried only with folders without a space (2026-11-29), and `~/Library/Application Support` has one. A failure there would show only in stage 2, after stage 1 had run for minutes. `~/Library/Caches` was not taken because macOS may empty it.
- **What stays:** the skill's venv and name dictionary stay in its own cache folder (`~/.cache/meeting-report`, or `MEETING_REPORT_CACHE`), so nothing has to be set up again. The settings keep `venv_python`.
- **A test ties them together:** every script stage 1 runs, and every option it passes, must be in the built-in skill.

## Options not taken

| Option | Why not |
| --- | --- |
| Make this repository a Claude Code plugin with the skill, and keep finding it through `installed_plugins.json` | Keeps the skill callable from Claude Code, which the user no longer needs. The plugin and the runner would still be updated apart |
| Have `install` copy the skill from the checkout instead of building it in | The checkout can change after the build, so the installed skill could differ from the program's version |
| Install the skill under `~/Library/Application Support/MeetingMinutesRunner` | Its path has a space, which stage 2's sandbox and rules have not been tried with |

## Consequences

- Positive: the runner and the skill it runs are always the same version. A plugin update no longer changes the runner.
- Positive: a change to the skill reaches the agent the same way as a change to the runner: build, then `install`.
- Negative: the skill can no longer be called from Claude Code as `work:meeting-report`. `run-one` processes a recording by hand.
- Negative: the repository now holds Python scripts beside the Rust runner. They are checked only by running the skill on a Mac.
- Neutral: the skill's measured reasons stay in its `SKILL.md` and script docstrings, as before. Its earlier history stays in that private repository.


{% transition from="proposed" to="accepted" date="2026-12-10" %}
The user chose to move the skill into the runner, without interactive use, on 2026-12-10
{% /transition %}
