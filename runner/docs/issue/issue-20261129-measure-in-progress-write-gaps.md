---
id: issue-20261129-measure-in-progress-write-gaps
kind: issue
title: Measure how often in-progress files are written during a recording
status: open
created: '2026-11-29'
issue_type: plan
tags: []
owners: []
relations: []
subject_paths:
- experiments/in-progress-activity/observe.py
summary: Measure the longest gap between writes of in-progress files during a window
  recording the app makes itself; a tab recording was measured on 2026-12-01.
---

## Opportunity

The runner is to treat a recording as running while a file in `in-progress/` was written within a threshold (one minute is proposed). It needs the longest gap between two writes of a recording's files, and how long they stay unchanged before they are moved. Then the threshold can rest on data rather than on the code's setting.

## Evidence

- meeting-assistant on macOS writes a movie fragment every 2 s (`crates/app/src/platform/mac/recorder/writer.rs`, `FRAGMENT_INTERVAL_SECONDS`). That the file's modification time then changes every 2 s was not observed.
- Files can stay in `in-progress/` after a recording ended:
  - what a failed start began;
  - a recording that could not be moved.

  They stay until the next start of the app (`crates/core/tests/coordinator.rs`). So "the folder is not empty" does not mean "a recording is running".
- The app creates `in-progress/` when a recording starts and removes it once it is empty (`crates/app/src/adapters/mod.rs`, `prepare` and `publish`).

## Context needed to start

- `experiments/in-progress-activity/observe.py` samples the folder every 0.5 s. It exits once a recording has come and gone.
- Two runs saw no recording, while meeting-assistant was running:
  - from 2026-11-29 20:20 to 2026-11-30 04:23, a Sunday night;
  - from 2026-11-30 04:30 to 18:31, a Monday.

  The newest recording was then from 2026-11-26. Start the observer on a day a meeting is expected, with `--timeout` long enough to reach it.
- Covered on 2026-12-01 in a real tab recording (that note is not published):
  - a tab recording from the browser extension, of a Google Meet call;
  - the time between the end of that call and the handover, while the app merged and annotated.
- Still to cover:
  - a recording that the app makes itself of a meeting app's window, such as a Slack huddle;
  - its handover.
- Never start or stop a recording for the measurement without the user.
