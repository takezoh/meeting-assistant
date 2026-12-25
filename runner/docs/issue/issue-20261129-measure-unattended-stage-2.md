---
id: issue-20261129-measure-unattended-stage-2
kind: issue
title: Measure the time and usage of an unattended stage 2
status: done
created: '2026-11-29'
issue_type: plan
tags: []
owners: []
relations: []
subject_paths: []
summary: Run stage 2 unattended on one recording to measure time, usage, refused tools
  and report quality.
disposition_reason: Measured on 2026-11-29 on one real meeting recording; that note is not published.
updated: '2026-11-29'
---

## Opportunity

Stage 2 runs `claude -p` without a person to ask. Its time, its usage and the quality of its minutes are unknown. So are the limits to set: `--max-budget-usd`, the allowed tools, and what the skill does when it cannot read a name.

## Evidence

- Nothing has been run unattended.
- The interactive skill asks the user when a tile name cannot be read (step 4 of `SKILL.md`).

## Context needed to start

- Before running it, the user needs to decide:
  - whether transcripts and screen captures may be sent to Anthropic for each meeting without being asked;
  - which apps' recordings qualify.
- Run it on a recording that already has a report made interactively, and compare the two reports.
- Record:
  - the wall time;
  - the usage reported by `--output-format json`;
  - every tool call the run made;
  - every call that was refused.


{% transition from="open" to="done" date="2026-11-29" %}
Measured on one 9.5-minute meeting; see the note
{% /transition %}
