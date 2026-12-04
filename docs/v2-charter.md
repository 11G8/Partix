# Parq V2 Charter

> This document is the **charter** for entering V2. Before a single line of V2 code is written, all of its
> premises must be agreed on. After agreement, changes only by PR, approved by the author + 1 reviewer.

**Status**: Ratified (all open items in section 9 signed off, 2026-05-09)

**Written**: 2026-05-09

---

## 1. Background

V1 laid the groundwork for safe destructive operations with **system tool wrapping + the plan/execute split**:

- Limited to USB / SD / external disks
- Only uses the PowerShell `Storage` module (`New-Partition`, `Resize-Partition`, `Remove-Partition`, ...)
- Every operation goes through 4 stages (plan → validate → preview → execute) + a transaction log
- **Zero** raw disk handles / IOCTLs / direct file system metadata writes

V1's limitations are V2's motivation:

- **Can't move the start LBA**: the Windows APIs (`Resize-Partition`, `diskpart`) only move the end boundary
- **Blurry line between lossless and destructive**: V1's NTFS resize is lossless, but the line blurs as more file system types are added
- **No system disk operations**: the booted disk is always refused in V1

V2 solves some of these limitations with a **direct implementation instead of wrapping system tools**. This shift raises
the data safety risk a notch, so V2 demands **more conservative gating, more test infrastructure and stricter
recovery guarantees** than V1.

---

## 2. V2 scope

### In V2 (IN)

1. **Partition move**: the start LBA can change. Into any unallocated area on the disk.
2. **Raw disk I/O foundation**: `\\.\PhysicalDriveN` open / read / write, sector geometry.
3. **Move-based advanced resize**: composite operations like shrink-then-move, move-then-extend.
4. **Lossless FS resize extension candidates**: some safe cases of FAT32 / exFAT (decided after research).
5. **Kill-testable checkpoint format**: recovers on restart after a power cut mid-operation.

### Not in V2 either (NOT IN, V3 or later)

- **System (boot) disk operations**: V3. Requires a WinPE boot environment.
- **MBR ↔ GPT conversion**: V3.
- **Dynamic disks / Storage Spaces**: on hold.
- **Partition recovery**: a separate tool's territory.
- **Disk clone / image**: a separate tool's territory.

### Explicit non-goals

- "100% feature parity with EaseUS": deliberately not. The goal is a safe subset.
- "Every GUI operation runs instantly": big moves take minutes and should look like it.
- "force / skip-validation options": the V1 policy stays as is.

---

## 3. Absolute rules

### Inherited from V1

All absolute rules in CLAUDE.md still apply in V2: the 4-stage pattern, transaction log, system
disk protection, no `unwrap()` / `expect()`, no safety guard bypasses.

### Additional V2 rules

1. **Alpha gate**: V2 destructive features never run without the environment variable
   `PARQ_ENABLE_V2_DESTRUCTIVE=1`. Disabled in the UI too. Prevents accidental activation.
2. **Kill-test required**: every V2 destructive operation must pass a "force-kill the process at an arbitrary point,
   restart → verify data integrity" test before it can be merged to master.
3. **VHD-only tests enforced**: automated tests of V2 destructive code only run on VHDs. Real disks only
   through an explicit user trigger (CLI example, or the GUI after passing the alpha gate).
4. **Checkpoint format spec first**: move engine code can only be written after `docs/v2-checkpoint-format.md`
   is merged.
5. **Raw I/O in separate PRs**: `\\.\PhysicalDriveN` write code goes in a separate PR from the read code.
   The write PR comes after the read code is verified.
6. **Neighbouring partition integrity guaranteed**: during a move, not a single byte of any sector of a neighbouring
   partition may change (verified by hash comparison).
7. **Checksum round-trip**: confirm the SHA256 of the data area matches before and after the move. On mismatch, immediately alarm +
   attempt rollback + tell the user where the raw data is preserved.

---

## 4. Staged entry (Phase 0–4)

### Phase 0: charter / design (0 lines of code)

- [x] `docs/v2-charter.md` (this document)
- [x] `docs/v2-move-algorithm.md`: analysis of libparted/GParted forward / backward / split-copy,
      cases Parq will refuse, alignment / cluster boundary handling *(draft 2026-07-09, awaiting review)*
- [x] `docs/v2-checkpoint-format.md`: transaction log v2 schema, "in-progress region" notation,
      fsync order, recovery algorithm *(draft 2026-07-09, awaiting review)*
- [x] `docs/v2-raw-io.md`: Windows raw I/O inventory: `\\.\PhysicalDriveN`, `IOCTL_DISK_*`,
      `FSCTL_LOCK_VOLUME`, alignment, cache flush, MS docs / windows-rs API mapping
      *(draft 2026-07-09, awaiting review)*
- [x] `docs/v2-test-infrastructure.md`: VHD matrix (size × FS × state), kill-test harness
      design, integrity verification tools *(draft 2026-07-09, awaiting review)*

### Phase 1: test infrastructure (read-only / non-destructive code only)

- VHD matrix generation script (`scripts/vhd-matrix.ps1`)
- Kill-test harness (Rust harness binary, force-kills + restarts a child process)
- Disk region hash verification tool (`scripts/hash-region.ps1`)
- Extend the integration test framework: automate the VHD lifecycle

### Phase 2: raw I/O foundation (read-only first)

- `\\.\PhysicalDriveN` open / sector geometry query (read-only): PR1
- `FSCTL_LOCK_VOLUME` / `FSCTL_DISMOUNT_VOLUME` wrappers (through unlock): PR2
- Read-only sector reads + hashing: PR3
- **Only after all of that passes**, the write functions in a separate PR: PR4

### Phase 3: move engine (gated, VHD-only)

- Chunked sector copy function (fsync at each checkpoint): PR5
- Forward / backward copy decision logic: PR6
- Checkpoint recording / recovery logic: PR7
- Partition table update (update the start LBA after the move completes): PR8
- Pass the kill-test matrix: Phase 3 completion gate

### Phase 4: UI integration

- Enable drag positioning in the PartitionBar
- Progress / ETA display
- "Cancel" button (clean up partial state on abort)
- Only shown in the UI when the alpha gate is ON

---

## 5. Gating / environment variables

| Variable | Purpose | V1 | V2 |
|------|------|----|----|
| `PARQ_DEV_ALLOW_INTERNAL_DISKS` | bypass the bus-type allowlist | kept | kept |
| `PARQ_ENABLE_V2_DESTRUCTIVE` | enable V2 destructive features | — | **new** |

V2 destructive code paths are always refused when `safety::v2_enabled()` is `false` (no effect on V1 features).

---

## 6. Dependency policy

Per CLAUDE.md, new dependencies require user approval. For V2, the following two are pre-approved (2026-05-09):

- `windows-rs`: for IOCTL / FSCTL calls. Official Microsoft crate. **Approved**.
- `chrono`: human-readable ISO-8601 for the transaction log. **Approved** (put on hold in V1.x, bundled with V2).
- Any other new crate follows the existing policy: explicit approval per PR.

`unsafe` policy: V2 raw I/O unavoidably uses `unsafe` blocks. Every unsafe block:
- must have a `// SAFETY:` comment
- is isolated in a small function
- exports a safe wrapper function
- has `#[deny(unsafe_op_in_unsafe_fn)]` applied

---

## 7. Test policy

### Automated (CI / local cargo test)

- VHD only: never touches a real disk
- Single-threaded enforced (`--test-threads=1`)
- Kill-test matrix: forward-copy / backward-copy / cross-partition / kill mid-checkpoint
- Integrity: SHA256 before/after the move + SHA256 of neighbouring partitions unchanged

### Manual (user machine)

- Only with the alpha gate ON + VM Disk #1 (10GB blank NVMe)
- Real disks (USB / external) only after extensive beta testing
- Never run admin-rights destructive tests in CI

---

## 8. Relationship to CLAUDE.md

- The V1 absolute rules in CLAUDE.md stay as they are.
- The V1 scope table ("not in V1") is updated: next to "partition move", note *"added in V2 (this document)"*.
- The V2 absolute rules (section 3) are quoted in CLAUDE.md + linked to this document.
- Additional V2 items in the pre-work checklist:
  - "Is it V2 destructive? → passes the alpha gate? checkpoint spec merged? kill-test written?"

---

## 9. Decided policies (2026-05-09 sign-off)

- **Alpha gate environment variable name**: `PARQ_ENABLE_V2_DESTRUCTIVE`, final.
- **windows-rs dependency**: approved for V2 raw I/O.
- **chrono dependency**: approved for ISO-8601 in the transaction log (V1.x on-hold item bundled with V2).
- **Transaction log format migration**: V2 logs branch on a `log_format_version: 2` field. V1 logs
  (no `log_format_version`, or `1`) are shown read-only as they are: no migration / rewriting.
- **GPL-3.0 final**: removed the "planned" note in the README, changed to final.
- **Algorithm sources**: **libparted first + GParted as support**. KDE Partition Manager for cross-checking.
  Note: algorithms aren't copyrightable, so "analyze, then implement ourselves". No copy-pasting libparted code.
  This needs care separate from Parq's own license (GPL-3.0): all V2 code is written by us,
  and any borrowed external code states its source / license.

---

## 10. Next actions

Charter ratified. Next:
1. ~~Mark GPL-3.0 as final in README.md~~ (done).
2. ~~Add the V2 hook to CLAUDE.md~~ (done).
3. ~~Write the remaining 4 Phase 0 documents~~: **all 4 drafts written (2026-07-09).** Merge after review.

Phase 1 code only starts once all 4 design documents are merged. **Currently: 4 drafts awaiting review → Phase 1 can
start after review/commit.**

---

*With V2, users trust us with more dangerous operations. The cost of that trust is higher than in V1.*
