---
id: adr-20261218-use-windows-sys-for-the-windows-backend
kind: adr
title: Use windows-sys for the Windows backend
status: proposed
created: '2026-12-18'
decision_makers:
- user
tags: []
owners: []
relations: []
source_paths:
- Cargo.toml
- src/platform/windows
- AGENTS.md
summary: The Windows backend calls job objects, thread control and handle information
  through windows-sys; std provides neither process jobs nor handle link counts.
---

## Context

The Windows backend needs APIs the standard library does not expose:

- A job object that holds the command and every process it starts. If the runner cannot put a process in the job, it must not let that process run. `std::process::Command` creates processes and pipes, but it cannot create or assign a job object, terminate a job, or resume a process started with `CREATE_SUSPENDED` through Toolhelp thread enumeration.
- Handle information for inputs: `GetFileInformationByHandle` gives the link count and file type of an open handle, and `GetFileType` tells a disk file from a pipe or device. `std::fs::Metadata` on Windows does not expose the link count.
- Windows time and power calls: `GetLocalTime` keeps wall-clock labels including milliseconds, `TzSpecificLocalTimeToSystemTimeEx` converts a local recording name fallback with the zone's rules, `SetThreadExecutionState` keeps the machine awake, and `SHGetKnownFolderPath` finds the user's Videos folder. `std::fs::canonicalize` also returns `\\?\` paths that have to be mapped to ordinary drive and UNC paths.
- The watcher's logon entry: `RegOpenKeyExW`, `RegCreateKeyExW`, `RegSetValueExW`, `RegQueryValueExW` and `RegDeleteValueW` read and write the `Run` value, and tests load a private hive with `RegLoadAppKeyW` so the person's registry is not touched.
- Keeping the watcher from holding the installer's output pipe open: `GetStdHandle` from `Win32_System_Console` and `SetHandleInformation` clear the inherit flag on the installer's standard handles before starting the watcher, so whoever reads the installer's output reaches its end while the watcher runs.

The command quoting, environment block and pipes stay in `std::process::Command`; the lock uses `std::fs::File::try_lock` and ordinary filesystem operations stay in `std`.

## Decision

- Add `windows-sys` as a dependency for `cfg(windows)` only, pinned to version 0.61 with only the feature modules the backend calls: `Win32_Foundation`, `Win32_Security`, `Win32_Storage_FileSystem`, `Win32_System_Com`, `Win32_System_Console`, `Win32_System_Diagnostics_ToolHelp`, `Win32_System_JobObjects`, `Win32_System_Power`, `Win32_System_Registry`, `Win32_System_SystemInformation`, `Win32_System_Threading`, `Win32_System_Time` and `Win32_UI_Shell`.
- Keep the Unix dependency list (`libc`, `serde`, `serde_json`) unchanged. This ADR widens the `AGENTS.md` rule on dependencies by exactly this one Windows-only dependency, and `AGENTS.md` is updated to say so.
- Call the Windows APIs directly from `src/platform/windows/`; do not add an abstraction over the two systems beyond the existing platform interface.
- The status remains `proposed`: the owner decides whether to accept it.

## Consequences

- Positive: the Windows backend has job lifetime control, link counts, time conversion and known-folder lookup without writing a launcher or FFI declarations of its own.
- Negative: `windows-sys` adds one target-specific dependency and a generated API surface to update when the backend uses another Windows call.
- Neutral: the Unix build and its dependency tree do not change.
