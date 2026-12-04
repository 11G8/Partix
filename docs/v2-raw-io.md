# Parq V2: Raw I/O inventory

> Phase 0 design document (2/5). **0 lines of code.** This document lists the Windows raw I/O primitives
> V2 will use, maps each one to the `windows-rs` API, and pins down the safety/alignment/cache rules.
> It assumes `v2-charter.md` §2·§3·§6.

**Status**: Draft, awaiting review
**Written**: 2026-07-09
**Prerequisites**: `v2-charter.md` (Ratified)
**Dependents**: `v2-checkpoint-format.md` and `v2-move-algorithm.md` cite the primitives in this document.

---

## 0. Scope of this document

V1 **never once opened** a raw disk handle: everything wrapped the PowerShell `Storage` module.
For "start LBA moves", V2 opens `\\.\PhysicalDriveN` directly, reads sectors (first), and writes them later.
This document defines **what is called** and **the safety premise of each call**. **How the move works** (algorithm)
belongs to `v2-move-algorithm.md`, **how recovery works** to `v2-checkpoint-format.md`.

Re-stating the charter §3-5 rule: **raw I/O read code and write code must be separate PRs.** This document specifies
both, but implementation PRs are forced into the order read (PR1–PR3) → verification → write (PR4).

---

## 1. Handle inventory

V2 only opens 3 kinds of kernel objects. No other paths are opened.

| # | Path | Purpose | Access | V2 phase |
|---|------|------|------|---------|
| H1 | `\\.\PhysicalDriveN` | whole-disk raw read/write, geometry | read→R/W | Phase 2–3 |
| H2 | `\\.\X:` (volume) | volume lock / dismount / flush | R/W (for the lock) | Phase 2 |
| H3 | (none) | file system file handles are not opened | — | — |

`N` is `Disk::number` (existing `disk/mod.rs`), `X:` is `Partition::drive_letter`. Both are obtained by
**re-enumerating at runtime**: never hardcoded (absolute rule in CLAUDE.md).

> **Note**: `Disk::number` can change on every reboot/reconnect, so V1 uses `Disk::id` (serial/GUID) as the
> stable identifier. Right before a raw open, `disk::enumerate()` **re-confirms** `id → number`, then
> the handle is opened immediately. On an id mismatch it stops immediately.

---

## 2. windows-rs API mapping

Dependency: the `windows` crate (approved in charter §6). Needed features:

```toml
# Already in Cargo.toml
"Win32_Foundation",
"Win32_Storage_FileSystem",   # CreateFileW, ReadFile, WriteFile, FlushFileBuffers
"Win32_System_IO",            # DeviceIoControl, OVERLAPPED
"Win32_System_Ioctl",         # IOCTL_DISK_*, FSCTL_* constants and structs
# Considered for V2
"Win32_System_Threading",     # (if needed) event-based OVERLAPPED
```

### 2.1 Opening the handle: `CreateFileW`

```
windows::Win32::Storage::FileSystem::CreateFileW
```

| Argument | Raw disk value | Reason |
|------|--------------|------|
| `lpFileName` | `\\.\PhysicalDriveN` (UTF-16, NUL-terminated) | Win32 device namespace |
| `dwDesiredAccess` | read: `GENERIC_READ` / write: `GENERIC_READ \| GENERIC_WRITE` | least privilege. No WRITE bit in the read PR |
| `dwShareMode` | `FILE_SHARE_READ \| FILE_SHARE_WRITE` | coexists with enumeration tools. But the volume lock is mandatory before writing (§4) |
| `lpSecurityAttributes` | `None` | |
| `dwCreationDisposition` | `OPEN_EXISTING` | devices aren't created |
| `dwFlagsAndAttributes` | `FILE_FLAG_NO_BUFFERING \| FILE_FLAG_WRITE_THROUGH` | §3 alignment/cache rules |
| `hTemplateFile` | `None` | |

The returned `HANDLE` **must be checked against `INVALID_HANDLE_VALUE`** → on failure, `GetLastError` is converted
into `ParqError::Platform`. Without admin rights, this is where `ERROR_ACCESS_DENIED(5)` happens.

### 2.2 Geometry / length queries (read-only, `DeviceIoControl`)

```
windows::Win32::System::IO::DeviceIoControl
```

| IOCTL | Returned struct | Value obtained |
|-------|-------------|---------|
| `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX` | `DISK_GEOMETRY_EX` | total bytes, `DISK_GEOMETRY.BytesPerSector` |
| `IOCTL_STORAGE_QUERY_PROPERTY` (`StorageAccessAlignmentProperty`) | `STORAGE_ACCESS_ALIGNMENT_DESCRIPTOR` | `BytesPerLogicalSector`, `BytesPerPhysicalSector` |
| `IOCTL_DISK_GET_PARTITION_INFO_EX` | `PARTITION_INFORMATION_EX` | partition start offset / length (for cross-checking) |

**The logical sector size (`BytesPerLogicalSector`) is the base unit for raw I/O alignment.** 512e disks are 512,
4Kn disks are 4096. VHDs are usually 512. V2 must support both (4Kn is included in the `v2-test-infrastructure.md`
matrix).

### 2.3 read / write — `ReadFile` / `WriteFile`

```
windows::Win32::Storage::FileSystem::{ReadFile, WriteFile}
```

- Buffer size, file offset and buffer address must **all be multiples of the logical sector** (§3, a
  `FILE_FLAG_NO_BUFFERING` requirement). Violations give `ERROR_INVALID_PARAMETER(87)`.
- Offset: seek with `OVERLAPPED.Offset` / `OffsetHigh` (64-bit). Using OVERLAPPED instead of
  `SetFilePointerEx` is clearer even for sync calls.
- Partial transfers are possible → always check the returned `bytesTransferred` and loop.

### 2.4 Cache flush: `FlushFileBuffers`

```
windows::Win32::Storage::FileSystem::FlushFileBuffers
```

`FILE_FLAG_WRITE_THROUGH` is already set, but at checkpoint boundaries an **explicit flush is called as well**
(defensive redundancy). The checkpoint fsync order is defined by `v2-checkpoint-format.md`.

---

## 3. Alignment / cache rules (violation = immediate failure)

Why `FILE_FLAG_NO_BUFFERING`: to bypass the OS page cache and control **"what was written really reached
the medium"**. The price is a triple alignment constraint.

1. **File offset** = `k × BytesPerLogicalSector`
2. **Bytes transferred** = `m × BytesPerLogicalSector`
3. **Buffer memory address** = aligned to the logical sector size (or page size)

Rules:
- V2 does **all I/O in sectors only**. Byte-level APIs are not exposed upwards.
- Buffers are obtained with page-aligned allocation (`VirtualAlloc` or an alignment-guaranteeing Rust allocation). An arbitrary `Vec<u8>` slice
  address is never passed as is.
- Default chunk size **1 MiB** (2048 for 512-byte sectors, 256 for 4Kn). Tied to the checkpoint interval (`checkpoint-format`).
- `FILE_FLAG_WRITE_THROUGH` + `FlushFileBuffers` at every checkpoint = "data before this point is guaranteed to have reached
  the medium". This guarantee is the premise of kill-test recovery.

---

## 4. Volume lock / dismount protocol

If the file system driver touches the same sectors while we raw-write to the disk, they get corrupted. So
**the target volume must always be locked + dismounted before writing**.

| FSCTL | Target handle | Meaning |
|-------|-----------|------|
| `FSCTL_LOCK_VOLUME` | H2 (`\\.\X:`) | only succeeds with no other handles. Exclusive on success |
| `FSCTL_DISMOUNT_VOLUME` | H2 | detaches the file system driver from the volume |
| `FSCTL_UNLOCK_VOLUME` | H2 | release after the operation (or automatically on handle close) |

Protocol (per write operation):
```
1. Open the target partition's volume handle H2 (\\.\X:)
2. FSCTL_LOCK_VOLUME  → on failure (other open handles), abort the whole operation and tell the user "volume in use"
3. FSCTL_DISMOUNT_VOLUME
4. --- PhysicalDrive raw writes are only allowed in this section ---
5. Regardless of success / failure, FSCTL_UNLOCK_VOLUME + close H2
```

- **A move relocates partition data, so not only the move target volume but every volume with an overlapping area
  must be locked** (usually just the move target). If even one volume fails to lock, everything stops.
- If the lock can't be taken, **it is never forced.** Force-dismount style flags are a charter non-goal (§2).
- Complements the V1 safety guard (`check_partition_destructive` = refuse mounted): V2 requires not only "no drive
  letter" but also a kernel-level lock.

---

## 5. `unsafe` isolation policy (charter §6)

Raw I/O is unavoidably `unsafe`. Rules:

- Every `unsafe` block has a `// SAFETY:` comment (what is safe and why).
- `#[deny(unsafe_op_in_unsafe_fn)]` is applied to the raw I/O modules.
- `unsafe` only in **thin FFI wrapper functions**. Each wrapper exports a safe signature:
  ```
  // Example signatures (not the implementation, Phase 2)
  fn open_physical_drive_readonly(number: u32) -> Result<RawDisk>;
  fn read_sectors(disk: &RawDisk, lba: u64, count: u32, buf: &mut AlignedBuf) -> Result<()>;
  fn geometry(disk: &RawDisk) -> Result<DiskGeometry>;      // logical/physical sector, total bytes
  ```
- Handles are wrapped in RAII wrappers (`RawDisk`, `VolumeLock`) so `Drop` guarantees `CloseHandle` / `UNLOCK`.
- The write function (`write_sectors`) is a separate PR (PR4), and wired so it is only reachable behind the
  `safety::v2_enabled()` gate.

---

## 6. Error mapping

| Win32 error | Situation | ParqError |
|-----------|------|-----------|
| `ERROR_ACCESS_DENIED(5)` | no admin rights / handle contention | `Platform("access denied. Administrator rights are required, or the disk is in use")` |
| `ERROR_INVALID_PARAMETER(87)` | alignment violation | `Platform` (dev bug: flawed alignment logic) |
| `ERROR_SHARING_VIOLATION(32)` | lock failure | `ValidationFailed("the volume is in use")` |
| `ERROR_WRITE_PROTECT(19)` | read-only medium | `ValidationFailed` |
| geometry IOCTL failure | unsupported device | `Platform` |

Whether to add a new variant to the existing `ParqError` (error.rs) is decided in PR review; for now, reusing
`Platform` / `ValidationFailed` is judged sufficient.

---

## 7. Read-only verification gate (PR3 completion criteria)

Before starting on the write code (PR4), the read foundation must pass the following:

- [x] Open via `\\.\PhysicalDriveN` and query geometry → 512 / 10 GiB, matching `Get-Disk`. *(2026-07-09, verified on real VM Disk#1. For 4Kn VHDs see below)*
- [x] Read an arbitrary LBA range → **SHA256 round-trip matches**: Rust (raw_read) and `hash-region.ps1` give the same `56ba9084…16ea53` on VM Disk#1 LBA0..2048. Signatures (LBA0 protective MBR, LBA1 "EFI PART") also in place. *(2026-07-09, PR3 gate passed. sha2 is a dev-dependency)*
- [ ] Confirm the alignment rules hold on both 4Kn and 512e VHDs (offset/length sector multiples). *(512e verified. 4Kn after building fixtures with vhd-matrix.ps1)*
- [x] No rights → a clean `ParqError` (access denied → `Platform`), no panic. *(2026-07-09, confirmed in a non-admin shell)*
- [x] Handle RAII: `CloseHandle`/`dealloc` in the `Drop` of `RawDisk`/`AlignedBuf`. *(code-verified. Leak-tool check is follow-up)*

Until these 5 pass, **no code that calls `WriteFile` is written.**

---

## 8. Open / follow-up discussion

- **Buffer allocation**: `VirtualAlloc` vs an alignment-guaranteeing Rust allocator. Decided in Phase 2 PR1.
- **Sync vs async I/O**: V2 starts with sync + a separate thread (progress callback). Fully async (OVERLAPPED
  events) only once the need is confirmed.
- **4Kn real-device testing**: most VHDs are 512. Whether 4Kn can be created with `Set-VHD -PhysicalSectorSizeBytes 4096`
  is settled in `v2-test-infrastructure.md`.

---

*Raw I/O is where Parq talks to the kernel directly. A single mistake here bricks the user's disk.
That's why the rules in this document are gates, not recommendations.*
