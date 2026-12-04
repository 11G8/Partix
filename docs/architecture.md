# Parq Architecture (V0)

This document describes the V0 to V1 structure of Parq. For the safety model see [safety-model.md](safety-model.md).

## Layers

```
┌─────────────────────────────────────────────────────────────┐
│  Frontend (React + Vite + TS, src/)                         │
│  - Disk list, partition visualization, plan/preview UI      │
│  - Backend calls only via @tauri-apps/api invoke()          │
└────────────────────────────┬────────────────────────────────┘
                             │ Tauri IPC (JSON)
┌────────────────────────────┴────────────────────────────────┐
│  Tauri commands (src-tauri/src/commands/)                   │
│  - read.rs : queries only                                   │
│  - write.rs : destructive operations (added in V1)          │
│  - every write must pass the safety guard to run            │
└──────┬──────────────────┬───────────────────┬───────────────┘
       │                  │                   │
       ▼                  ▼                   ▼
┌─────────────┐ ┌──────────────────┐ ┌──────────────────┐
│ disk/       │ │ safety/          │ │ partition/, fs/  │
│ (read-only) │ │ - system protect │ │ - danger zone    │
│             │ │ - mount check    │ │ - 4-stage pattern│
│             │ │ - free space etc │ │                  │
└──────┬──────┘ └────────┬─────────┘ └────────┬─────────┘
       │                 │                    │
       └─────────────────┼────────────────────┘
                         ▼
              ┌──────────────────────────┐
              │ transaction/             │
              │ - begin / commit / fail audit logging
              │ - %LOCALAPPDATA%\Parq\transactions\<uuid>.json
              └────────────┬─────────────┘
                           ▼
              ┌──────────────────────────┐
              │ platform/windows.rs      │
              │ - diskpart wrapper       │
              │ - PowerShell Storage     │
              │ - WMI                    │
              │ (direct IOCTL after V2)  │
              └──────────────────────────┘
```

## Data flow: destructive operation

Example: the user wants to format a partition on a USB disk.

```
[User]                    [Frontend]              [Backend]
   │                          │                       │
   │  click Format button     │                       │
   ├─────────────────────────▶│                       │
   │                          │  invoke('plan_format')│
   │                          ├──────────────────────▶│
   │                          │                       │ 1. plan: read-only computation
   │                          │                       │ 2. validate: safety guards
   │                          │   PartitionPlan       │
   │                          │◀──────────────────────┤
   │  preview dialog          │                       │
   │◀─────────────────────────┤                       │
   │  type disk serial        │                       │
   ├─────────────────────────▶│                       │
   │                          │ invoke('execute_format│
   │                          │           _dangerous')│
   │                          ├──────────────────────▶│
   │                          │                       │ 3. transaction::begin
   │                          │                       │ 4. platform::format
   │                          │                       │ 5. transaction::commit
   │                          │   ExecutionResult     │
   │                          │◀──────────────────────┤
   │  show result             │                       │
   │◀─────────────────────────┤                       │
```

The key point is that the `plan` stage and the `execute_*_dangerous` stage are **separate IPC calls**. It only runs once the user has seen the preview and explicitly triggers the second call.

## V1 backend strategy: wrapping system tools

In V1 we avoid calling IOCTLs directly and wrap proven system tools instead:

| Operation         | V1 implementation                   | V2 candidate (direct IOCTL)      |
|-------------------|-------------------------------------|----------------------------------|
| Disk enumeration  | WMI (`Win32_DiskDrive`)             | `IOCTL_STORAGE_QUERY_PROPERTY`   |
| Partition enum.   | WMI (`MSFT_Partition`)              | `IOCTL_DISK_GET_DRIVE_LAYOUT_EX` |
| Create/delete     | PowerShell `New/Remove-Partition`   | `IOCTL_DISK_SET_DRIVE_LAYOUT_EX` |
| Format            | PowerShell `Format-Volume`          | `FSCTL_*`                        |
| Change label      | PowerShell `Set-Volume`             | `SetVolumeLabelW`                |
| Resize            | PowerShell `Resize-Partition`       | (to be considered after V2)      |
| MBR ↔ GPT convert | (not supported in V1)               | (after V2)                       |

Why:
1. **Proven code**: maintained by Microsoft; their bugs are not our responsibility.
2. **Reproducible**: users can verify the same commands themselves.
3. **Speed**: ship V0 quickly.
4. **Risk spreading**: rules out IOCTL bugs in our code destroying data.

Downsides:
- Overhead of calling an external process.
- Dependency on output parsing (PowerShell can output JSON, using `ConvertTo-Json`).
- Some operations are not supported by the system tools.

## Module responsibilities

| Module            | Responsibility                                    | Writes?    |
|-------------------|---------------------------------------------------|------------|
| `commands/`       | Tauri IPC entry points, input validation          | (delegates)|
| `disk/`           | Disk/partition queries                            | ❌         |
| `partition/`      | Partition plan/execute (4 stages)                 | ✅ via txn |
| `fs/`             | File system plan/execute (4 stages)               | ✅ via txn |
| `safety/`         | System disk/volume protection checks              | ❌         |
| `transaction/`    | Operation log, commit, rollback                   | ✅ (log only)|
| `platform/`       | OS adapters (Windows: diskpart/PS/WMI wrappers)   | ✅ via txn |
| `error.rs`        | Unified `ParqError` enum                          | ❌         |

## Open decisions (TBD)

- Internationalization (i18n): V1 Korean/English. Library undecided (react-i18next vs. own functions)
- State management: prop drilling during the V0 mock data stage. Consider zustand or react-query once real V1 data comes in.
- Chart library: the partition bar is custom-built (currently). Revisit if a disk usage donut etc. is needed later.

## Change history

- 2026-04-29: V0 initial sketch
