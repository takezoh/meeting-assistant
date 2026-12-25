---
id: issue-20261129-build-the-runner
kind: issue
title: Build the runner once the measurements are in
status: done
created: '2026-11-29'
issue_type: plan
tags: []
owners: []
relations: []
subject_paths: []
summary: Build the LaunchAgent, lock, derived queue, both stages and notifications
  once the open measurements are in.
disposition_target: adr-20261129-derive-the-queue-from-the-recordings-folder
updated: '2026-11-29'
---

## Opportunity

Build the runner of [the decision](../adr/adr-20261129-derive-the-queue-from-the-recordings-folder.md):

- the LaunchAgent;
- the lock;
- the queue derived from the folder and the state file;
- stage 1 with the skill's scripts;
- stage 2 with `claude -p`;
- notifications.

## Evidence

The decision rests on these measurements:

- launchd's triggers: [the note](../note/note-20261129-launchd-triggers.md).
- The load: measured once while a real meeting was recorded; that note is not published.
- Still open:
  - [in-progress write gaps](issue-20261129-measure-in-progress-write-gaps.md);
  - [pacing under stage 1](issue-20261129-measure-pacing-under-stage-1.md);
  - [unattended stage 2](issue-20261129-measure-unattended-stage-2.md).

## Context needed to start

- The skill is installed in a folder named after its version, so the LaunchAgent cannot name it. The runner needs a stable path to the skill's scripts, kept up to date by an install step.
- The order to build in:
  1. One recording by hand: stage 1, then stage 2.
  2. The queue and the lock.
  3. The LaunchAgent and notifications.


{% transition from="open" to="done" date="2026-11-29" %}
Built and installed on the development Mac on 2026-11-29
{% /transition %}
