---
id: issue-20261129-measure-pacing-under-stage-1
kind: issue
title: Measure recording pacing while today's stage 1 runs
status: open
created: '2026-11-29'
issue_type: plan
tags: []
owners: []
relations: []
subject_paths: []
summary: Compare recorder pacing on an idle Mac and while today's stage 1 runs, to
  decide whether stopping stage 1 is needed.
---

## Opportunity

The runner is to stop stage 1 when a recording starts. That costs the GPU time already spent. Measuring how much today's stage 1 delays a recording tells whether stopping it is needed, or whether lowering its priority is enough.

## Evidence

- On 2026-11-24 the old transcription (32-bit, swapping heavily) ran beside a recording.
  - 417 of 108,278 writing steps began late.
  - No time was skipped.

  The measurement was made on real meetings and is not published.
- Today's `transcribe.py` loads its models at 16-bit precision and frees each after use. Its effect on a recording was not measured.

## Context needed to start

- The measure is the pacing line meeting-assistant logs at the end of each recording: late steps, the slowest step, and skips.
- A comparison needs two manual screen recordings of the same length by the user:
  - one with the Mac idle;
  - one while stage 1 transcribes an existing recording.
- Optionally a third, with stage 1 under `taskpolicy -b`.
