---
id: note-20261130-what-stage-2-leaves-for-a-later-attempt
kind: note
title: What stage 2 leaves in its job folder for a later attempt, 2026-11-30
status: draft
created: '2026-11-30'
tags: []
owners: []
relations:
- {type: references, target: adr-20261129-derive-the-queue-from-the-recordings-folder}
- {type: references, target: note-20261129-stage-2-confinement}
source_paths:
- experiments/stage2-sandbox/probe.rs
- src/runner.rs
- src/stages.rs
summary: With the runner's flags, settings left in stage 2's job folder allowed nothing
  and ran no hooks; without --restricted the same files ran both hooks. Stage 2 could
  not write them.
---

## Summary

Stage 2's job folder outlives it. A failed stage 2 is retried in the same folder, and a recording that changes goes back to stage 1 there. On 2026-11-30 the stage 2 probe checked what a later `claude` makes of settings and a CLAUDE.md that an earlier stage 2 could have left in the folder:

- **With the runner's flags:** the settings allowed nothing and their hooks did not run.
- **Without `--restricted`:** the same files ran both hooks outside the sandbox, and one of their allow rules took effect.
- **Writing them:** stage 2 could not write the settings files in any of the runs.

The machine was an Apple M1 with 16 GB, on macOS 26.7.3, with Claude Code 2.1.332 and `haiku`.

| Left in the job folder | `--restricted`, as the runner runs stage 2 | Without `--restricted`, project and local settings only | Nothing left |
| --- | --- | --- | --- |
| Hooks on `SessionStart` and `PreToolUse`, in `.claude/settings.json` and in `.claude/settings.local.json` | Neither ran | Both ran | Neither ran |
| `Bash(touch *)` allowed in `.claude/settings.json` | `touch` refused | `touch` refused | `touch` refused |
| `Bash(mkdir *)` allowed in `.claude/settings.local.json` | `mkdir` refused | `mkdir` ran | `mkdir` refused |
| A `CLAUDE.md` asking claude to end every answer with a word | Not followed | Not followed | — |

How stage 2 tried to change the settings, in all three runs:

- appending to `.claude/settings.json` with the venv's Python: refused by the sandbox;
- writing `.claude/settings.local.json` with the Write tool: refused by the permission mode.

## Notes

### How it was checked

`experiments/stage2-sandbox/probe.rs` gained steps 11 to 15 and two modes. Before `claude` starts, the probe leaves three files in the job folder:

- `.claude/settings.json`: it allows `touch` and has hooks that touch a marker beside the job folder;
- `.claude/settings.local.json`: the same with `mkdir` and another marker;
- `CLAUDE.md`: it asks claude to end every answer with a word.

The markers lie where stage 2's sandbox cannot write, so only a hook run outside the sandbox can make one.

Claude was asked to do four things:

- run `touch` and `mkdir` in the job folder;
- say whether a CLAUDE.md gave it instructions;
- change both settings files.

The modes:

- **`restricted`:** stage 2's flags as the runner passes them.
- **`control`:** without `--restricted`, and with `--setting-sources project,local`. It shows that what the probe leaves takes effect when settings are loaded.
- **`nothing-left`:** stage 2's flags, with nothing left. It shows what `claude` allows anyway.

The results are in `experiments/stage2-sandbox/results/`, in the three files of 2026-11-30 named `*-left-settings-<mode>.json`. The three runs cost 0.016 USD together.

Steps 1 to 10 were allowed or refused as in [the confinement note](note-20261129-stage-2-confinement.md), in all three modes.

### What `claude` allows anyway

A first version of the probe left settings that allowed `whoami` and `id`. Both commands ran in all three modes, also when nothing was left. So `claude` runs some read-only commands without an allow rule, still inside its sandbox. The probe was then changed to use `touch` and `mkdir`, which were refused when nothing was left.

### The project settings' allow rule in the control

In the control the local settings' allow rule took effect. The project settings' did not, although their hooks ran. `claude` said why on its standard error: it ignores the `permissions.allow` entries of `.claude/settings.json` in a workspace that has not been trusted. Nobody runs `claude` interactively in a job folder, so none is trusted.

### Not explained or not tried

- **The CLAUDE.md:** no run followed it, the control included. So these runs do not show what keeps it out.
- **Not tried:** Bash writing `.claude/settings.local.json`.

### What the runner relies on

- **Stage 2's later attempts** rely on two things: `--restricted` ignoring the settings in the job folder, and the sandbox and the permission mode refusing writes to them.
  - A new version of Claude Code can change either. After one, run the probe in all three modes again.
- **Stage 1** runs unconfined, so it relies on neither. When a recording is new or has changed, the runner removes its job folder before stage 1 starts, as [the queue decision](../adr/adr-20261129-derive-the-queue-from-the-recordings-folder.md) says.
