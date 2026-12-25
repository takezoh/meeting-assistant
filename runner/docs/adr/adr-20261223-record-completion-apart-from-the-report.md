---
id: adr-20261223-record-completion-apart-from-the-report
kind: adr
title: Record that minutes are finished apart from the report file
status: proposed
created: '2026-12-23'
decision_makers:
- user
tags: []
owners: []
relations:
- {type: references, target: adr-20261129-derive-the-queue-from-the-recordings-folder}
source_paths:
- src/runner.rs
- src/state.rs
- src/cli.rs
- src/system.rs
summary: The state file records where each report was placed. Finished minutes are
  not generated again by themselves, except when the default report beside a recording
  is deleted.
---

## Context

[The queue decision](adr-20261129-derive-the-queue-from-the-recordings-folder.md) made the report beside a recording the only mark of "done". That works while every report goes there: a person who deletes one asks for it again.

Reports can now go to a destination of the person's choice. A missing report no longer says what the person wants. Each generation costs up to `max_budget_usd`, by default 10 USD.

On 2026-12-18 the runner built from commit `e4f9dde` was run on Ubuntu 24.04 under WSL, with made-up recordings and a stand-in for Claude. Finished minutes were generated once more in each of these cases:

- a destination ID was pointed at another folder;
- the report was moved out of its destination;
- the person switched from the default destination and tidied away the old HTML. A recording that the state file did not know was also transcribed again.

## Decision

### Completion is recorded

- The state file holds `completed` for each finished recording: the destination ID, the physical folder it stood for, the path in it, and the time.
- The runner writes it when it places a report, in the same state save that records the placement. It also writes it when it sees an HTML beside a recording, also for a recording it did not know. A legacy `done` or `minutes` entry with `placed` is upgraded on the next scan of the same source, whether its report is still there or not.
- A finished recording is not generated again by itself. Whether the report can be found changes only what `status` and the line at the end of `run-one` say: `report placed`, `report missing` or `report location unavailable`, read at the recorded physical root rather than the destination ID's current mapping.
- The destination root is pinned in the delivery before the first write. Once pinned, changing or removing the destination ID does not retarget that placement or its cleanup.

### One exception, for the default

A deleted report is made again only when all of these hold:

- the bundled destination stage and bundled HTML generation are in use;
- the report was placed in the recordings folder, and that is still the same folder;
- the folder can be read and the report is definitely not in it.

This is what the runner did before, so nothing changes for a person without `processing.toml`. A changed recording still follows the ordinary scan rules, and an already-present adjacent HTML still blocks it.

### A person asks for the rest

`run-one --redo` makes finished minutes again. It refuses before anything is spent when generation is disabled, no completion matches the recording, a delivery is pending, the old report is still in its place, or its location cannot be read. It never removes an old report. Redo uses the current settings for placement, so a moved destination can become the new home, and it checks a determinable new target for a collision before generation. The recording stays named-only across retries. The old completion is cleared together with the new pending status, and attempts start again only for this accepted request.

### A destination that cannot be reached is not a failure

The destination root is resolved and checked, and the generated report waits for it. No attempt is used, and a later run places it. A missing folder below a reachable root is still a placement failure. A known bundled route is checked before generation when its destination can be configured; a custom selector may need the generated report before it can choose a route. The runner never creates a missing root.

## Options not taken

| Option | Why not |
| --- | --- |
| Keep taking a missing report as a request, in every destination | It spends money when a person moves files or changes a setting |
| Never make a deleted report again, also not for the default | It would change what people without new settings rely on |
| Put the record inside `placed` | `placed` refuses unknown fields, so an older runner could not read the state file |
| Resume a held recording at the failed stage with `run-one` | Later work: this change keeps today's held action and attempt caps |
| Publish without hard links by copying under a private name and completing an interrupted copy | Later work: this change keeps exclusive hard-link publication; unsupported filesystems fail at placement and keep the verified artifact |

## Consequences

- Positive: moving reports, or changing where they go, costs nothing.
- Positive: a deleted report at the default place is still made again.
- Negative: with another destination, deleting a report no longer brings it back. The person has to run `run-one --redo`.
- Negative: an HTML that was tidied away before this version first looked leaves no trace, so its recording still counts as unfinished. Run the runner once before moving old adjacent reports.
- Negative: an older runner reads the new state file but drops the completion records when it saves, and can generate finished minutes again.
- Neutral: real external, network and cloud-synced folders on a Mac have not been tried.
