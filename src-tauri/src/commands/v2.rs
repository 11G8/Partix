// V2 destructive Tauri commands: partition move. **Only behind the alpha gate.**
//
// docs/v2-charter.md §3-1: every V2 destructive operation is refused without PARQ_ENABLE_V2_DESTRUCTIVE.
// move_engine enforces this, so this is only a thin wrapper. The UI checks the gate state with
// v2_destructive_enabled to decide whether to show the move UI.
//
// Same plan/execute split as the other commands: preview with plan (direction/offset/length), then execute.

use serde::Serialize;
use tracing::{error, instrument};

#[cfg(windows)]
use crate::disk;
use crate::ParqError;

/// Move plan preview sent to the frontend (direction/offset/length). camelCase.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MovePlanDto {
    pub disk_number: u32,
    pub src_start_lba: u64,
    pub new_start_lba: u64,
    pub length_sectors: u64,
    pub direction: String,
    pub summary: String,
}

/// Move execution result. camelCase.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MoveResultDto {
    pub partition_id: String,
    pub old_start_lba: u64,
    pub new_start_lba: u64,
    pub length_sectors: u64,
    pub sha256: String,
    pub resumed: bool,
}

/// Whether the V2 destructive alpha gate is on. The UI uses it to decide whether to show move controls.
#[tauri::command]
#[instrument]
pub async fn v2_destructive_enabled() -> bool {
    crate::safety::v2_enabled()
}

/// Partition move plan preview. Requires the alpha gate (refused when disabled). **Does not write to disk.**
#[tauri::command]
#[instrument]
pub async fn plan_move_partition(
    disk_id: String,
    partition_id: String,
    new_start_bytes: u64,
) -> Result<MovePlanDto, String> {
    tauri::async_runtime::spawn_blocking(move || run_plan(&disk_id, &partition_id, new_start_bytes))
        .await
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "plan_move_partition worker panicked");
            format!("plan_move_partition terminated abnormally: {e}")
        })?
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "plan_move_partition failed");
            e.to_string()
        })
}

/// Runs a partition move. **Destructive.** move_engine enforces the alpha gate + disk/partition guards +
/// unchanged-neighbour verification + checkpoint + round-trip.
#[tauri::command]
#[instrument]
pub async fn execute_move_partition_dangerous(
    disk_id: String,
    partition_id: String,
    new_start_bytes: u64,
) -> Result<MoveResultDto, String> {
    tauri::async_runtime::spawn_blocking(move || {
        run_execute(&disk_id, &partition_id, new_start_bytes)
    })
    .await
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "execute_move_partition worker panicked");
        format!("execute_move_partition terminated abnormally: {e}")
    })?
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "execute_move_partition failed");
        e.to_string()
    })
}

#[cfg(windows)]
fn resolve(
    disk_id: &str,
    partition_id: &str,
    new_start_bytes: u64,
) -> Result<(u32, u64, u64, u64), ParqError> {
    let disks = disk::enumerate()?;
    let d = disks
        .iter()
        .find(|d| d.id == disk_id)
        .ok_or_else(|| ParqError::DiskNotFound(disk_id.to_string()))?;
    let p = d
        .partitions
        .iter()
        .find(|p| p.id == partition_id)
        .ok_or_else(|| ParqError::ValidationFailed(format!("Partition {partition_id} not found")))?;

    // Sector size: queried from the raw geometry (needs admin rights, which a move needs anyway).
    let rd = crate::raw_io::open_physical_drive_readonly(d.number)?;
    let sector = rd.geometry().logical_sector_bytes as u64;
    if sector == 0 {
        return Err(ParqError::Platform("Logical sector size is 0".into()));
    }
    if new_start_bytes % sector != 0 {
        return Err(ParqError::ValidationFailed(format!(
            "New start offset ({new_start_bytes}) is not aligned to the sector size ({sector})"
        )));
    }
    if new_start_bytes < 1024 * 1024 {
        return Err(ParqError::ValidationFailed(
            "The new start offset must be at least 1 MiB to protect the MBR/boot reserved area".into(),
        ));
    }
    let src_lba = p.offset_bytes / sector;
    let dst_lba = new_start_bytes / sector;
    let len = p.size_bytes / sector;
    Ok((d.number, src_lba, dst_lba, len))
}

#[cfg(windows)]
fn run_plan(
    disk_id: &str,
    partition_id: &str,
    new_start_bytes: u64,
) -> Result<MovePlanDto, ParqError> {
    use crate::move_engine;
    let (number, src_lba, dst_lba, len) = resolve(disk_id, partition_id, new_start_bytes)?;
    let plan = move_engine::plan_move(number, src_lba, dst_lba, len)?;
    let direction = format!("{:?}", plan.direction);
    Ok(MovePlanDto {
        disk_number: number,
        src_start_lba: src_lba,
        new_start_lba: dst_lba,
        length_sectors: len,
        summary: format!(
            "Move disk {number} partition from LBA {src_lba} → {dst_lba} ({len} sectors, {direction})",
        ),
        direction,
    })
}

#[cfg(not(windows))]
fn run_plan(_: &str, _: &str, _: u64) -> Result<MovePlanDto, ParqError> {
    Err(ParqError::NotImplemented("Partition move (Windows only)"))
}

#[cfg(windows)]
fn run_execute(
    disk_id: &str,
    partition_id: &str,
    new_start_bytes: u64,
) -> Result<MoveResultDto, ParqError> {
    use crate::move_engine;
    let (number, src_lba, dst_lba, _len) = resolve(disk_id, partition_id, new_start_bytes)?;
    let ckpt = checkpoint_path(partition_id)?;
    let outcome = move_engine::move_partition(number, src_lba, dst_lba, &ckpt)?;
    Ok(MoveResultDto {
        partition_id: outcome.partition_id,
        old_start_lba: outcome.old_start_lba,
        new_start_lba: outcome.new_start_lba,
        length_sectors: outcome.length_sectors,
        sha256: outcome.data.sha256,
        resumed: outcome.data.resumed,
    })
}

#[cfg(not(windows))]
fn run_execute(_: &str, _: &str, _: u64) -> Result<MoveResultDto, ParqError> {
    Err(ParqError::NotImplemented("Partition move (Windows only)"))
}

/// Checkpoint file path. It must be on a **different disk** from the move target, so it goes in LOCALAPPDATA on the system disk.
/// docs/v2-checkpoint-format.md §3. Stable name → a repeated move of the same partition can resume.
#[cfg(windows)]
fn checkpoint_path(partition_id: &str) -> Result<std::path::PathBuf, ParqError> {
    let local = std::env::var("LOCALAPPDATA").map_err(|_| {
        ParqError::Platform("The LOCALAPPDATA environment variable is not set".into())
    })?;
    let dir = std::path::PathBuf::from(local)
        .join("Parq")
        .join("checkpoints");
    std::fs::create_dir_all(&dir)
        .map_err(|e| ParqError::Platform(format!("Failed to create checkpoint directory: {e}")))?;
    let safe: String = partition_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    Ok(dir.join(format!("move-{safe}.json")))
}
