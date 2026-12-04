# Parq V2: Partition move algorithm

> Phase 0 design document (4/5). **0 lines of code.** Analyzes the move strategies of libparted / GParted and states
> **which cases Parq performs and which it refuses**. As decided in charter §9, the algorithm is analyzed with **libparted first +
> GParted as support + KDE Partition Manager for cross-checking**, but the code is written by us
> (no copy-pasting).

**Status**: Draft, awaiting review
**Written**: 2026-07-09
**Prerequisites**: `v2-charter.md`, `v2-raw-io.md`, `v2-checkpoint-format.md`
**References**: [GParted](https://gitlab.gnome.org/GNOME/gparted), [libparted](https://www.gnu.org/software/parted/), [KDE Partition Manager](https://github.com/KDE/partitionmanager)

---

## 0. How a "move" differs from the V1 resize

The V1 resize (`partition/mod.rs::execute_resize_partition`) wraps Windows `Resize-Partition` and
only moves the **end boundary**: the start LBA stays the same. So the file system relocates its own data
(lossless, we don't touch any sectors).

**A move changes the start LBA.** Windows has no API that supports this. So we **copy the whole file system byte-exact**
(used/unused regardless, the entire raw partition image) to the new position ourselves, and update the partition table's
start LBA entry. The file system internals don't care about the start position (most use partition-relative rather
than LBA-relative addresses), so as long as the copy is exact, it mounts as is.

> **Scope limit**: a V2 move moves the partition's **entire raw sectors as they are**. Optimizations that "understand" the file
> system to move only used blocks (some FS-aware copies in GParted) are **not done.** A full copy may be slow, but
> safety comes first (charter §2 non-goal: not "instant", minutes is normal).

---

## 1. Summary of the libparted / GParted strategies (analysis)

The analysis shows the core of a move is **whether the source and target regions overlap, and the direction**.

- **libparted `ped_disk_*` + `ped_file_system_*`**: when resizing/copying a file system, runs a source→target
  block copy loop and picks the direction when they overlap, to avoid overwriting itself.
- **GParted `copy_filesystem` / `maximize_filesystem`**: grabs a block buffer (a few MiB) and runs a read/write loop.
  Reports progress. Picks forward/backward for overlapping moves.
- **Common principle** (adopted by Parq): for an overlapping move
  - `dst > src` (moving back, to the right): **backward copy** (copy from the last chunk).
  - `dst < src` (moving forward, to the left): **forward copy** (copy from the first chunk).
  - No overlap: direction doesn't matter, always forward (simpler implementation).

This direction rule decides the checkpoint's `direction` field (`v2-checkpoint-format.md §2`).

---

## 2. Overlap and direction: why this is everything for safety

Regions `src=[s, s+L)`, `dst=[d, d+L)`, chunk size `c`. If they overlap, writing one side can destroy data on the other
side that hasn't been read yet.

```
Case A: dst < src (moving left), overlapping
   src:        [========]
   dst:    [========]
   → forward (front→back): when chunk 0 is written to the front of dst, that area is behind src's "already read" front part,
     so it doesn't touch the not-yet-read back part of src. Safe.

Case B: dst > src (moving right), overlapping
   src:    [========]
   dst:        [========]
   → backward (back→front): writing the last chunk to the back of dst doesn't touch src's not-yet-read front part.
     With forward, writing the front of dst would overwrite the back of src (still to be read) and destroy it. Hence backward.
```

**Rule (final for Parq):**
```
if overlap(src, dst):
    direction = (dst > src) ? backward : forward
else:
    direction = forward
```

If this rule is kept, **the not-yet-read part of the source is always intact, even mid-move** →
the basis for the "resume-safe" property in `v2-checkpoint-format.md §4.1`.

---

## 3. resume-safe vs rollback-only classification

Whether checkpoint recovery (§4.1) may resume automatically depends on overlap:

| Case | Source damaged? | Recovery policy |
|--------|----------------|-----------|
| **non-overlap** | src never changes during the move | **resume-safe**. src is intact whenever it dies → both resume and rollback are safe |
| **overlap, correct direction** | src areas matching already copied/committed front (or back) chunks may have been overwritten by overlapping dst | **conditional resume**. Up to `chunks_done` is safely committed on dst. Resume starts at `next_chunk_index` → only reads the unread part of src (still intact, §2). Safe |
| **overlap, wrong direction (bug)** | unread src may be destroyed | must never happen. If it does: rollback-only + tell the user where the raw data is preserved |

**Core guarantee**: the §2 direction rule + `chunks_done` = media-committed cursor ⇒ even with overlap, "the src area that must be
read on resume is always undamaged". So an overlapping move is also **conditionally resume-safe**. Before resuming, the original
snapshot SHA is rebuilt by reading completed chunks from dst and incomplete chunks from src. If the rebuilt hash differs, there was
an external write or a hardware error, so it stops before any further write.

> **Prefer** non-overlapping moves: at plan time, pick a non-overlapping destination when possible (if there is enough
> unallocated space in between). Overlap is safe, but recovery reasoning is complex → avoid it when you can.

---

## 4. Alignment / cluster boundary handling

A move is a **full raw copy of the partition**, so file system cluster boundaries (internally) don't need attention:
if the src/dst partitions are the same size and the content is byte-identical, the FS stays valid as is. However:

1. **Partition start alignment**: dst_lba is aligned to a **1 MiB (2048 sectors @512) boundary**. The Windows/modern disk
   standard. An unaligned start hurts performance + makes some tools warn. The plan enforces dst_lba alignment.
2. **Sector alignment**: all I/O is in multiples of the logical sector (`v2-raw-io.md §3`). L (length) is the partition's sector count as is.
3. **4Kn vs 512e**: only the number of sectors per chunk changes with the logical sector size (stays 1 MiB). The algorithm is unchanged.
4. **Partition table recomputation**: after a move only the start LBA changes; the length stays. Requires MBR CHS/LBA fields, GPT
   `FirstLBA`/`LastLBA` + **CRC32 recomputation + backup GPT header sync** → GPT needs separate care, §6.

---

## 5. Cases Parq **refuses** (plan stage fails)

For safety, the move plan itself is refused for the following:

- **System/boot disks and partitions**: charter §2, inherits the V1 safety guards as is. V2 also forbids the system disk
  (that's V3).
- **Volumes that fail to mount/lock**: refused if the `v2-raw-io.md §4` lock can't be taken.
- **Target region overlaps another partition**: a request to move somewhere that isn't unallocated space → refused.
- **Target region past the end of the disk**: `dst_lba + L > disk_sectors` → refused.
- **Unknown logical sector size / geometry query failure**: safety can't be judged → refused.
- **Unsupported partition style**: RAW, dynamic disks → refused (charter).
- **`PARQ_ENABLE_V2_DESTRUCTIVE` not set**: charter §3-1 alpha gate. The plan can be computed but
  execute is refused. (Whether the read-only plan is allowed as a preview outside the gate is open, §7.)
- **Log and move target on the same disk**: violates the `v2-checkpoint-format.md §3` recovery precondition → refused.

All refusals are `ParqError::ValidationFailed` / `SystemPartitionProtected` (reusing existing types).

---

## 6. GPT special care

MBR only needs one partition entry (start LBA + length) updated, but GPT needs:

- Entry arrays updated in **both** the **Primary GPT** (LBA1) and the **Backup GPT** (end of disk).
- Entry array CRC32 and header CRC32 **recomputed**.
- Consistency of the fields where the two headers point to each other.

→ Updating the partition table for a move needs much more care with GPT than MBR. The "atomic single-sector update" of
`v2-checkpoint-format.md §4.2` becomes **multi-step** with GPT since it spans several sectors. Policy:

1. After the data copy and verification complete, update the backup GPT first → flush.
2. Update the primary GPT → flush.
3. Split each step into its own checkpoint `phase` (`table_update_backup`/`table_update_primary`) to make recovery points clear.
4. If it dies midway: if primary is old, everything still points to src → rollback/resume is safe. If primary is new, success.

> The implementation uses the backup GPT → primary GPT order with a checkpoint for each step, and is verified with a recovery
> matrix of forced kills on real VHDs.

---

## 7. Open / follow-up

- **Where the gate sits for plan previews**: whether to allow the (read-only) plan outside the alpha gate to give a UI preview,
  or only compute it inside the gate. UX vs. conservatism. Decided in Phase 4.
- **Whether to add FS-aware optimization**: only used blocks instead of a full raw copy. Big performance gain, but the risk of FS parsing
  skyrockets. **Outside V2 scope.** Needs a separate charter after V2.x.
- **Move + resize composites** (shrink-then-move etc., charter §2 IN-3): chain the atomic operations (resize = V1-verified,
  move = V2) as **sequential transactions**, each step recovering independently on failure midway. Details in a separate design note
  after the standalone move passes the kill-test.
- **Progress/ETA model**: linear estimate based on `chunks_done/chunks_total`. Phase 4 UI.

---

## 8. Implementation order (re-check of charter §4 Phase 3)

```
PR5: chunked sector copy (fsync at each checkpoint)      ← v2-raw-io §3 + checkpoint §3
PR6: forward/backward direction decision logic (§2)    ← this document §2·§3
PR7: checkpoint record/recovery (checkpoint §4)        ← all of v2-checkpoint-format
PR8a: MBR partition table update (§4·§6)
PR8b: GPT partition table update (§6)
Phase3 gate: pass the whole kill-test matrix (v2-test-infrastructure)
```

Each PR is behind VHD-only automated tests (charter §3-3) + the `PARQ_ENABLE_V2_DESTRUCTIVE` gate.

---

*A move "picks up the user's data whole and puts it down somewhere else". Get just one of overlap, direction or alignment
wrong and the data is gone. That's why the §2 direction rule is the heart of this document: every other safeguard is
just redundancy on top of it.*
