# Parq V2: Checkpoint format & recovery

> Phase 0 design document (3/5). **0 lines of code.** Turns the "kill-test passes", "checkpoint spec first" and
> "checksum round-trip" requirements pinned down in charter §3-2·§3-4·§3-7·§9 into an actual file schema and recovery algorithm.

**Status**: Draft, awaiting review
**Written**: 2026-07-09
**Prerequisites**: `v2-charter.md`, `v2-raw-io.md`
**Gate**: charter §3-4: **move engine code can only be written after this document is merged.**

---

## 0. Problem statement

A partition move is a **minutes-long operation** that copies several GB sector by sector. If the power is cut or
the process dies midway, the disk is left in an intermediate state where "part source + part target" coexist. What we need:

1. **How far the copy got** must be recorded on the medium (checkpoint).
2. On restart, that record must let us **safely continue / safely revert / at least tell the user
   where the original data is**.
3. Whenever it dies, **committed data must not be corrupted** (crash-consistency).

The V1 transaction log (`transaction/mod.rs`) was an audit log of "what operation was done", not meant for recovery.
V2 extends it into a **recoverable checkpoint log**.

---

## 1. Relationship to the V1 log (charter §9)

The current `TransactionLog` (transaction/mod.rs) has **no** `log_format_version` field. Charter §9 decision:

- V2 logs: **add** a `log_format_version: 2` field.
- V1 logs: field missing or `1` → **shown read-only as they are. No migration/rewriting.**

Implementation approach:
```
// Extended TransactionLog (conceptual schema, implemented in Phase 3)
{
  "log_format_version": 2,          // new. Treated as V1 if missing
  "id": "...", "operation": "move_partition",
  "started_at_unix_nanos": ..., "disk_id": "...", ...   // V1 fields unchanged
  "steps": [ ... ],                 // V1 Step unchanged (kept for auditing)
  "checkpoint": { ... }             // new. §2. Only present for moves
}
```

- `list_logs()` (transaction/mod.rs) already skips corrupted files and parses read-only; V2 fields are
  added with `#[serde(default)]` so they **don't break V1 log parsing.**
- The other way round: if a V1 binary reads a V2 log, serde ignores unknown fields → at least the audit info is visible.

---

## 2. Checkpoint schema

A move copies the source region `[src_lba, src_lba+len)` to the target region `[dst_lba, dst_lba+len)` chunk by chunk.
The checkpoint records "how far that copy has been committed to the medium".

```
checkpoint = {
  "checkpoint_version": 1,

  // Move geometry (recorded when the plan is finalized, immutable afterwards)
  "geometry": {
    "disk_id": "…",                  // stable identifier (re-checked per raw-io §1)
    "logical_sector_bytes": 512,     // raw-io §2.2
    "src_lba": 2048,                 // source start (logical sectors)
    "dst_lba": 411648,               // target start
    "length_sectors": 409600,        // move length
    "direction": "forward",          // "forward" | "backward" (move-algorithm §3)
    "chunk_sectors": 2048            // chunk size (raw-io §3, 1 MiB @ 512)
  },

  // Progress cursor (updated per chunk)
  "progress": {
    "chunks_total": 200,
    "chunks_done": 137,              // this many are committed to the medium (= fsync done)
    "next_chunk_index": 137,         // resume point
    "phase": "copying"               // "planning"|"locked"|"copying"|"verifying"|"verified"|"table_update"|"done"|"done_boot_metadata"|"aborting"
  },

  // Integrity (charter §3-7)
  "integrity": {
    "src_sha256": "…",               // hash of the whole source data area before the move (computed at plan time)
    "adjacent_hashes": [             // unchanged-check for neighbouring/non-target partitions (charter §3-6)
      { "partition_id": "…", "range_sectors": [0, 2048], "sha256": "…" }
    ],
    "verified_sha256": null          // recomputed on the target after the move. Must match src for success
  }
}
```

### Field rules

- **`geometry` is immutable after planning.** Which chunk goes where is deterministic, so with just the cursor
  the resume position is uniquely determined.
- **`chunks_done` = number committed to the medium.** A count of "fsync done", not "write started". (§3 write order)
- **Overlap handling**: if the src/dst regions overlap, direction decides forward/backward.
  `move-algorithm.md §3` decides the direction; here we only record the chunk index→LBA mapping for that direction.

---

## 3. Write order & fsync protocol (the core of crash-consistency)

**Invariant: whenever it dies, the target data up to the point `chunks_done` points to is
committed to the medium and not corrupted.** The per-chunk order that guarantees this:

```
for chunk i in [next_chunk_index .. chunks_total):
  1. read the chunk from src  (raw-io §2.3, NO_BUFFERING)
  2. write the chunk to dst   (WRITE_THROUGH)
  3. FlushFileBuffers(disk)          ← data confirmed to have reached the medium (raw-io §3)
  4. checkpoint.progress.chunks_done = i+1
     checkpoint.progress.next_chunk_index = i+1
  5. log file write + fsync (reuses the tmp→rename→sync_all pattern of the existing write_to_disk)
```

**Order is everything:**
- 3 (data flush) comes **before** 4·5 (metadata record). If the cursor got ahead of the data, resuming would leave chunks
  "recorded as written but never actually written", breaking integrity. Data ahead of the cursor is safe
  (on resume that chunk is just written once more, idempotent).
- 5 reuses V1 `write_to_disk()`'s **atomic replace (tmp→rename) + sync_all** as is: the log file
  itself is never half-written.
- **The log and the data must be on different disks.** The log is in `%LOCALAPPDATA%` (system disk), the move
  target is external/VM Disk#1. On the same disk, the move could overwrite the log. → Enforced as a recovery precondition.

### The data safety problem with forward copy

If src/dst overlap and dst > src (forward), copying from the front **can overwrite src areas not yet read with
already-written dst.** This overlap/direction rule is decided by `move-algorithm.md §3`; the checkpoint
trusts that decision and only proceeds in that direction. (Backward copy goes from the back → the opposite is safe.)

---

## 4. Recovery algorithm (on restart)

On restart, `list_logs()` finds logs with `result == None`, `log_format_version == 2` and a `checkpoint`.
Recovery by `phase`:

| `phase` | What dying at this point means | Recovery action |
|---------|----------------|-----------|
| `planning` | nothing written yet | finalize the log as `aborted_before_write`. Disk unchanged. Safe. |
| `locked` | only the lock taken, before copying | same: finalize as unchanged. The lock is released when the process dies. |
| `copying` | copying chunks | **resume or rollback** (§4.1) |
| `verifying` | copy done, verifying the target SHA256 | recompute the target SHA256 and resume verification. |
| `verified` | data and neighbouring areas verified | for a partition move, proceed to `table_update`. For a raw region move, complete. |
| `table_update` | data copy done, updating the partition table | §4.2 |
| `done` | data move and partition table update complete | a regular move finalizes the log. WinPE system move: §4.3. |
| `done_boot_metadata` | verified through the WinPE NTFS boot metadata | only finalize the log as `committed`. |
| `aborting` | was already rolling back | resume the rollback. |

### 4.1 Recovering the `copying` phase

Premise: everything up to `chunks_done` is committed on dst. In a non-overlapping move the whole src is intact, but in an
overlapping move the physical src range on the already-copied side may have been overwritten, so src alone can't be used to roll back.

- **Resume**: keep copying from `next_chunk_index`. The default strategy. Idempotent (rewriting already-written chunks is harmless).
- **Abort**: if the resume check fails, further writes and the partition table update are forbidden. An automatic rollback
  that simply moves a partial overlapping move back to the src position is not supported.

Before resuming, the original snapshot is rebuilt by reading completed chunks from dst and incomplete chunks from src
in physical order. Copying only continues if this SHA-256 exactly equals `src_sha256`. So a checkpoint whose content
changed because Windows was booted or the source volume was mounted after a partial move is refused before the next write.

### 4.2 Recovering the `table_update` phase

The most dangerous window. The data has been fully copied to dst and passed verification, but it died while changing
the partition table entry from src→dst. Partition table writes are designed as an **atomic single-sector update** (one
table sector is prepared whole and written+flushed once). So:

- If the table sector is in the **old (src) state** → re-check the verified dst, then rewrite the table to dst.
  In an overlapping move there's no guarantee src is a complete original, so a rollback that keeps src is forbidden.
- If the table sector is in the **new (dst) state** → the move succeeded. Only finalize the log.
- The table sector **half-written**? → The design goal is to rule out "half" entirely with NO_BUFFERING + single sector + flush.
  Defensively anyway: at plan time the original table sector is backed up in the log (`table_backup` field, base64)
  and restored after its validity is checked by recomputation.

> Conclusion: **always pass integrity verification (§5)** between the data copy (§4.1) and the table update (§4.2).
> An overlapping move only protects data not yet read in the copy direction. It does not preserve a full copy of the original.
> So the checkpoint's rebuilt-SHA check and promoting the verified dst are the core recovery guarantees.

### 4.3 Recovering the WinPE NTFS boot metadata phase

After the table update completes, a WinPE system volume move changes the hidden-sectors value of the NTFS primary/backup
boot sectors to the new start LBA. If the `done` checkpoint and the GPT point to the new start position but the offline state
is still `moving`, it switches to the `patching_ntfs_boot` phase without repeating the data copy.

Before writing, it re-verifies the checkpoint's plan, chunk geometry, `chunks_done == chunks_total`, the source SHA-256, and that
the checkpoint disk differs from the target. The drive letter's single extent must also exactly match the target disk, the new
start LBA and the partition length. Both boot sectors are written through a locked, dismounted volume handle, flushed, then
verified by reading back the whole sector. If it stops with only one of the two sectors written, it can be re-run as an
idempotent patch that accepts both old/new hidden-sectors values. When complete, the phase is recorded as `done_boot_metadata`.

---

## 5. Integrity verification (charter §3-6, §3-7)

**All** of these must pass before a move is considered successful:

1. **Round-trip**: `verified_sha256` (recomputed over the dst data area) == `src_sha256`. On mismatch → stop immediately and
   don't promote dst to the official location. For overlaps, state explicitly that src is not a complete rollback copy either.
2. **Neighbours unchanged**: recompute each partition/range in `adjacent_hashes` → must **exactly match** the plan-time values.
   Even 1 byte different is a failure (charter §3-6). It means the move stepped on a neighbour = serious bug.
3. Only proceed to the §4.2 table update after verification passes.

The hash tools/strategy are defined by `v2-test-infrastructure.md` (shared with the kill-test harness).

---

## 6. Kill-test coverage (charter §3-2)

How this format passes the kill-test:

- The harness **SIGKILLs the process at arbitrary chunk boundaries and non-boundaries** → restart → §4 recovery → §5 integrity.
- Verification matrix (run by `v2-test-infrastructure.md`):
  - kill during `copying` × {forward, backward} × {overlap, non-overlap}
  - kill **between** 3 and 4 of the §3 order (after data flush / before recording the cursor) → check chunk rewrite is idempotent on resume
- kill during `table_update` → each of the §4.2 three table states
- The implemented MBR path force-kills right before the table write and right after the single-sector write+flush, and verifies resume
- **Pass criterion**: in every scenario above, the final state is either (a) a complete successful move + integrity passed, or (b) a complete
  restore (src intact). **Zero "intermediate corruption" cases to merge.**

---

## 7. Open / follow-up

- **Table backup field size**: MBR is 1 sector, GPT is header+entry array → bloated log. Whether GPT backs up only the relevant
  sectors is decided in Phase 3.
- **Exposing the resume vs rollback default in the UI**: in the spirit of charter §2 "no force", automatic resume is the default. But
  if `integrity.src_sha256` fails, no automatic progress: explicit user choice. UI wording in Phase 4.
- **Hash algorithm**: SHA256 is final (charter wording). If large-volume performance becomes a problem, consider a per-chunk hash tree
  (follow-up, with format `checkpoint_version` 2).

---

*The checkpoint is the only contract between "the moment the power is cut" and the user's data. If this schema lies
(says it wrote when it didn't), recovery erases data. That's why the §3 order is non-negotiable.*
