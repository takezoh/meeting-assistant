---
id: adr-20261129-derive-the-queue-from-the-recordings-folder
kind: adr
title: Derive the queue of recordings from the recordings folder
status: accepted
created: '2026-11-29'
decision_makers:
- user
tags: []
owners: []
relations: []
source_paths:
- src/decide.rs
- src/runner.rs
- src/stages.rs
summary: A LaunchAgent starts one runner on any change of the recordings folder and
  every 10 minutes. The runner rebuilds its queue from the folder and a state file
  each time, so a missed trigger only delays a recording.
updated: '2026-12-02'
---

## Context

The user wants each finished meeting-assistant recording turned into minutes by the `meeting-report` skill, without being asked. That work has two kinds of steps:

- **Stage 1:** steps a script can do. It transcribes the recording locally, using the GPU. A 47-minute meeting takes about 12 minutes on a 16 GB Apple silicon Mac.
- **Stage 2:** steps that need Claude's judgement: naming the speakers, reading shared screens, and writing the minutes.

Three needs were set on 2026-11-24, when a watcher was preferred to a hook in meeting-assistant:

- Recordings wait their turn, because one takes long and uses the GPU and memory.
- Stage 1 does not run while a meeting is being recorded.
- Recordings made while the watcher was not running are picked up later.

What meeting-assistant guarantees:

- A recording is written in `<recordings>/in-progress/` and moved into `<recordings>` when nothing writes it any more. Its own file is moved last, by rename. So an mp4 that appears in `<recordings>` is complete.
- The app creates `in-progress/` when a recording starts and removes it once it is empty.
- Files can stay in `in-progress/` after a recording ended:
  - what a failed start began;
  - a recording that could not be moved.

  They stay until the next start of the app.

What macOS offers to start a job is launchd. `man launchd.plist` says:

- `WatchPaths` starts the job when a path changes. It does not tell the job which path, and it may miss changes; Apple discourages it.
- `StartInterval` skips a firing while the job is running or the Mac is asleep.

[The trigger measurements](../note/note-20261129-launchd-triggers.md) of 2026-11-29 found on the development Mac:

- A change made while the job runs is dropped. It does not start the job again after the job exits.
- Writes inside a subfolder start the job, so `in-progress/` starts it while a recording is made.
- Starts are at least 10 s apart.
- A change while the job is idle is never lost, only delayed by that throttle.

## Decision

### The trigger only says "look again"

- A LaunchAgent runs the runner:
  - on any change of `<recordings>`, with `WatchPaths`;
  - every 10 minutes, with `StartInterval`;
  - at login.
- Its trigger carries no information that the runner relies on.
- A recording that arrives after the runner's last look, while it is still running, is caught only by `StartInterval`. The interval is therefore short: a look at the folder is cheap. The interval bounds how late such a recording starts.
- During a meeting, launchd starts the runner about every 10 s. A runner that finds a recording being made and no stage 2 waiting exits before it loads anything heavy.

### The queue is derived, not stored

The runner rebuilds the queue each time it looks at the folder.

- **Stage 1 waits for** every recording in `<recordings>` that:
  - qualifies (see below);
  - has no report next to it;
  - has not finished stage 1.
- **Stage 2 waits for** every recording that finished stage 1 and has no report.
- **A state file** keeps, per recording, the stage reached, the number of attempts, and the process ID of a stage that is running.

  A stage whose process is gone is taken as interrupted. The recording goes back to waiting and its attempt count goes up.
- **A report is written** under a temporary name and then renamed. So a report that exists is complete, and it is the only mark of "done".

### One runner, one recording at a time

- **The lock:** a runner holds a lock for as long as it runs. A runner that cannot take it exits at once, whether it was started by launchd or by hand.
- **What to run next:** after each recording the runner looks at the folder again.
  1. If no recording is being made and a recording waits for stage 1, it runs stage 1 on the oldest one.
  2. Otherwise, if a recording waits for stage 2, it runs stage 2 on the oldest one.
  3. Otherwise it releases the lock and exits.
- Stage 1 goes first because it can run only while nothing is being recorded. The end of the next recording is itself the next trigger, since its file arrives in the folder.

### A recording is being made while `in-progress/` holds a file written within a minute

- The folder merely holding files is not enough, because files left after a failure stay there.
- While stage 1 runs, the runner checks every few seconds. When a recording starts, it stops stage 1. The steps that finished keep their output, and the recording goes back to waiting without counting an attempt.
- The threshold of one minute rests on the app writing a fragment every 2 s.
  - In a tab recording of a Google Meet call on 2026-12-01, no file in `in-progress/` went more than 2.31 s without a write. The note with that measurement was made on a real meeting and is not published.
  - A recording the app makes itself of a meeting app's window is still to be checked ([the issue](../issue/issue-20261129-measure-in-progress-write-gaps.md)).

### Failures wait for a later run

- **A failure:** the recording keeps its stage, and its attempt count goes up. It is retried by a later run, not by the run that saw it fail. So a failure that repeats costs at most one attempt per run.
- **Three attempts:** after three, the recording is held and the user is notified.
- **Running out of budget:** stage 2 is held at once, because another attempt would cost as much again.

### Stage 2 runs confined

Stage 2 reads what was said and shown in a meeting, with a model that can run commands. Its `claude` is started with these settings:

- **Without the user's settings:** `--restricted`, so the user's hooks, plugins and sandbox exceptions do not apply, nor the project and local settings of the job folder. `--strict-mcp-config` loads no MCP servers.
- **Without asking:** `--permission-mode dontAsk`, so a tool call that no rule allows is refused.
- **Commands:** Bash runs only the skill's venv Python, `ls`, `ffmpeg` and `ffprobe`.
- **Files:**
  - Read, Glob and Grep are allowed in the job folder and the skill.
  - Write and Edit are allowed only in the job folder.
- **Its own sandbox:**
  - no network;
  - reads of system folders, Homebrew, the skill, its venv and Python, and the job folder only;
  - writes to the job folder only.
- **The recording:** an APFS clone of it is placed in the job folder, so the sandbox does not need the recordings folder.
  - The clone shares the data until one side is written, and a write to it never reaches the recording.
  - A hard link would have let stage 2 overwrite the recording, because it may write in the job folder.
  - The clone is made in a staging folder that stage 2 cannot write, then renamed into the job. A rename replaces a link that stage 2 may have left at the target, and does not follow it.
- **What the runner reads back:** the runner itself, outside the sandbox, copies the report next to the recording.
  - Stage 2 could have made the report a link to any file the runner can read, or a pipe that blocks. So the report is opened without following links and without waiting. It must be a regular file with a single name (no hard link), owned by the user.
  - When stage 2's claude exits, the runner kills what is left of its process group, so that no command it started in the background changes the job afterwards.
    - Each member is signalled by its own process ID, never by the group's ID, which could have been reused.
    - A process that left the group is not covered. It is still inside stage 2's sandbox: it has no network and can write only in the job folder.
    - The runner's own operations on the job folder do not follow links: the clone is renamed into place, the report is opened with `O_NOFOLLOW`, and Rust's `remove_dir_all` removes a link without following it.
  - Stage 2's logs, which the runner quotes in its messages, are written outside the job folder.
- **What a later attempt finds:** the job folder outlives stage 2.
  - **Stage 2 again:** it runs in the same folder. Settings that stage 2 left there grant nothing and run no hooks, because `--restricted` ignores them. Its sandbox and its permission mode also refuse writes to them.
  - **Stage 1 again:** stage 1 runs outside any sandbox and skips the steps whose outputs exist. So when a recording is new or has changed, its job folder is removed before the recording waits for stage 1. Stage 1 never starts on what an earlier stage 2 left, nor on the outputs of an earlier version of the file. A folder that cannot be removed keeps the recording out of the queue until a later run removes it.
- **Limits:** a budget per run, and a time limit.

The checks are in [the confinement note](../note/note-20261129-stage-2-confinement.md) and [the note on what stage 2 leaves](../note/note-20261130-what-stage-2-leaves-for-a-later-attempt.md).

### Which recordings qualify

A recording qualifies when:

- its `com.meeting-assistant.app` tag names a meeting app the skill can read;
- it has two audio tracks;
- it is at least 5 minutes long.

Manual recordings and self-tests do not qualify. The list of apps is the user's to decide.

A recording that the user names with `run-one` is processed whatever its app and length, also after a run skipped it. Naming it is the user's decision. It still needs two audio tracks, which stage 1 cannot do without. Where the skill cannot read the app's tiles, the speakers get neutral labels.

## Options not taken

| Option | Why not |
| --- | --- |
| Enqueue a recording when its trigger arrives | launchd does not say which file changed, and a missed trigger would lose the recording for good |
| A resident watcher using FSEvents | It is one more process to keep alive, and it still needs the folder scan to catch what arrived while it was not running |
| `QueueDirectories` | It keeps the job alive while the folder is not empty, and recordings stay in the folder |
| A hook in meeting-assistant that runs a command after saving | meeting-assistant does not transcribe (`PRODUCT.md`), and a watcher needs nothing from it |
| Stage 1 and stage 2 in parallel, one lock each | In a busy-day example it finishes a report about 8 minutes earlier. It needs two locks, and it runs `claude -p` and ffmpeg beside the GPU work |
| Only check for a recording before stage 1 starts | A meeting that starts during stage 1 would share the GPU and memory with the recorder for up to 12 minutes |
| `StartInterval` of 30 minutes | A recording that arrives while the runner is about to exit would wait up to 30 minutes |
| Retry a failure at once, in the same run | A failure that repeats, such as running out of budget, would cost three attempts within minutes |
| Run stage 2 with the user's own Claude Code settings | Their sandbox allows every network domain, and their hooks and plugins would run on untrusted meeting content |
| Cloud routines or `/loop` | A cloud routine cannot reach the recordings or the GPU. `/loop` needs an open session |

## Consequences

- Positive: a missed or skipped trigger delays a recording until the next change or for at most 10 minutes. No recording is lost.
- Positive: deleting a report makes the runner write it again.
- Positive: stage 2 can make progress during a meeting, because it does not use the GPU.
- Negative: every change of the folder starts the runner. This includes the change it causes itself by writing a report, and every write of a recording in progress, about every 10 s during a meeting. Each such start costs one process start and one scan.
- Negative: stopping stage 1 when a meeting starts wastes the GPU time spent on the step it was in.
- Negative: stage 2 sends the transcript and screen captures to Anthropic for each meeting, without asking each time.
- Negative: in stage 2 every shell command ends with exit code 1, because the sandbox refuses Claude Code's own bookkeeping write. The prompt tells the model to judge commands by their output.
- Neutral: the runner lives outside meeting-assistant and depends on its output contract: `in-progress/`, the rename, and the metadata tags.


{% transition from="proposed" to="accepted" date="2026-11-29" %}
The user had the runner put into operation on 2026-11-29
{% /transition %}
