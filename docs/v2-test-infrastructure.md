# Parq V2: Test infrastructure

> Phase 0 design document (5/5). **0 lines of code.** Turns charter §3-2·§3-3·§7's "kill-test passes", "VHD-only
> automated tests" and "integrity verification" into actual harnesses/scripts/matrices. Once this document is merged,
> Phase 0 is complete → Phase 1 (test infrastructure code, non-destructive) can start.

**Status**: Draft, awaiting review
**Written**: 2026-07-09
**Prerequisites**: `v2-charter.md`, `v2-raw-io.md`, `v2-checkpoint-format.md`, `v2-move-algorithm.md`

---

## 0. Principles (re-check of charter §7)

- **Automated tests only run on VHDs.** Real physical disks are never touched. (The existing `create-test-vhd.ps1`
  already has a guard refusing physical drive paths; V2 keeps that spirit.)
- **Single-threaded enforced** (`--test-threads=1`). Integration tests share disk state.
- **Never run admin-rights destructive tests in CI.** Kill-tests/move tests only run on a local developer
  machine (administrator PowerShell) or a self-hosted runner.
- Manual real-device tests only on **VM Disk #1 (10GB blank NVMe)** with `PARQ_ENABLE_V2_DESTRUCTIVE=1` +
  `PARQ_DEV_ALLOW_INTERNAL_DISKS=1`. (A target that already exists per the user's environment notes.)

---

## 1. VHD matrix (`scripts/vhd-matrix.ps1`, Phase 1)

Extends the existing `create-test-vhd.ps1` (a single 10GB GPT + FAT32/exFAT/NTFS scenario) into a **matrix**.
It must cover every branch of the move algorithm (overlap/direction/alignment/sector size/partition style).

| Axis | Values | Reference |
|----|----|-----------|
| Logical sector | 512e, 4Kn (`New-VHD -LogicalSectorSizeBytes 4096`) | raw-io §2.2, move §4 |
| Partition style | MBR, GPT | move §6 |
| Move direction | left (dst<src), right (dst>src) | move §2 |
| Overlap | non-overlap, overlap | move §2·§3 |
| FS | NTFS, FAT32, exFAT | (a move is a raw copy so FS doesn't matter, but used for mount re-checks) |
| Size | small (64 MiB, fast iteration), medium (1 GiB, realistic) | speed vs. realism |

- Rather than every combination of the matrix, it generates a **covering set** (each value appears at least once + risky
  combinations forced in). E.g. `4Kn × GPT × right × overlap` is always included (the trickiest).
- Each VHD is filled with **known pattern data** (e.g. the LBA number written in each sector) to make integrity comparisons easy.
- After creation the script **outputs the start LBA/length/SHA256 of each partition and unallocated area as a JSON manifest**
  → the kill-test harness uses this manifest as its reference values.

```
# Concept (implemented in Phase 1)
.\scripts\vhd-matrix.ps1 -OutDir .\test-vhds\ -Cases covering
#  → test-vhds/case-01-512e-gpt-right-overlap.vhdx + case-01.manifest.json ...
```

---

## 2. Region hash tool (`scripts/hash-region.ps1` + Rust, Phase 1)

Charter §7 integrity = "SHA256 before/after the move + neighbouring partitions unchanged". Two implementations must produce
**the same value** (cross-checking):

- **PowerShell** `hash-region.ps1 -DiskNumber N -StartLba L -LengthSectors C`: the independent reference (oracle).
  Raw reads open `\\.\PhysicalDriveN` directly with .NET `FileStream`.
- **Rust** with the same function: built on the `v2-raw-io.md` read foundation (PR3). This is the path the actual product
  code uses.

PR3 gate (raw-io §7): the two tools must give **matching SHA256** on arbitrary regions before work on the write code may start.

---

## 3. Kill-test harness (Rust binary, Phase 1)

The core of charter §3-2. Structure: **parent (harness) + child (move process)**.

```
harness (test-only binary, targets a VHD):
  1. load a vhd-matrix case + get the manifest reference values
  2. spawn the child process: run the move (PARQ_ENABLE_V2_DESTRUCTIVE=1, target VHD)
  3. when the kill trigger is reached, force-kill the child SIGKILL-style (TerminateProcess)
  4. restart the child → run the checkpoint recovery path (v2-checkpoint-format §4)
  5. judge the final state against the manifest:
        (a) move succeeded + src_sha256==verified_sha256 + neighbours unchanged, or
        (b) fully restored (src intact + neighbours unchanged)
     It must be one of the two to PASS. "Intermediate corruption" is a FAIL.
```

### Kill trigger points (`v2-checkpoint-format.md §6` matrix)

A **test-only kill-point hook** is planted in the move process (compiled out of product builds, `#[cfg(feature =
"kill-test")]`). Triggers:

- right after a `copying` chunk boundary (after recording the cursor)
- in the middle of a `copying` chunk (before the data flush)
- **after the data flush / before recording the cursor** (between 3↔4 of the §3 order: the key to verifying idempotent rewrites)
- right after entering MBR `table_update` / right after the table sector write+flush
- GPT: after the backup update / before the primary update (move §6)

Each trigger × VHD case (overlap/direction/sector/style) = the kill-test matrix. **All must PASS to clear the Phase 3
completion gate.**

### Determinism

- Kill-points are given by a **deterministic counter** like "kill at the Nth chunk" (not random timing) → failures
  are reproducible. Random fuzzing comes as a bonus after the deterministic matrix passes.

---

## 4. Integration test framework extension (Phase 1)

Extends the existing `tests/integration/` (currently a scaffold) with VHD lifecycle automation:

- **setup/teardown**: per case, VHD attach → test → detach + delete the file. The `mount-test-vhd.ps1`
  logic is called from (or ported to) the Rust test harness.
- **Isolation**: with `PARQ_TRANSACTIONS_DIR` (already supported by the existing transaction module) each test uses its own log
  directory → no log collisions.
- **Respecting the gate**: for move tests, the test harness sets `PARQ_ENABLE_V2_DESTRUCTIVE=1`. Tests of the gate
  itself (is it refused when unset?) are included too.
- `--test-threads=1` enforced (charter §7). No parallelism since VHD state is shared.

---

## 5. CI policy

| Job | Environment | Runs | destructive |
|----|------|------|-------------|
| Unit tests (`cargo test --lib`) | GitHub-hosted | every PR | ✗ (pure functions) |
| clippy / fmt | GitHub-hosted | every PR | ✗ |
| VHD integration + kill-test | **self-hosted (admin, Windows)** or local gate | Phase 1+ | ✓ VHD-only |

- GitHub-hosted runners have admin/Hyper-V VHD attach limitations → destructive jobs use a self-hosted runner or the
  "label after passing locally" approach. Consistent with charter §7 "never run admin destructive tests in CI".
- Minimum bar: no Phase 3 code is merged without **kill-test matrix PASS evidence attached to the PR** (log + manifest
  diff).

---

## 6. Phase 1 deliverables checklist (can start once this document is merged)

- [x] `scripts/vhd-matrix.ps1`: covering-set VHDs + manifest generation (§1) *(2026-07-09, syntax check passed. Not yet run for real; needs admin+Hyper-V)*
- [x] `scripts/hash-region.ps1`: PowerShell oracle hash (§2) *(2026-07-09, read-only, syntax check passed)*
- [x] Kill-test harness Rust binary (§3): `examples/kill_test.rs`. Self-checks with a mock move (chunk copy of a regular file
      +checkpoint): 5 scenarios (no-kill / kill@{0,7,15} × before_cursor·after_cursor)
      all PASS restart→recover→byte-exact. *(2026-07-09. Hooking up the real move is Phase 3.)*
- [x] Real VHD kill-test harness: `scripts/actual-vhd-kill-test.ps1`. Without the Hyper-V module, it uses `diskpart` to
      create, verify and detach a 64 MiB file-backed VHD, and checks MBR/GPT partitions for non-overlap / last chunk boundary /
      overlap-left (forward) / overlap-right (backward), a small overlap in both directions after flush but before checkpoint,
      and force-kill → resume → table update right before the table write / right after write+flush. On GPT it additionally
      checks right after the backup write and right after the primary entries write. 8 MBR and 10 GPT kill/resumes, plus
      refusing any write to the LBA 0 reserved area, all PASS with an independent PowerShell SHA256 + Windows re-enumeration.
      *(2026-09-16, VMware VM.)*
- [x] Integration test VHD lifecycle automation (§4): the real VHD harness above automates the whole
      create→attach→verify target→test→finally detach process. Currently 512-byte sectors + MBR/GPT.
- [ ] CI job definitions (§5), including docs for setting up a self-hosted runner

**Everything is non-destructive/read-only or VHD-only, so it follows the charter §4 Phase 1 rule ("read-only /
non-destructive code only").** Raw writes still come after Phase 2 PR4.

---

## 7. Open / follow-up

- **Whether 4Kn VHDs can be created**: measure at the start of Phase 1 whether `New-VHD -LogicalSectorSizeBytes 4096 -PhysicalSectorSizeBytes 4096`
  works in this VM environment. If not, 4Kn is downgraded to manual real-device testing.
- **Whether there is a self-hosted runner**: if not, run a manual gate of "pass locally + attach evidence". Needs a decision.
- **Reusing the mock vs. real move harness**: build the kill-test harness as a mock in Phase 1 and design the interface so it
  plugs straight into the real move in Phase 3. Settled in the Phase 1 PR.

---

*Test infrastructure is "the reason we believe we're safe". Without the kill-test, "it's fine if the power cuts" is just
wishful thinking. This harness proves (or disproves) that hope.*
