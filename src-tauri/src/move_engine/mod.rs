//! V2 partition move engine (Phase 3). **Destructive.**
//!
//! Implements `docs/v2-move-algorithm.md` (direction/overlap) + `docs/v2-checkpoint-format.md` (write order/recovery).
//! Copies the src region to the dst region in raw chunks, supports interrupt-and-resume via a checkpoint,
//! and verifies a SHA256 round-trip after the move (charter §3-7).
//!
//! Safety: `raw_io::write::open_writable` enforces the alpha gate (`PARQ_ENABLE_V2_DESTRUCTIVE`) + the disk
//! guard (system disk blocked). Automated tests only run on VHDs (charter §3-3).
//!
//! ⚠ Current scope: **region move + checkpoint + round-trip**. Updating the partition table and verifying
//! that neighbouring partitions are unchanged (charter §3-6) is the next layer on top (separate work). So this
//! engine alone is not yet a "complete partition move"; it is the core data-move primitive.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, instrument, warn};

use crate::raw_io::volume::VolumeLock;
use crate::raw_io::write::{open_writable, WritableDisk};
use crate::{disk, safety, ParqError, Result};

mod ntfs_boot;
mod partition_table;

/// Chunk size (bytes). 1 MiB. Rounded down to a multiple of the sector size.
const CHUNK_BYTES: u64 = 1024 * 1024;
const PARTITION_DATA_START_BYTES: u64 = 1024 * 1024;

/// Copy direction (docs/v2-move-algorithm.md §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// From the first chunk (default when not overlapping, or overlapping with dst < src).
    Forward,
    /// From the last chunk (overlapping with dst > src, to avoid overwriting data not yet copied).
    Backward,
}

/// Whether two regions of the same length overlap.
#[must_use]
fn ranges_overlap(a_lba: u64, b_lba: u64, len: u64) -> bool {
    let a_end = a_lba.saturating_add(len);
    let b_end = b_lba.saturating_add(len);
    a_lba < b_end && b_lba < a_end
}

/// Direction choice (move-algorithm §2): overlapping and dst>src → backward, otherwise forward.
#[must_use]
fn decide_direction(src_lba: u64, dst_lba: u64, len: u64) -> Direction {
    if ranges_overlap(src_lba, dst_lba, len) && dst_lba > src_lba {
        Direction::Backward
    } else {
        Direction::Forward
    }
}

fn choose_chunk_sectors(plan: &MovePlan, base_chunk_sectors: u64) -> u64 {
    if ranges_overlap(plan.src_lba, plan.dst_lba, plan.length_sectors) {
        base_chunk_sectors.min(plan.src_lba.abs_diff(plan.dst_lba).max(1))
    } else {
        base_chunk_sectors
    }
}

fn minimum_partition_start_lba(sector_bytes: u64) -> u64 {
    PARTITION_DATA_START_BYTES.div_ceil(sector_bytes.max(1))
}

fn checkpoint_drive_letter(path: &Path) -> Result<char> {
    let value = path.to_string_lossy();
    let bytes = value.as_bytes();
    if bytes.len() < 3
        || bytes[1] != b':'
        || !bytes[0].is_ascii_alphabetic()
        || !matches!(bytes[2], b'\\' | b'/')
    {
        return Err(ParqError::ValidationFailed(format!(
            "checkpoint path must be an absolute drive path: {}",
            path.display()
        )));
    }
    Ok((bytes[0] as char).to_ascii_uppercase())
}

fn ensure_checkpoint_on_other_disk(path: &Path, target_disk_number: u32) -> Result<()> {
    let letter = checkpoint_drive_letter(path)?;
    let extent = crate::raw_io::volume::query_volume_extent(&letter.to_string())?;
    if extent.disk_number == target_disk_number {
        return Err(ParqError::ValidationFailed(
            "checkpoint volume must be on a different physical disk from the move target".into(),
        ));
    }
    Ok(())
}

/// Progress index `i` (0-based, in direction order) → (sector offset from the region start, sectors in this chunk).
/// Forward picks physical chunks from the front, backward from the back. The remainder chunk is the last physical chunk.
fn chunk_at(
    i: u64,
    chunks_total: u64,
    length_sectors: u64,
    chunk_sectors: u64,
    dir: Direction,
) -> (u64, u64) {
    let phys = match dir {
        Direction::Forward => i,
        Direction::Backward => chunks_total - 1 - i,
    };
    let offset = phys * chunk_sectors;
    let size = (length_sectors - offset).min(chunk_sectors);
    (offset, size)
}

fn physical_chunk_was_copied(
    physical_chunk: u64,
    chunks_total: u64,
    chunks_done: u64,
    direction: Direction,
) -> bool {
    match direction {
        Direction::Forward => physical_chunk < chunks_done,
        Direction::Backward => physical_chunk >= chunks_total.saturating_sub(chunks_done),
    }
}

/// Move plan (computed read-only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MovePlan {
    pub disk_number: u32,
    pub src_lba: u64,
    pub dst_lba: u64,
    pub length_sectors: u64,
    pub direction: Direction,
}

/// Checkpoint (docs/v2-checkpoint-format.md §2). Must be stored on a **different disk** from the move target (§3).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Checkpoint {
    log_format_version: u32,
    plan: MovePlan,
    chunk_sectors: u64,
    chunks_total: u64,
    chunks_done: u64,
    /// SHA256 (hex) of the src region before the move. Computed and pinned before any write on the first run.
    src_sha256: Option<String>,
    /// Copy/verify/table-update phase, or "done" | "done_boot_metadata".
    phase: String,
}

/// Move result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveOutcome {
    pub sha256: String,
    pub chunks: u64,
    pub direction: Direction,
    pub resumed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveEvent {
    DataFlushed { chunk: u64, total: u64 },
    CheckpointPersisted { chunk: u64, total: u64 },
    BeforeTableWrite,
    AfterGptBackupFlushed,
    AfterGptPrimaryEntriesFlushed,
    AfterTableWriteFlushed,
}

/// Computes the move plan (read-only). Requires the alpha gate.
#[instrument]
pub fn plan_move(
    disk_number: u32,
    src_lba: u64,
    dst_lba: u64,
    length_sectors: u64,
) -> Result<MovePlan> {
    safety::require_v2_destructive()?;
    if length_sectors == 0 {
        return Err(ParqError::ValidationFailed("Move length is 0".into()));
    }
    if src_lba == dst_lba {
        return Err(ParqError::ValidationFailed("src and dst are the same".into()));
    }
    Ok(MovePlan {
        disk_number,
        src_lba,
        dst_lba,
        length_sectors,
        direction: decide_direction(src_lba, dst_lba, length_sectors),
    })
}

/// Runs the move (supports resuming from a checkpoint). `progress(chunks_done, chunks_total)` is called after
/// each chunk cursor is recorded (progress/ETA + the kill injection point for tests). The checkpoint must be
/// a file on a **different disk** from the move target (§3 recovery premise).
#[instrument(skip(progress), fields(disk = plan.disk_number, dir = ?plan.direction))]
pub fn execute_move<P>(
    plan: &MovePlan,
    checkpoint_path: &Path,
    mut progress: P,
) -> Result<MoveOutcome>
where
    P: FnMut(u64, u64),
{
    execute_move_with_events(plan, checkpoint_path, |event| {
        if let MoveEvent::CheckpointPersisted { chunk, total } = event {
            progress(chunk, total);
        }
    })
}

#[doc(hidden)]
pub fn execute_move_with_events<P>(
    plan: &MovePlan,
    checkpoint_path: &Path,
    mut on_event: P,
) -> Result<MoveOutcome>
where
    P: FnMut(MoveEvent),
{
    safety::require_v2_destructive()?;
    ensure_checkpoint_on_other_disk(checkpoint_path, plan.disk_number)?;

    // The alpha gate + disk guard are enforced inside open_writable.
    let disk = open_writable(plan.disk_number)?;
    let geo = disk.geometry();
    let sector = geo.logical_sector_bytes as u64;
    if sector == 0 {
        return Err(ParqError::Platform("Logical sector size is 0".into()));
    }
    let base_chunk_sectors = (CHUNK_BYTES / sector).max(1);
    let chunk_sectors = choose_chunk_sectors(plan, base_chunk_sectors);
    let chunks_total = plan.length_sectors.div_ceil(chunk_sectors);

    // Range check: neither src nor dst may go past the end of the disk.
    let max_end = plan
        .src_lba
        .max(plan.dst_lba)
        .saturating_add(plan.length_sectors);
    if max_end > geo.sector_count() {
        return Err(ParqError::ValidationFailed(format!(
            "Move range exceeds the disk: end={max_end} > sector_count={}",
            geo.sector_count()
        )));
    }

    // Load or initialize the checkpoint.
    let (mut cp, resumed) = match load_checkpoint(checkpoint_path)? {
        Some(existing) => {
            // Resume: the plan must match (prevents misusing another move's checkpoint).
            if existing.log_format_version != 2 || existing.plan != *plan {
                return Err(ParqError::ValidationFailed(
                    "Checkpoint plan does not match the request; it may belong to a different move".into(),
                ));
            }
            if existing.chunk_sectors != chunk_sectors
                || existing.chunks_total != chunks_total
                || existing.chunks_done > existing.chunks_total
            {
                return Err(ParqError::ValidationFailed(
                    "Checkpoint chunk geometry does not match the current move plan".into(),
                ));
            }
            warn!(target: "parq::move", chunks_done = existing.chunks_done, "Resuming move from checkpoint");
            (existing, true)
        }
        None => (
            Checkpoint {
                log_format_version: 2,
                plan: plan.clone(),
                chunk_sectors,
                chunks_total,
                chunks_done: 0,
                src_sha256: None,
                phase: "copying".into(),
            },
            false,
        ),
    };

    // Pin the src SHA256 before any write (charter §3-7 round-trip reference value).
    // In an overlapping move src gets partly overwritten, so this must be computed before the first write.
    if cp.src_sha256.is_none() {
        if cp.chunks_done != 0 {
            return Err(ParqError::ValidationFailed(
                "checkpoint has copied chunks but no source SHA-256".into(),
            ));
        }
        let sha = hash_region(
            &disk,
            plan.src_lba,
            plan.length_sectors,
            chunk_sectors,
            sector,
        )?;
        cp.src_sha256 = Some(sha);
        write_checkpoint(checkpoint_path, &cp)?;
    }

    if resumed {
        let expected = cp
            .src_sha256
            .as_deref()
            .ok_or_else(|| ParqError::Transaction("checkpoint has no source SHA-256".into()))?;
        let reconstructed = hash_reconstructed_snapshot(&disk, &cp, sector)?;
        if reconstructed != expected {
            return Err(ParqError::ValidationFailed(format!(
                "checkpoint snapshot changed since the previous run: expected={expected}, reconstructed={reconstructed}. No additional data was written; discard this checkpoint and start from a known-good filesystem state"
            )));
        }
        info!(
            target: "parq::move",
            chunks_done = cp.chunks_done,
            sha256 = %reconstructed,
            "checkpoint snapshot validated before resume"
        );
    }

    // Chunk copy (in direction order). Checkpoint write order (§3): read → write(+flush) → record cursor(+fsync).
    let mut buf = vec![0u8; (chunk_sectors * sector) as usize];
    while cp.chunks_done < cp.chunks_total {
        let i = cp.chunks_done;
        let (offset, this_sectors) = chunk_at(
            i,
            cp.chunks_total,
            plan.length_sectors,
            chunk_sectors,
            plan.direction,
        );
        let bytes = (this_sectors * sector) as usize;
        let slice = &mut buf[..bytes];

        disk.read_sectors(plan.src_lba + offset, slice)?; // (1)
        disk.write_sectors(plan.dst_lba + offset, slice)?; // (2)+(3) write_sectors includes the flush
        on_event(MoveEvent::DataFlushed {
            chunk: i + 1,
            total: cp.chunks_total,
        });

        cp.chunks_done = i + 1; // (4)
        write_checkpoint(checkpoint_path, &cp)?; // fsync
        on_event(MoveEvent::CheckpointPersisted {
            chunk: cp.chunks_done,
            total: cp.chunks_total,
        });
    }

    // Round-trip verification (§3-7): dst region SHA256 == src SHA256 before the move.
    cp.phase = "verifying".into();
    write_checkpoint(checkpoint_path, &cp)?;
    let src_sha = cp
        .src_sha256
        .clone()
        .ok_or_else(|| ParqError::Transaction("Checkpoint has no src_sha256".into()))?;
    let dst_sha = hash_region(
        &disk,
        plan.dst_lba,
        plan.length_sectors,
        chunk_sectors,
        sector,
    )?;
    if dst_sha != src_sha {
        return Err(ParqError::ValidationFailed(format!(
            "destination SHA-256 mismatch: expected={src_sha}, actual={dst_sha}. \
             The partition table was not updated. For an overlapping move, the old source range \
             is not a complete rollback copy"
        )));
    }

    cp.phase = "verified".into();
    write_checkpoint(checkpoint_path, &cp)?;
    info!(target: "parq::move", sha256 = %dst_sha, chunks = cp.chunks_total, "Move + round-trip verification complete");

    Ok(MoveOutcome {
        sha256: dst_sha,
        chunks: cp.chunks_total,
        direction: plan.direction,
        resumed,
    })
}

/// Result of a complete partition move.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MovePartitionOutcome {
    pub data: MoveOutcome,
    pub partition_id: String,
    pub old_start_lba: u64,
    pub new_start_lba: u64,
    pub length_sectors: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveMode {
    Standard,
    OfflineSystem,
}

/// **Complete partition move**: data move + unchanged-neighbour verification + partition table update.
///
/// The length is read from the partition table (the caller does not choose it). Order (charter safety model):
/// 1. Alpha gate + disk guard (`open_writable`) + partition guard (refuse boot/system/mounted).
/// 2. Verify dst is a free region that doesn't overlap any other partition.
/// 3. **SHA256 snapshot of neighbouring partitions** (charter §3-6).
/// 4. Data move (checkpoint + round-trip).
/// 5. Re-check neighbours are unchanged; if they changed, don't update the table (original src preserved).
/// 6. Update the partition table's start LBA **only after everything passed**.
///
/// Supports MBR primary and GPT primary/backup partition tables.
#[instrument(skip(checkpoint_path))]
pub fn move_partition(
    disk_number: u32,
    src_start_lba: u64,
    new_start_lba: u64,
    checkpoint_path: &Path,
) -> Result<MovePartitionOutcome> {
    move_partition_with_events_mode(
        disk_number,
        src_start_lba,
        new_start_lba,
        checkpoint_path,
        MoveMode::Standard,
        |_| {},
    )
}

pub fn move_partition_offline_system<P>(
    disk_number: u32,
    src_start_lba: u64,
    new_start_lba: u64,
    source_drive_letter: &str,
    checkpoint_path: &Path,
    on_event: P,
) -> Result<MovePartitionOutcome>
where
    P: FnMut(MoveEvent),
{
    let _volume_lock = VolumeLock::lock_and_dismount(source_drive_letter)?;
    move_partition_with_events_mode(
        disk_number,
        src_start_lba,
        new_start_lba,
        checkpoint_path,
        MoveMode::OfflineSystem,
        on_event,
    )
}

pub fn patch_ntfs_boot_metadata_offline(
    disk_number: u32,
    old_start_lba: u64,
    new_start_lba: u64,
    length_sectors: u64,
    source_drive_letter: &str,
    checkpoint_path: &Path,
) -> Result<()> {
    safety::require_offline_system_move()?;
    ensure_checkpoint_on_other_disk(checkpoint_path, disk_number)?;

    let raw_disk = crate::raw_io::open_physical_drive_readonly(disk_number)?;
    let sector = u64::from(raw_disk.geometry().logical_sector_bytes);
    drop(raw_disk);
    if sector == 0 {
        return Err(ParqError::Platform("Logical sector size is 0".into()));
    }
    let plan = MovePlan {
        disk_number,
        src_lba: old_start_lba,
        dst_lba: new_start_lba,
        length_sectors,
        direction: decide_direction(old_start_lba, new_start_lba, length_sectors),
    };
    let mut checkpoint = load_checkpoint(checkpoint_path)?
        .ok_or_else(|| ParqError::Transaction("No NTFS recovery checkpoint found".into()))?;
    validate_boot_patch_checkpoint(&checkpoint, &plan, sector)?;

    let disks = disk::enumerate()?;
    let layout = disks
        .iter()
        .find(|candidate| candidate.number == disk_number)
        .ok_or_else(|| ParqError::DiskNotFound(format!("disk {disk_number}")))?;
    let partition = layout
        .partitions
        .iter()
        .find(|candidate| {
            candidate.offset_bytes == new_start_lba.saturating_mul(sector)
                && candidate.size_bytes == length_sectors.saturating_mul(sector)
        })
        .ok_or_else(|| {
            ParqError::ValidationFailed(
                "No partition exactly matches the new start LBA and length".into(),
            )
        })?;
    safety::check_partition_offline_system_move_lockable(layout, partition)?;

    let extent = crate::raw_io::volume::query_volume_extent(source_drive_letter)?;
    let expected_offset = new_start_lba
        .checked_mul(sector)
        .ok_or_else(|| ParqError::ValidationFailed("New volume byte offset overflow".into()))?;
    let expected_length = length_sectors
        .checked_mul(sector)
        .ok_or_else(|| ParqError::ValidationFailed("New volume byte length overflow".into()))?;
    if extent.disk_number != disk_number
        || extent.starting_offset_bytes != expected_offset
        || extent.extent_length_bytes != expected_length
    {
        return Err(ParqError::ValidationFailed(format!(
            "NTFS recovery volume extent differs from the move result: disk={}, offset={}, length={}",
            extent.disk_number, extent.starting_offset_bytes, extent.extent_length_bytes
        )));
    }

    let volume_lock = VolumeLock::lock_and_dismount(source_drive_letter)?;
    ntfs_boot::update_hidden_sectors_on_locked_volume(
        &volume_lock,
        old_start_lba,
        new_start_lba,
        length_sectors,
        sector,
    )?;
    checkpoint.phase = "done_boot_metadata".into();
    write_checkpoint(checkpoint_path, &checkpoint)
}

fn validate_boot_patch_checkpoint(
    checkpoint: &Checkpoint,
    expected_plan: &MovePlan,
    sector: u64,
) -> Result<()> {
    if sector == 0 {
        return Err(ParqError::ValidationFailed(
            "Logical sector size for checkpoint verification is 0".into(),
        ));
    }
    let base_chunk_sectors = (CHUNK_BYTES / sector).max(1);
    let expected_chunk_sectors = choose_chunk_sectors(expected_plan, base_chunk_sectors);
    let expected_chunks_total = expected_plan
        .length_sectors
        .div_ceil(expected_chunk_sectors);
    let hash_is_valid = checkpoint
        .src_sha256
        .as_deref()
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if checkpoint.log_format_version != 2
        || checkpoint.plan != *expected_plan
        || checkpoint.chunk_sectors != expected_chunk_sectors
        || checkpoint.chunks_total != expected_chunks_total
        || checkpoint.chunks_done != checkpoint.chunks_total
        || !hash_is_valid
        || !matches!(checkpoint.phase.as_str(), "done" | "done_boot_metadata")
    {
        return Err(ParqError::ValidationFailed(
            "NTFS recovery checkpoint does not exactly match the completed move plan".into(),
        ));
    }
    Ok(())
}

#[doc(hidden)]
pub fn move_partition_with_events<P>(
    disk_number: u32,
    src_start_lba: u64,
    new_start_lba: u64,
    checkpoint_path: &Path,
    on_event: P,
) -> Result<MovePartitionOutcome>
where
    P: FnMut(MoveEvent),
{
    move_partition_with_events_mode(
        disk_number,
        src_start_lba,
        new_start_lba,
        checkpoint_path,
        MoveMode::Standard,
        on_event,
    )
}

fn move_partition_with_events_mode<P>(
    disk_number: u32,
    src_start_lba: u64,
    new_start_lba: u64,
    checkpoint_path: &Path,
    mode: MoveMode,
    mut on_event: P,
) -> Result<MovePartitionOutcome>
where
    P: FnMut(MoveEvent),
{
    safety::require_v2_destructive()?;
    if mode == MoveMode::OfflineSystem {
        safety::require_offline_system_move()?;
    }

    let disk = open_writable(disk_number)?; // alpha gate + disk guard
    let sector = disk.geometry().logical_sector_bytes as u64;
    if sector == 0 {
        return Err(ParqError::Platform("Logical sector size is 0".into()));
    }
    let minimum_start = minimum_partition_start_lba(sector);
    if new_start_lba < minimum_start {
        return Err(ParqError::ValidationFailed(format!(
            "New start LBA {new_start_lba} overlaps the disk reserved area; minimum LBA {minimum_start} (1 MiB) required"
        )));
    }

    let disks = disk::enumerate()?;
    let layout = disks
        .iter()
        .find(|d| d.number == disk_number)
        .ok_or_else(|| ParqError::DiskNotFound(format!("disk {disk_number}")))?;

    if !matches!(
        layout.partition_style,
        disk::PartitionStyle::Mbr | disk::PartitionStyle::Gpt
    ) {
        return Err(ParqError::ValidationFailed(
            "Only MBR or GPT partition tables can be moved".into(),
        ));
    }

    if let Some(recovered) = recover_after_table_write(
        &disk,
        layout,
        disk_number,
        src_start_lba,
        new_start_lba,
        checkpoint_path,
        sector,
    )? {
        return Ok(recovered);
    }

    let src_part = layout
        .partitions
        .iter()
        .find(|p| p.offset_bytes / sector == src_start_lba)
        .ok_or_else(|| {
            ParqError::ValidationFailed(format!("No partition starts at LBA {src_start_lba}"))
        })?;

    let start_state = match layout.partition_style {
        disk::PartitionStyle::Mbr => {
            partition_table::read_start_state_mbr(&disk, src_start_lba, new_start_lba)?
        }
        disk::PartitionStyle::Gpt => {
            partition_table::read_start_state_gpt(&disk, src_start_lba, new_start_lba)?
        }
        _ => unreachable!("partition style validated above"),
    };
    match start_state {
        partition_table::StartState::Old => {}
        partition_table::StartState::New => {
            return Err(ParqError::ValidationFailed(
                "The partition entry already points to the new start position; cannot move without a recovery checkpoint"
                    .into(),
            ))
        }
        partition_table::StartState::Both | partition_table::StartState::Missing => {
            return Err(ParqError::ValidationFailed(
                "Cannot uniquely identify the target partition entry at the old position"
                    .into(),
            ))
        }
    }

    match mode {
        MoveMode::Standard => safety::check_partition_destructive(layout, src_part)?,
        MoveMode::OfflineSystem => {
            safety::check_partition_offline_system_move_lockable(layout, src_part)?
        }
    }

    let length_sectors = src_part.size_bytes / sector;
    if length_sectors == 0 {
        return Err(ParqError::ValidationFailed("Partition length is 0".into()));
    }
    if mode == MoveMode::OfflineSystem {
        ntfs_boot::validate_move_source(&disk, src_start_lba, new_start_lba, length_sectors)?;
    }

    // Check dst doesn't overlap another partition (overlapping itself is allowed: overlap move).
    let dst_end = new_start_lba.saturating_add(length_sectors);
    for p in &layout.partitions {
        let p_start = p.offset_bytes / sector;
        if p_start == src_start_lba {
            continue;
        }
        let p_end = p_start + p.size_bytes / sector;
        if new_start_lba < p_end && p_start < dst_end {
            return Err(ParqError::ValidationFailed(format!(
                "Target range overlaps partition {} ({p_start}..{p_end}); can only move into free space",
                p.id
            )));
        }
    }

    // Unchanged-neighbour snapshot (charter §3-6).
    let adjacent_before = hash_others(&disk, layout, src_start_lba, sector)?;

    // Data move (checkpoint + round-trip).
    let plan = plan_move(disk_number, src_start_lba, new_start_lba, length_sectors)?;
    let data = execute_move_with_events(&plan, checkpoint_path, &mut on_event)?;

    // Re-check neighbours are unchanged.
    let adjacent_after = hash_others(&disk, layout, src_start_lba, sector)?;
    if adjacent_before != adjacent_after {
        return Err(ParqError::ValidationFailed(
            "An adjacent partition changed! The partition table was not updated and the original \
             is preserved at src (charter §3-6)."
                .into(),
        ));
    }

    // Data/integrity/neighbour checks all passed → update the partition table.
    let mut checkpoint = load_checkpoint(checkpoint_path)?
        .ok_or_else(|| ParqError::Transaction("No move checkpoint found".into()))?;
    checkpoint.phase = match layout.partition_style {
        disk::PartitionStyle::Gpt => "table_update_backup",
        _ => "table_update",
    }
    .into();
    write_checkpoint(checkpoint_path, &checkpoint)?;
    on_event(MoveEvent::BeforeTableWrite);
    match layout.partition_style {
        disk::PartitionStyle::Mbr => partition_table::update_partition_start_mbr_with_hook(
            &disk,
            src_start_lba,
            new_start_lba,
            || on_event(MoveEvent::AfterTableWriteFlushed),
        )?,
        disk::PartitionStyle::Gpt => partition_table::update_partition_start_gpt_with_hook(
            &disk,
            src_start_lba,
            new_start_lba,
            |stage| {
                let (phase, event) = match stage {
                    partition_table::GptWriteStage::Backup => {
                        ("table_update_primary", MoveEvent::AfterGptBackupFlushed)
                    }
                    partition_table::GptWriteStage::PrimaryEntries => (
                        "table_update_primary_header",
                        MoveEvent::AfterGptPrimaryEntriesFlushed,
                    ),
                    partition_table::GptWriteStage::Complete => {
                        ("table_update_complete", MoveEvent::AfterTableWriteFlushed)
                    }
                };
                checkpoint.phase = phase.into();
                write_checkpoint(checkpoint_path, &checkpoint)?;
                on_event(event);
                Ok(())
            },
        )?,
        _ => unreachable!("partition style validated above"),
    }
    checkpoint.phase = "done".into();
    write_checkpoint(checkpoint_path, &checkpoint)?;

    info!(
        target: "parq::move",
        partition = %src_part.id,
        src_start_lba,
        new_start_lba,
        "Partition move complete (data + table updated)"
    );
    Ok(MovePartitionOutcome {
        data,
        partition_id: src_part.id.clone(),
        old_start_lba: src_start_lba,
        new_start_lba,
        length_sectors,
    })
}

fn recover_after_table_write(
    disk: &WritableDisk,
    layout: &disk::Disk,
    disk_number: u32,
    src_start_lba: u64,
    new_start_lba: u64,
    checkpoint_path: &Path,
    sector: u64,
) -> Result<Option<MovePartitionOutcome>> {
    let Some(checkpoint) = load_checkpoint(checkpoint_path)? else {
        return Ok(None);
    };
    if checkpoint.log_format_version != 2
        || checkpoint.plan.disk_number != disk_number
        || checkpoint.plan.src_lba != src_start_lba
        || checkpoint.plan.dst_lba != new_start_lba
    {
        return Ok(None);
    }
    if !checkpoint.phase.starts_with("table_update")
        && !matches!(checkpoint.phase.as_str(), "done" | "done_boot_metadata")
    {
        return Ok(None);
    }
    let start_state = match layout.partition_style {
        disk::PartitionStyle::Mbr => {
            partition_table::read_start_state_mbr(disk, src_start_lba, new_start_lba)?
        }
        disk::PartitionStyle::Gpt => {
            partition_table::read_start_state_gpt_recovery(disk, src_start_lba, new_start_lba)?
        }
        _ => return Ok(None),
    };

    if matches!(checkpoint.phase.as_str(), "done" | "done_boot_metadata")
        && start_state == partition_table::StartState::New
    {
        return finish_completed_checkpoint_without_rehash(
            layout,
            disk_number,
            src_start_lba,
            new_start_lba,
            sector,
            checkpoint,
        )
        .map(Some);
    }

    if layout.partition_style == disk::PartitionStyle::Gpt {
        if start_state == partition_table::StartState::Missing {
            return Err(ParqError::ValidationFailed(
                "Could not find the old/new start entry while recovering a GPT move".into(),
            ));
        }
        partition_table::update_partition_start_gpt_with_hook(
            disk,
            src_start_lba,
            new_start_lba,
            |_| Ok(()),
        )?;
        return finish_table_write_recovery(
            disk,
            layout,
            disk_number,
            src_start_lba,
            new_start_lba,
            checkpoint_path,
            sector,
            checkpoint,
        )
        .map(Some);
    }

    match start_state {
        partition_table::StartState::Old => Ok(None),
        partition_table::StartState::Both | partition_table::StartState::Missing => {
            Err(ParqError::ValidationFailed(
                "Old/new start entry state is ambiguous while recovering an MBR move".into(),
            ))
        }
        partition_table::StartState::New => finish_table_write_recovery(
            disk,
            layout,
            disk_number,
            src_start_lba,
            new_start_lba,
            checkpoint_path,
            sector,
            checkpoint,
        )
        .map(Some),
    }
}

fn finish_completed_checkpoint_without_rehash(
    layout: &disk::Disk,
    disk_number: u32,
    src_start_lba: u64,
    new_start_lba: u64,
    sector: u64,
    checkpoint: Checkpoint,
) -> Result<MovePartitionOutcome> {
    let expected_plan = MovePlan {
        disk_number,
        src_lba: src_start_lba,
        dst_lba: new_start_lba,
        length_sectors: checkpoint.plan.length_sectors,
        direction: decide_direction(src_start_lba, new_start_lba, checkpoint.plan.length_sectors),
    };
    validate_boot_patch_checkpoint(&checkpoint, &expected_plan, sector)?;
    let expected_length = checkpoint
        .plan
        .length_sectors
        .checked_mul(sector)
        .ok_or_else(|| ParqError::ValidationFailed("Completed checkpoint length overflow".into()))?;
    let partition = layout
        .partitions
        .iter()
        .find(|partition| partition.offset_bytes / sector == new_start_lba)
        .ok_or_else(|| {
            ParqError::ValidationFailed("Could not find the new partition from the completed checkpoint".into())
        })?;
    if partition.size_bytes != expected_length {
        return Err(ParqError::ValidationFailed(format!(
            "Completed checkpoint partition length differs from the current GPT: checkpoint={expected_length}, current={}",
            partition.size_bytes
        )));
    }
    let sha256 = checkpoint
        .src_sha256
        .clone()
        .ok_or_else(|| ParqError::Transaction("Completed checkpoint has no src_sha256".into()))?;
    info!(
        target: "parq::move",
        src_start_lba,
        new_start_lba,
        "Completed checkpoint and new GPT position confirmed; skipping data rehash"
    );
    Ok(MovePartitionOutcome {
        data: MoveOutcome {
            sha256,
            chunks: checkpoint.chunks_total,
            direction: checkpoint.plan.direction,
            resumed: true,
        },
        partition_id: partition.id.clone(),
        old_start_lba: src_start_lba,
        new_start_lba,
        length_sectors: checkpoint.plan.length_sectors,
    })
}

#[allow(clippy::too_many_arguments)]
fn finish_table_write_recovery(
    disk: &WritableDisk,
    layout: &disk::Disk,
    disk_number: u32,
    src_start_lba: u64,
    new_start_lba: u64,
    checkpoint_path: &Path,
    sector: u64,
    mut checkpoint: Checkpoint,
) -> Result<MovePartitionOutcome> {
    let expected = checkpoint
        .src_sha256
        .clone()
        .ok_or_else(|| ParqError::Transaction("Checkpoint has no src_sha256".into()))?;
    let actual = hash_region(
        disk,
        new_start_lba,
        checkpoint.plan.length_sectors,
        checkpoint.chunk_sectors,
        sector,
    )?;
    if actual != expected {
        return Err(ParqError::ValidationFailed(format!(
            "Recovery hash mismatch after partition table update: expected={expected}, actual={actual}"
        )));
    }
    disk.update_properties()?;
    checkpoint.phase = "done".into();
    write_checkpoint(checkpoint_path, &checkpoint)?;
    let partition_id = layout
        .partitions
        .iter()
        .find(|partition| {
            let start = partition.offset_bytes / sector;
            start == src_start_lba || start == new_start_lba
        })
        .map(|partition| partition.id.clone())
        .unwrap_or_else(|| format!("disk{disk_number}-moved"));
    info!(
        target: "parq::move",
        src_start_lba,
        new_start_lba,
        "Checkpoint recovery after partition table write complete"
    );
    Ok(MovePartitionOutcome {
        data: MoveOutcome {
            sha256: actual,
            chunks: checkpoint.chunks_total,
            direction: checkpoint.plan.direction,
            resumed: true,
        },
        partition_id,
        old_start_lba: src_start_lba,
        new_start_lba,
        length_sectors: checkpoint.plan.length_sectors,
    })
}

/// (id, SHA256) list of all partitions except the move target (exclude_start_lba). Sorted. For the unchanged-neighbour check.
fn hash_others(
    disk: &WritableDisk,
    layout: &disk::Disk,
    exclude_start_lba: u64,
    sector: u64,
) -> Result<Vec<(String, String)>> {
    let chunk_sectors = (CHUNK_BYTES / sector).max(1);
    let mut out = Vec::new();
    for p in &layout.partitions {
        let p_start = p.offset_bytes / sector;
        if p_start == exclude_start_lba {
            continue;
        }
        let p_len = p.size_bytes / sector;
        if p_len == 0 {
            continue;
        }
        let sha = hash_region(disk, p_start, p_len, chunk_sectors, sector)?;
        out.push((p.id.clone(), sha));
    }
    out.sort();
    Ok(out)
}

/// SHA256 (hex) of a region. read-only.
fn hash_region(
    disk: &WritableDisk,
    start_lba: u64,
    length_sectors: u64,
    chunk_sectors: u64,
    sector: u64,
) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; (chunk_sectors * sector) as usize];
    let mut off = 0u64;
    while off < length_sectors {
        let n = (length_sectors - off).min(chunk_sectors);
        let bytes = (n * sector) as usize;
        let slice = &mut buf[..bytes];
        disk.read_sectors(start_lba + off, slice)?;
        hasher.update(&slice[..]);
        off += n;
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn hash_reconstructed_snapshot(
    disk: &WritableDisk,
    checkpoint: &Checkpoint,
    sector: u64,
) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; (checkpoint.chunk_sectors * sector) as usize];
    for physical_chunk in 0..checkpoint.chunks_total {
        let offset = physical_chunk * checkpoint.chunk_sectors;
        let sectors = (checkpoint.plan.length_sectors - offset).min(checkpoint.chunk_sectors);
        let bytes = (sectors * sector) as usize;
        let start_lba = if physical_chunk_was_copied(
            physical_chunk,
            checkpoint.chunks_total,
            checkpoint.chunks_done,
            checkpoint.plan.direction,
        ) {
            checkpoint.plan.dst_lba + offset
        } else {
            checkpoint.plan.src_lba + offset
        };
        disk.read_sectors(start_lba, &mut buffer[..bytes])?;
        hasher.update(&buffer[..bytes]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn load_checkpoint(path: &Path) -> Result<Option<Checkpoint>> {
    match fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s)
            .map(Some)
            .map_err(|e| ParqError::Transaction(format!("Failed to parse checkpoint: {e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(ParqError::Transaction(format!("Failed to read checkpoint: {e}"))),
    }
}

/// Atomic replace via tmp → rename → fsync (same pattern as transaction/mod.rs).
fn write_checkpoint(path: &Path, cp: &Checkpoint) -> Result<()> {
    let json = serde_json::to_vec_pretty(cp)
        .map_err(|e| ParqError::Transaction(format!("Failed to serialize checkpoint: {e}")))?;
    let tmp = path.with_extension("json.tmp");
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)
        .map_err(|e| ParqError::Transaction(format!("Failed to create checkpoint tmp file: {e}")))?;
    f.write_all(&json)
        .map_err(|e| ParqError::Transaction(format!("Failed to write checkpoint: {e}")))?;
    f.sync_all()
        .map_err(|e| ParqError::Transaction(format!("Checkpoint fsync failed: {e}")))?;
    drop(f);
    fs::rename(&tmp, path)
        .map_err(|e| ParqError::Transaction(format!("Checkpoint rename failed: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_boot_patch_checkpoint(plan: MovePlan) -> Checkpoint {
        let chunk_sectors = choose_chunk_sectors(&plan, CHUNK_BYTES / 512);
        let chunks_total = plan.length_sectors.div_ceil(chunk_sectors);
        Checkpoint {
            log_format_version: 2,
            plan,
            chunk_sectors,
            chunks_total,
            chunks_done: chunks_total,
            src_sha256: Some("ab".repeat(32)),
            phase: "done".into(),
        }
    }

    fn completed_layout(start_lba: u64, length_sectors: u64) -> disk::Disk {
        disk::Disk {
            id: "disk-0".into(),
            number: 0,
            model: "test".into(),
            serial: None,
            size_bytes: 32 * 1024 * 1024,
            bus_type: disk::BusType::Virtual,
            partition_style: disk::PartitionStyle::Gpt,
            is_removable: false,
            is_system: false,
            is_read_only: false,
            partitions: vec![disk::Partition {
                id: "partition-1".into(),
                index: 1,
                offset_bytes: start_lba * 512,
                size_bytes: length_sectors * 512,
                drive_letter: Some("E".into()),
                label: None,
                file_system: disk::FileSystemKind::Ntfs,
                is_boot: false,
                is_system: false,
                is_hidden: false,
                bitlocker_status: disk::BitLockerStatus::NotEncrypted,
                is_in_use: true,
            }],
            is_writable_v1: false,
        }
    }

    #[test]
    fn overlap_detection() {
        assert!(ranges_overlap(0, 5, 10)); // [0,10) vs [5,15)
        assert!(!ranges_overlap(0, 10, 10)); // [0,10) vs [10,20) adjacent, no overlap
        assert!(!ranges_overlap(0, 100, 10));
        assert!(ranges_overlap(100, 95, 10));
    }

    #[test]
    fn direction_rules() {
        // non-overlap → forward
        assert_eq!(decide_direction(0, 1000, 10), Direction::Forward);
        // overlap, dst > src → backward (avoids overwriting uncopied data)
        assert_eq!(decide_direction(0, 5, 10), Direction::Backward);
        // overlap, dst < src → forward
        assert_eq!(decide_direction(100, 95, 10), Direction::Forward);
    }

    #[test]
    fn overlap_chunk_never_exceeds_move_distance() {
        let plan = MovePlan {
            disk_number: 1,
            src_lba: 10_000,
            dst_lba: 10_128,
            length_sectors: 4096,
            direction: Direction::Backward,
        };
        assert_eq!(choose_chunk_sectors(&plan, 2048), 128);
    }

    #[test]
    fn non_overlap_keeps_base_chunk_size() {
        let plan = MovePlan {
            disk_number: 1,
            src_lba: 10_000,
            dst_lba: 20_000,
            length_sectors: 4096,
            direction: Direction::Forward,
        };
        assert_eq!(choose_chunk_sectors(&plan, 2048), 2048);
    }

    #[test]
    fn partition_start_reserves_first_mib() {
        assert_eq!(minimum_partition_start_lba(512), 2048);
        assert_eq!(minimum_partition_start_lba(4096), 256);
    }

    #[test]
    fn checkpoint_path_requires_an_absolute_drive_path() {
        assert_eq!(
            checkpoint_drive_letter(Path::new("P:\\Parq\\move.json")).unwrap(),
            'P'
        );
        assert_eq!(
            checkpoint_drive_letter(Path::new("z:/Parq/move.json")).unwrap(),
            'Z'
        );
        assert!(checkpoint_drive_letter(Path::new("move.json")).is_err());
        assert!(checkpoint_drive_letter(Path::new("X:relative.json")).is_err());
    }

    #[test]
    fn boot_patch_checkpoint_requires_a_completed_exact_plan() {
        let plan = MovePlan {
            disk_number: 0,
            src_lba: 2048,
            dst_lba: 4096,
            length_sectors: 8192,
            direction: Direction::Backward,
        };
        let checkpoint = complete_boot_patch_checkpoint(plan.clone());
        validate_boot_patch_checkpoint(&checkpoint, &plan, 512).unwrap();

        let mut already_patched = checkpoint.clone();
        already_patched.phase = "done_boot_metadata".into();
        validate_boot_patch_checkpoint(&already_patched, &plan, 512).unwrap();

        let mut incomplete = checkpoint.clone();
        incomplete.chunks_done -= 1;
        assert!(validate_boot_patch_checkpoint(&incomplete, &plan, 512).is_err());

        let mut wrong_phase = checkpoint.clone();
        wrong_phase.phase = "verified".into();
        assert!(validate_boot_patch_checkpoint(&wrong_phase, &plan, 512).is_err());

        let mut wrong_plan = plan.clone();
        wrong_plan.dst_lba += 1;
        assert!(validate_boot_patch_checkpoint(&checkpoint, &wrong_plan, 512).is_err());
        assert!(validate_boot_patch_checkpoint(&checkpoint, &plan, 0).is_err());
    }

    #[test]
    fn completed_checkpoint_resumes_without_rehash_when_gpt_is_new() {
        let plan = MovePlan {
            disk_number: 0,
            src_lba: 2048,
            dst_lba: 4096,
            length_sectors: 8192,
            direction: Direction::Backward,
        };
        let checkpoint = complete_boot_patch_checkpoint(plan.clone());
        let layout = completed_layout(plan.dst_lba, plan.length_sectors);
        let outcome = finish_completed_checkpoint_without_rehash(
            &layout,
            plan.disk_number,
            plan.src_lba,
            plan.dst_lba,
            512,
            checkpoint.clone(),
        )
        .unwrap();
        assert!(outcome.data.resumed);
        assert_eq!(outcome.data.sha256, "ab".repeat(32));
        assert_eq!(outcome.length_sectors, plan.length_sectors);

        let wrong_length_layout = completed_layout(plan.dst_lba, plan.length_sectors - 1);
        assert!(finish_completed_checkpoint_without_rehash(
            &wrong_length_layout,
            plan.disk_number,
            plan.src_lba,
            plan.dst_lba,
            512,
            checkpoint,
        )
        .is_err());
    }

    #[test]
    fn chunk_at_forward_covers_all() {
        // length 10 sectors, chunk 4 → chunks: [0..4),[4..8),[8..10)
        let total = 10u64.div_ceil(4);
        assert_eq!(total, 3);
        assert_eq!(chunk_at(0, total, 10, 4, Direction::Forward), (0, 4));
        assert_eq!(chunk_at(1, total, 10, 4, Direction::Forward), (4, 4));
        assert_eq!(chunk_at(2, total, 10, 4, Direction::Forward), (8, 2)); // remainder
    }

    #[test]
    fn chunk_at_backward_covers_all_from_end() {
        let total = 10u64.div_ceil(4); // 3
                                       // backward: i=0 → last physical chunk (offset 8, 2 sectors), i=2 → first chunk
        assert_eq!(chunk_at(0, total, 10, 4, Direction::Backward), (8, 2));
        assert_eq!(chunk_at(1, total, 10, 4, Direction::Backward), (4, 4));
        assert_eq!(chunk_at(2, total, 10, 4, Direction::Backward), (0, 4));
    }

    #[test]
    fn chunk_at_union_is_full_region() {
        // Both forward and backward cover the whole region exactly once (union = whole, no duplicates).
        for dir in [Direction::Forward, Direction::Backward] {
            let (len, chunk) = (37u64, 8u64);
            let total = len.div_ceil(chunk);
            let mut covered = vec![false; len as usize];
            for i in 0..total {
                let (off, n) = chunk_at(i, total, len, chunk, dir);
                for s in off..off + n {
                    assert!(!covered[s as usize], "sector covered twice {s}");
                    covered[s as usize] = true;
                }
            }
            assert!(covered.iter().all(|&c| c), "uncovered sectors remain ({dir:?})");
        }
    }

    #[test]
    fn forward_resume_selects_copied_prefix_from_destination() {
        let selected: Vec<bool> = (0..5)
            .map(|chunk| physical_chunk_was_copied(chunk, 5, 2, Direction::Forward))
            .collect();
        assert_eq!(selected, [true, true, false, false, false]);
    }

    #[test]
    fn backward_resume_selects_copied_suffix_from_destination() {
        let selected: Vec<bool> = (0..5)
            .map(|chunk| physical_chunk_was_copied(chunk, 5, 2, Direction::Backward))
            .collect();
        assert_eq!(selected, [false, false, false, true, true]);
    }

    #[test]
    fn completed_resume_selects_every_chunk_from_destination() {
        for direction in [Direction::Forward, Direction::Backward] {
            assert!((0..5).all(|chunk| physical_chunk_was_copied(chunk, 5, 5, direction)));
        }
    }
}
