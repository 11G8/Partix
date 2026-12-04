// Destructive (write) Tauri commands.
//
// Conventions:
// - `_dangerous` suffix in the function name
// - Every command follows input validation → safety guard → transaction
// - Errors sent to the frontend are human-readable strings
//
// Plan / Execute split:
// - `plan_*` : read-only. Returns a plan object to the frontend for preview
// - `execute_*_dangerous` : takes the plan and runs it inside a transaction

use tracing::{error, instrument};

use crate::disk::{self, Disk, FileSystemKind};
use crate::partition::{
    self, CreatePartitionPlan, DeletePartitionPlan, DismountPlan, ResizeLimits,
    ResizePartitionPlan, SetLabelPlan, SizeRequest,
};
use crate::ParqError;

pub(crate) fn fetch_disk(disk_id: &str) -> Result<Disk, ParqError> {
    let disks = disk::enumerate()?;
    disks
        .into_iter()
        .find(|d| d.id == disk_id)
        .ok_or_else(|| ParqError::DiskNotFound(disk_id.to_string()))
}

/// Computes a create-partition plan and returns it to the frontend. **read-only**.
#[tauri::command]
#[instrument(skip(label))]
pub async fn plan_create_partition(
    disk_id: String,
    size_request: SizeRequest,
    file_system: FileSystemKind,
    label: Option<String>,
    offset_bytes: Option<u64>,
) -> Result<CreatePartitionPlan, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<CreatePartitionPlan, ParqError> {
        let disk = fetch_disk(&disk_id)?;
        partition::plan_create_partition_at(&disk, offset_bytes, size_request, file_system, label)
    })
    .await
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "plan_create_partition worker panicked");
        format!("plan_create_partition terminated abnormally: {e}")
    })?
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "plan_create_partition failed");
        e.to_string()
    })
}

/// Takes the plan returned by `plan_create_partition` as-is and executes it.
///
/// Ideally the plan object would carry a signature/HMAC so the frontend can't tamper with it,
/// but in V1 the frontend runs in the same process, so it is trusted. Can be hardened in V2 if needed.
#[tauri::command]
#[instrument(skip(plan), fields(disk_id = %plan.disk.id))]
pub async fn execute_create_partition_dangerous(plan: CreatePartitionPlan) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || partition::execute_create_partition(plan))
        .await
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "execute_create_partition worker panicked");
            format!("execute_create_partition terminated abnormally: {e}")
        })?
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "execute_create_partition failed");
            e.to_string()
        })
}

/// Computes a label-change plan for a mounted partition. **read-only**.
#[tauri::command]
#[instrument(skip(new_label))]
pub async fn plan_set_label(
    disk_id: String,
    partition_id: String,
    new_label: String,
) -> Result<SetLabelPlan, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<SetLabelPlan, ParqError> {
        let disk = fetch_disk(&disk_id)?;
        partition::plan_set_label(&disk, &partition_id, new_label)
    })
    .await
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "plan_set_label worker panicked");
        format!("plan_set_label terminated abnormally: {e}")
    })?
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "plan_set_label failed");
        e.to_string()
    })
}

#[tauri::command]
#[instrument(skip(plan), fields(disk_id = %plan.disk.id, partition_id = %plan.partition.id))]
pub async fn execute_set_label_dangerous(plan: SetLabelPlan) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || partition::execute_set_label(plan))
        .await
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "execute_set_label worker panicked");
            format!("execute_set_label terminated abnormally: {e}")
        })?
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "execute_set_label failed");
            e.to_string()
        })
}

/// Delete-partition plan. **read-only**. Mounted partitions are refused.
#[tauri::command]
#[instrument]
pub async fn plan_delete_partition(
    disk_id: String,
    partition_id: String,
) -> Result<DeletePartitionPlan, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<DeletePartitionPlan, ParqError> {
        let disk = fetch_disk(&disk_id)?;
        partition::plan_delete_partition(&disk, &partition_id)
    })
    .await
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "plan_delete_partition worker panicked");
        format!("plan_delete_partition terminated abnormally: {e}")
    })?
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "plan_delete_partition failed");
        e.to_string()
    })
}

#[tauri::command]
#[instrument(skip(plan), fields(disk_id = %plan.disk.id, partition_id = %plan.partition.id))]
pub async fn execute_delete_partition_dangerous(plan: DeletePartitionPlan) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || partition::execute_delete_partition(plan))
        .await
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "execute_delete_partition worker panicked");
            format!("execute_delete_partition terminated abnormally: {e}")
        })?
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "execute_delete_partition failed");
            e.to_string()
        })
}

/// Remove-drive-letter plan. **read-only**. Data is kept.
#[tauri::command]
#[instrument]
pub async fn plan_dismount(disk_id: String, partition_id: String) -> Result<DismountPlan, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<DismountPlan, ParqError> {
        let disk = fetch_disk(&disk_id)?;
        partition::plan_dismount(&disk, &partition_id)
    })
    .await
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "plan_dismount worker panicked");
        format!("plan_dismount terminated abnormally: {e}")
    })?
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "plan_dismount failed");
        e.to_string()
    })
}

/// Removing a drive letter is a metadata-only operation that keeps the data, but it keeps the
/// _dangerous suffix for consistency (all write commands follow the "dangerous" convention).
#[tauri::command]
#[instrument(skip(plan), fields(disk_id = %plan.disk.id, partition_id = %plan.partition.id))]
pub async fn execute_dismount_dangerous(plan: DismountPlan) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || partition::execute_dismount(plan))
        .await
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "execute_dismount worker panicked");
            format!("execute_dismount terminated abnormally: {e}")
        })?
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "execute_dismount failed");
            e.to_string()
        })
}

/// Queries the allowed resize range for a partition. **read-only**.
/// Used to show the slider limits in the frontend form.
#[tauri::command]
#[instrument]
pub async fn get_resize_limits(
    disk_id: String,
    partition_id: String,
) -> Result<ResizeLimits, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<ResizeLimits, ParqError> {
        let disk = fetch_disk(&disk_id)?;
        partition::query_resize_limits(&disk, &partition_id)
    })
    .await
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "get_resize_limits worker panicked");
        format!("get_resize_limits terminated abnormally: {e}")
    })?
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "get_resize_limits failed");
        e.to_string()
    })
}

/// Resize-partition plan. **read-only**.
#[tauri::command]
#[instrument]
pub async fn plan_resize_partition(
    disk_id: String,
    partition_id: String,
    new_size_bytes: u64,
) -> Result<ResizePartitionPlan, String> {
    tauri::async_runtime::spawn_blocking(move || -> Result<ResizePartitionPlan, ParqError> {
        let disk = fetch_disk(&disk_id)?;
        partition::plan_resize_partition(&disk, &partition_id, new_size_bytes)
    })
    .await
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "plan_resize_partition worker panicked");
        format!("plan_resize_partition terminated abnormally: {e}")
    })?
    .map_err(|e| {
        error!(target: "parq::commands", error = %e, "plan_resize_partition failed");
        e.to_string()
    })
}

#[tauri::command]
#[instrument(skip(plan), fields(disk_id = %plan.disk.id, partition_id = %plan.partition.id))]
pub async fn execute_resize_partition_dangerous(plan: ResizePartitionPlan) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || partition::execute_resize_partition(plan))
        .await
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "execute_resize_partition worker panicked");
            format!("execute_resize_partition terminated abnormally: {e}")
        })?
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "execute_resize_partition failed");
            e.to_string()
        })
}
