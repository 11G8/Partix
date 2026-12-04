// Tauri commands for the maintenance operations (format, drive letter, wipe, convert, details).
//
// Same conventions as write.rs: `plan_*` is read-only and returns a plan for preview,
// `execute_*_dangerous` re-validates and runs it inside a transaction. Blocking work
// (WMI/PowerShell) runs on a worker thread.

use tracing::{error, instrument};

use super::write::fetch_disk;
use crate::disk::{FileSystemKind, PartitionStyle};
use crate::partition::maintenance::{
    self, ConvertDiskPlan, FormatPartitionPlan, PartitionDetails, SetDriveLetterPlan, WipeDiskPlan,
};
use crate::{fs as parq_fs, ParqError};

/// Runs `f` on a worker thread and converts errors into strings for the frontend.
async fn run_blocking<T, F>(name: &'static str, f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ParqError> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, command = name, "worker panicked");
            format!("{name} terminated abnormally: {e}")
        })?
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, command = name, "command failed");
            e.to_string()
        })
}

/// Format plan. **read-only**.
#[tauri::command]
#[instrument(skip(label))]
pub async fn plan_format_partition(
    disk_id: String,
    partition_id: String,
    file_system: FileSystemKind,
    label: Option<String>,
) -> Result<FormatPartitionPlan, String> {
    run_blocking("plan_format_partition", move || {
        let disk = fetch_disk(&disk_id)?;
        maintenance::plan_format_partition(&disk, &partition_id, file_system, label)
    })
    .await
}

/// Formats a partition. **Destructive.**
#[tauri::command]
#[instrument(skip(plan), fields(disk_id = %plan.disk.id))]
pub async fn execute_format_partition_dangerous(plan: FormatPartitionPlan) -> Result<(), String> {
    run_blocking("execute_format_partition", move || {
        maintenance::execute_format_partition(plan)
    })
    .await
}

/// Drive letters (C–Z) not used by any volume, optical drive or network drive. **read-only**.
#[tauri::command]
#[instrument]
pub async fn get_free_drive_letters() -> Result<Vec<String>, String> {
    run_blocking("get_free_drive_letters", || {
        let used = parq_fs::used_drive_letters()?;
        Ok(('C'..='Z')
            .filter(|c| !used.contains(c))
            .map(|c| c.to_string())
            .collect())
    })
    .await
}

/// Drive letter plan. **read-only**.
#[tauri::command]
#[instrument]
pub async fn plan_set_drive_letter(
    disk_id: String,
    partition_id: String,
    new_letter: String,
) -> Result<SetDriveLetterPlan, String> {
    run_blocking("plan_set_drive_letter", move || {
        let disk = fetch_disk(&disk_id)?;
        let used = parq_fs::used_drive_letters()?;
        maintenance::plan_set_drive_letter(&disk, &partition_id, &new_letter, &used)
    })
    .await
}

/// Assigns or changes a drive letter. Data is kept, but programs using the old letter may break.
#[tauri::command]
#[instrument(skip(plan), fields(disk_id = %plan.disk.id))]
pub async fn execute_set_drive_letter_dangerous(plan: SetDriveLetterPlan) -> Result<(), String> {
    run_blocking("execute_set_drive_letter", move || {
        maintenance::execute_set_drive_letter(plan)
    })
    .await
}

/// Wipe-disk plan. **read-only**.
#[tauri::command]
#[instrument]
pub async fn plan_wipe_disk(
    disk_id: String,
    partition_style: PartitionStyle,
    secure: bool,
) -> Result<WipeDiskPlan, String> {
    run_blocking("plan_wipe_disk", move || {
        let disk = fetch_disk(&disk_id)?;
        maintenance::plan_wipe_disk(&disk, partition_style, secure)
    })
    .await
}

/// Wipes a whole disk and initializes it. **Destructive.**
#[tauri::command]
#[instrument(skip(plan), fields(disk_id = %plan.disk.id))]
pub async fn execute_wipe_disk_dangerous(plan: WipeDiskPlan) -> Result<(), String> {
    run_blocking("execute_wipe_disk", move || {
        maintenance::execute_wipe_disk(plan)
    })
    .await
}

/// MBR/GPT conversion plan for an empty disk. **read-only**.
#[tauri::command]
#[instrument]
pub async fn plan_convert_disk(
    disk_id: String,
    target_style: PartitionStyle,
) -> Result<ConvertDiskPlan, String> {
    run_blocking("plan_convert_disk", move || {
        let disk = fetch_disk(&disk_id)?;
        maintenance::plan_convert_disk(&disk, target_style)
    })
    .await
}

/// Converts an empty disk between MBR and GPT (or initializes a RAW disk).
#[tauri::command]
#[instrument(skip(plan), fields(disk_id = %plan.disk.id))]
pub async fn execute_convert_disk_dangerous(plan: ConvertDiskPlan) -> Result<(), String> {
    run_blocking("execute_convert_disk", move || {
        maintenance::execute_convert_disk(plan)
    })
    .await
}

/// Partition type and usage for the properties dialog. **read-only**.
#[tauri::command]
#[instrument]
pub async fn get_partition_details(
    disk_id: String,
    partition_id: String,
) -> Result<PartitionDetails, String> {
    run_blocking("get_partition_details", move || {
        let disk = fetch_disk(&disk_id)?;
        let partition = disk
            .partitions
            .iter()
            .find(|p| p.id == partition_id)
            .ok_or_else(|| {
                ParqError::ValidationFailed(format!("Partition {partition_id} not found"))
            })?;
        maintenance::get_partition_details(disk.number, partition.index)
    })
    .await
}
