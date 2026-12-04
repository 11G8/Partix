# Parq Safety Model

> *"Users trusted us with their disks. Break that trust and it's over."*

This document defines how Parq prevents data loss. Read it before adding a new feature, and if you introduce a new risk, submit a PR that updates this document along with it.

## Threat model

Scenarios Parq must prevent:

1. **Wrong disk selected**: the user thought it was a USB drive but it is actually the system disk
2. **Operating on a volume in use**: destructive operations on a mounted volume with open files
3. **Destroying boot-dependent areas**: volumes holding BitLocker keys, the page file or the hibernation file
4. **Crash / power loss mid-operation**: the partition table is left in an inconsistent state
5. **Software bugs / wrong IOCTLs**: our code writing to the wrong LBA
6. **Race conditions**: another tool changing the disk at the same time

## 4-stage operation pattern

Every destructive operation (create/delete/format/resize partition) goes through the following 4 stages **in order**. Code that skips a stage gets its PR rejected.

### 1. Plan (read-only)

```rust
let plan: PartitionPlan = partition::plan_<operation>(&disk, params)?;
```

- Reads the disk state and only **computes** what changes are needed.
- Writes nothing to the disk.
- Result: a `PartitionPlan` struct, in a form that can be shown to the user.

### 2. Validate (safety guards)

```rust
safety::validate(&plan)?;
```

All of the following must pass:

- The target is not the system disk. The only exception, behind a dedicated guard, is the online `Resize-Partition`
  resize of the currently booted NTFS volume.
- The target's BitLocker status is confirmed as `NotEncrypted`. Encrypted/locked/query failure are all refused.
- Resize/move targets are not mounted (V1 treats an existing drive letter as the in-use signal).
  Delete is the exception: if the partition has a drive letter, it is removed as the first step of
  the same transaction (`remove_partition_access_path`, then `remove_partition`), and the preview
  says so. All other delete guards (disk allowlist, boot/system, BitLocker) still apply.
- Format follows the same rule as delete for drive letters (`Format-Volume` dismounts the volume
  itself). It is refused for FAT32 above 32 GB, unsupported file systems and invalid labels.
- Changing or assigning a drive letter only needs the metadata guard (data is kept). The letter must
  be C–Z and free on the whole computer (`Win32_LogicalDisk`, which includes network drives).
- Wipe disk only needs the disk guard (system/internal/read-only disks refused) and refuses any disk
  holding a boot/system partition. It runs `Clear-Disk` then `Initialize-Disk` in one transaction.
  The **secure** variant replaces `Clear-Disk` with `diskpart clean all` (zeros every sector, so
  data can't be recovered by software). Because diskpart only knows disk numbers, the same
  PowerShell script re-checks that number N still has the planned model and size, and is not a
  system/boot disk, right before calling diskpart; otherwise it aborts without writing. On SSDs and
  flash drives, spare cells the drive hides from the OS are out of reach (the UI says so).
- Creating a partition at a chosen position (click on free space) aligns the offset up to 1 MiB and
  refuses positions inside an existing partition or sizes larger than the free area there.
- MBR ↔ GPT conversion is only offered on **empty** disks (no partitions), so it never loses data.
  MBR is refused on disks larger than 2 TiB.
- Enough free space (for resize/move)
- It is external/removable media (V1 allowlist)
- Right before execute, the disk is re-enumerated and the plan recomputed with the same input must be identical to the preview plan.

The system volume resize exception requires all of `is_system disk + is_boot partition + NTFS + drive letter +
BitLocker NotEncrypted + writable disk`. EFI/MSR/Recovery and moving the system volume are not covered
by this exception.

Moving the start LBA of the system volume is only allowed through a separate developer WinPE path. It checks the real WinPE
environment (`SystemDrive=X:`, `wpeutil.exe`, the `MiniNT` registry key) and requires both
`PARQ_ENABLE_V2_DESTRUCTIVE=1` and `PARQ_ENABLE_OFFLINE_SYSTEM_MOVE=1` to be set.
It also re-verifies right before running: GPT/NTFS, BitLocker fully off, size/model/serial of the target and checkpoint disks,
source/target LBAs, the checkpoint volume extent, physical separation of the two disks, and a strong confirmation phrase.
If the disk numbers change after booting WinPE, it stops instead of guessing. For the detailed operating
procedure, follow `winpe-offline-system-move.md`.

On validation failure it refuses with `ParqError::SystemPartitionProtected`, `ValidationFailed`, etc. No bypass flag (`--force`) is added in V1.

### 3. Preview (explicit user confirmation)

- The Tauri command returns the `PartitionPlan` to the frontend.
- The frontend shows the following in human-readable form:
  - Which disk (model, serial, size)
  - Which partitions are changed/deleted/created
  - The areas where data loss happens (highlighted)
  - Estimated duration
- The user confirms by **typing** the disk serial/label (no plain OK button).
- Red is only for **irreversible** operations. Dangerous but reversible operations use yellow/amber.

### 4. Execute (transaction + run)

```rust
let txn = transaction::begin(&plan)?;  // log before writing to the disk
match partition::execute(&plan, &txn) {
    Ok(_) => txn.commit()?,
    Err(e) => {
        txn.fail()?;  // records the failure; does not mean an automatic rollback
        return Err(e);
    }
}
```

- The transaction audit log is written with fsync to `%LOCALAPPDATA%\Parq\transactions\<id>.json`.
- In V1 a `failed` result means the failure happened, not that it was automatically rolled back. For operations that
  can partly succeed, like a format failing during creation, the step log must be checked manually.
- V2 MBR/GPT moves resume after an interruption using a separate checkpoint and SHA256 verification. For GPT, the backup
  entries/header are written first, then the primary entries/header, and each boundary is recorded in the checkpoint.
- The WinPE system volume move records the GPT update and the NTFS boot metadata update as separate resumable stages.
  The NTFS stage only proceeds when the completed data/GPT checkpoint, the new partition start/length, and the single physical
  extent of the drive letter all match. The primary/backup boot sectors are written at relative offsets through a locked,
  dismounted volume handle, then flushed and verified by reading back the whole sector.

## System disk definition

`safety::is_system_disk()` is `true` if **any** of the following applies:

- The disk holding the Windows boot volume (`GetSystemDirectoryW` → volume → disk)
- A disk with an EFI system partition
- A disk with a volume holding the page file (`Win32_PageFileUsage`)
- A disk with a volume holding the hibernation file (`hiberfil.sys`)
- A disk with a volume holding the current user profile

**In V1, operations on the system disk are blocked.** The UI shows it as read-only only.

## External media allowlist (V1)

In V1, a disk that allows writes must satisfy all of the following:

- `BusType` is `USB`, `SD`, `MMC`, `IEEE1394`, or `Storage Spaces` (external)
- or `IsRemovable == true`
- and none of the system disk conditions apply

Internal SATA/NVMe SSDs/HDDs are read-only in V1. To be extended in V2.

### Dev-only bypass (`PARQ_DEV_ALLOW_INTERNAL_DISKS`)

Virtual NVMe disks in VMs (VMware/Hyper-V) and VHDX files mounted with `Mount-VHD` are
detected as `BusType=Virtual` or `BusType=NVMe` and get blocked by the allowlist above.
So developers can test destructive operations in those environments, there is an explicit bypass
through an environment variable.

```sh
# For development/testing only: never set this on a regular user's machine
PARQ_DEV_ALLOW_INTERNAL_DISKS=1 cargo run --example enumerate
PARQ_DEV_ALLOW_INTERNAL_DISKS=1 cargo tauri dev
```

Rules:

- The **only** guard bypassed is the bus-type check. The system disk / read-only / boot partition /
  system partition / mount state guards all still apply.
- While the bypass is on, a `WARN parq::safety` log is written on every call, leaving a trace of its use.
- It is never exposed in the UI / user settings / a `--force` CLI flag / `tauri.conf`.
  The environment variable is the only way to turn it on.
- Works regardless of build mode (debug/release). Since someone could take a release build and turn it on by accident,
  the environment variable name is deliberately long and explicit.

## Transaction log format

```json
{
  "id": "uuid-v4",
  "started_at": "ISO-8601",
  "operation": "delete_partition",
  "disk": {
    "id": "disk-serial-or-id",
    "model": "...",
    "size_bytes": 0
  },
  "plan_hash": "sha256",
  "before": { "...disk state snapshot..." },
  "steps": [
    { "step": "...", "status": "pending|done|failed" }
  ],
  "ended_at": null,
  "result": "committed | failed: <reason> | dropped_without_finalize | null"
}
```

Logs can be viewed in the UI after a crash. A V2 move resumes from its checkpoint when the same move is requested again;
a UI that offers automatic recovery at startup is still future work.

## Absolutely forbidden (code level)

The following must **never** appear in the code:

- `unwrap()` / `expect()` on production paths
- Safety guard bypasses (`--force`, `unsafe_skip_check`, etc.)
- Code that writes to the disk without a transaction
- Hardcoded `\\.\PhysicalDriveN`
- Automated tests writing to a real physical disk
- Guessing the system disk from the disk index (e.g. "0 means system"): **always** use the checks defined above

## Test environment

- All destructive operation tests run on VHD/VHDX. (`scripts/create-test-vhd.ps1`)
- Integration tests are single-threaded (`--test-threads=1`)
- No admin-rights write tests in CI

## Change history

This document is updated in every PR that changes the safety model. Code that bypasses the model without updating it is not merged.

- 2026-04-28: Initial version (V0 scaffold)
- 2026-09-29: Documented the developer WinPE system volume move gate and the pre-run fingerprint verification
- 2026-10-06: Documented the rule that NTFS boot metadata is resumed as a separate checkpoint stage after GPT completes
- 2026-12-04: Delete may remove the drive letter itself as its first step (one confirmation instead of two operations).
  Release builds request administrator rights at launch; without them the UI explains why writes are blocked.
- 2026-12-04: Added format, drive letter, wipe disk and empty-disk MBR/GPT conversion rules.
