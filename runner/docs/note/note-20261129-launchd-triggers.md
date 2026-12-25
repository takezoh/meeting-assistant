---
id: note-20261129-launchd-triggers
kind: note
title: launchd triggers on the development Mac, 2026-11-29
status: draft
created: '2026-11-29'
tags: []
owners: []
relations:
- {type: references, target: adr-20261129-derive-the-queue-from-the-recordings-folder}
source_paths:
- experiments/launchd-triggers/run.sh
- experiments/launchd-triggers/job.sh
summary: WatchPaths dropped changes made while its job ran, fired for writes in a subfolder, and spaced launches 10 s apart.
---

## Summary

`experiments/launchd-triggers/run.sh` loaded two temporary LaunchAgents, made changes in a watched folder, and logged every start and end of the job. It ran on 2026-11-29 on an Apple M1 Mac with macOS 26.7.3.

What matters for the runner:

1. **Changes made while the job runs are dropped.** Two files arrived during a run. Neither started the job again after it exited.
2. **Writes inside a subfolder start the job.** A file in `watched/in-progress/` grew every 2 s for 20 s, and the job started 3 times. A recording in progress will therefore start the runner about every 10 s.
3. **Launches are at least 10 s apart.** A change 3 s after the last launch was not dropped: the job exited at once, and the change started it 10.5 s after the first start. This is launchd's throttle (`ThrottleInterval`, 10 s by default).
4. **The job is told nothing.** Its environment held no variable naming the changed path.
5. **Loading the agent starts the job once,** although `RunAtLoad` was not set.
6. **A job that writes into the folder starts itself once more.** A job wrote a report there (temporary name, then rename). It was started once more 10 s later, and that run wrote nothing, so there was no loop.
7. **`StartInterval` skips firings while the job runs.** With an interval of 10 s and a job of 25 s, the job ran twice in 75 s. The second run started 10 s after the first ended.

## Notes

### Results

The log is `experiments/launchd-triggers/results/2026-11-29_20-19-50.log`. Times are seconds after the agent was loaded.

| Step | Change | Starts | When |
| --- | --- | ---: | --- |
| Load | `launchctl bootstrap`, no `RunAtLoad` | 1 | 0.3 s; the run lasted 15 s |
| 1 | `a.mp4` renamed into the folder during that run | 0 | — |
| 2 | `b.mp4` renamed into the folder during that run | 0 | none after the run ended at 15.3 s, up to 39 s |
| 3 | Append to `a.mp4` in the folder | 1 | 0.7 s after |
| 4a | `mkdir watched/in-progress` | 1 | 0.1 s after |
| 4b | Create `watched/in-progress/c.mp4` | 1 | at once |
| 4c | Append to `c.mp4` every 2 s for 20 s | 3 | 0.1 s, 10.4 s, 20.3 s after the first append |
| 5 | `d.mp4`, then `e.mp4` 3 s later; the job exits at once | 2 | 0.7 s, then 11.2 s after `d.mp4` |
| 6 | `f.mp4`; the job writes `out.html` once | 2 | 0.5 s, then 10.6 s |
| 7 | `StartInterval` 10 s, job runs 25 s | 2 in 75 s | 10 s after load, then 10 s after the first run ended |

Variables in the job's environment: `HOME LOGNAME OSLogRateLimit PATH PWD SHELL SHLVL SSH_AUTH_SOCK TMPDIR USER XPC_FLAGS XPC_SERVICE_NAME`.

### What follows for the runner

- **Rule 1 has a race.** The runner's loop looks at the folder again after each recording, so arrivals during processing are caught. A recording that arrives after the last look, before the runner exits, is not caught by `WatchPaths`. The next `StartInterval` firing catches it.
- **Rule 2 makes the early exit matter.** During a meeting the runner is started about every 10 s. Each start must find that a recording is being made and exit quickly.
- **Rule 6 is harmless.** It costs one extra scan after each report, as long as a run that finds nothing to do writes nothing into the folder.

### Not covered

- Sleep and wake. `man launchd.plist` says a `StartInterval` firing during sleep is missed.
- Logout and login.
- Many changes in a short time. The man page warns that changes may be missed; no change was missed here except while the job ran.
- Whether the throttle applies the same way to a job that runs longer than 10 s and exits after a change that arrived while it was idle.
- Another macOS version.
