// Partition operations (create / delete / resize / change label).
//
// Every function follows the 4-stage pattern: plan → validate → preview → execute.
// Write code that doesn't go through the transaction module is grounds for rejecting a PR.
//
// See docs/safety-model.md for the full safety model.

use serde::{Deserialize, Serialize};
use tracing::instrument;

use crate::disk::{Disk, FileSystemKind, Partition, PartitionStyle};
use crate::platform::powershell;
use crate::transaction::{self, BeginParams};
use crate::{fs as parq_fs, safety, ParqError, Result};

pub mod maintenance;

/// Partition size request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind", content = "value")]
pub enum SizeRequest {
    /// Exact number of bytes.
    Bytes(u64),
    /// Maximum available (PowerShell `-UseMaximumSize`).
    UseMaximum,
}

/// Plan for a `create_partition` operation. Shown to the user as a preview and used as the execute input.
///
/// `disk` is a snapshot from enumeration time and may differ from the state right before execute; execute
/// runs the guards again, so this is safe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePartitionPlan {
    pub disk: Disk,
    pub size_request: SizeRequest,
    /// Where to create the partition (bytes from the start of the disk, aligned to 1 MiB).
    /// None lets Windows pick the free space.
    #[serde(default)]
    pub offset_bytes: Option<u64>,
    pub file_system: FileSystemKind,
    pub label: Option<String>,
    /// Indicates the disk is Raw and must be initialized as GPT.
    pub initialize_as_gpt: bool,
    /// Human-readable summary (transaction log / preview).
    pub summary: String,
}

fn reload_disk(expected: &Disk) -> Result<Disk> {
    let current = crate::disk::enumerate()?
        .into_iter()
        .find(|disk| disk.id == expected.id)
        .ok_or_else(|| {
            ParqError::ValidationFailed(format!(
                "Planned disk {} is not in the list of connected disks. Please refresh",
                expected.id
            ))
        })?;
    if current.number != expected.number
        || current.serial != expected.serial
        || current.size_bytes != expected.size_bytes
        || current.model != expected.model
    {
        return Err(ParqError::ValidationFailed(
            "Disk identity changed after planning. Operation aborted, please preview again".into(),
        ));
    }
    Ok(current)
}

fn require_fresh_plan<T: PartialEq>(submitted: &T, current: &T) -> Result<()> {
    if submitted != current {
        return Err(ParqError::ValidationFailed(
            "Disk or partition state changed after preview. Refresh and preview again".into(),
        ));
    }
    Ok(())
}

/// Builds a plan to create a new partition + format on an empty disk or a disk with free space.
///
/// **read-only**. Makes no changes to the disk.
#[instrument(skip(disk), fields(disk_id = %disk.id, fs = ?file_system))]
pub fn plan_create_partition(
    disk: &Disk,
    size_request: SizeRequest,
    file_system: FileSystemKind,
    label: Option<String>,
) -> Result<CreatePartitionPlan> {
    plan_create_partition_at(disk, None, size_request, file_system, label)
}

/// Partition alignment used by Windows and modern disks.
const ALIGN_BYTES: u64 = 1024 * 1024;

/// Checks a requested start offset and returns it aligned up to 1 MiB, together with the number
/// of free bytes from there to the next partition (or the end of the disk).
/// The offset must fall in unallocated space; partitions are never overlapped.
fn free_extent_at(disk: &Disk, offset: u64) -> Result<(u64, u64)> {
    let aligned = offset.div_ceil(ALIGN_BYTES) * ALIGN_BYTES;
    let inside = |p: &crate::disk::Partition, at: u64| {
        at >= p.offset_bytes && at < p.offset_bytes.saturating_add(p.size_bytes)
    };
    if let Some(p) = disk.partitions.iter().find(|p| inside(p, aligned)) {
        return Err(ParqError::ValidationFailed(format!(
            "The requested position is inside partition #{}; pick unallocated space",
            p.index
        )));
    }
    let end = disk
        .partitions
        .iter()
        .map(|p| p.offset_bytes)
        .filter(|&start| start > aligned)
        .min()
        .unwrap_or(disk.size_bytes)
        .min(disk.size_bytes);
    if aligned >= end || end - aligned < ALIGN_BYTES {
        return Err(ParqError::ValidationFailed(
            "There isn't enough unallocated space at the requested position".into(),
        ));
    }
    Ok((aligned, end - aligned))
}

/// Like `plan_create_partition`, but at a given position (`offset`, in bytes from the start of the
/// disk). Used when the user picks a free area in the UI. **read-only**.
#[instrument(skip(disk, label), fields(disk_id = %disk.id))]
pub fn plan_create_partition_at(
    disk: &Disk,
    offset: Option<u64>,
    size_request: SizeRequest,
    file_system: FileSystemKind,
    label: Option<String>,
) -> Result<CreatePartitionPlan> {
    safety::check_disk_writable(disk)?;

    // V1 only supports FAT32 / exFAT / NTFS.
    match file_system {
        FileSystemKind::Fat32 | FileSystemKind::ExFat | FileSystemKind::Ntfs => {}
        other => {
            return Err(ParqError::ValidationFailed(format!(
                "V1 only supports FAT32 / exFAT / NTFS (requested: {other:?})"
            )))
        }
    }

    if let Some(ref l) = label {
        parq_fs::validate_label(l, file_system)?;
    }

    let initialize_as_gpt = matches!(disk.partition_style, PartitionStyle::Raw);

    if matches!(disk.partition_style, PartitionStyle::Raw) && !disk.partitions.is_empty() {
        // Raw but with partitions: inconsistent state. Refuse.
        return Err(ParqError::ValidationFailed(
            "Disk is Raw but partitions were reported (inconsistent state). Re-enumerate and try again"
                .into(),
        ));
    }

    if let SizeRequest::Bytes(b) = size_request {
        if b == 0 {
            return Err(ParqError::ValidationFailed("Partition size is 0".into()));
        }
        if b > disk.size_bytes {
            return Err(ParqError::ValidationFailed(format!(
                "Requested size ({b} B) exceeds the disk size ({} B)",
                disk.size_bytes
            )));
        }
    }

    let offset_bytes = match offset {
        None => None,
        Some(_) if initialize_as_gpt => {
            return Err(ParqError::ValidationFailed(
                "The disk isn't initialized yet; create the partition without a position".into(),
            ))
        }
        Some(o) => {
            let (aligned, free) = free_extent_at(disk, o)?;
            if let SizeRequest::Bytes(b) = size_request {
                if b > free {
                    return Err(ParqError::ValidationFailed(format!(
                        "Requested size ({}) exceeds the free space at this position ({})",
                        format_bytes(b),
                        format_bytes(free)
                    )));
                }
            }
            Some(aligned)
        }
    };

    let size_human = match size_request {
        SizeRequest::Bytes(b) => format!("{b} B"),
        SizeRequest::UseMaximum => "maximum available".into(),
    };
    let label_human = label.clone().unwrap_or_else(|| "(no label)".into());
    let position = offset_bytes
        .map(|o| format!(" at {}", format_bytes(o)))
        .unwrap_or_default();
    let summary = format!(
        "Disk #{} ({}, {}): new {} partition{} + {:?} format, label={}{}",
        disk.number,
        disk.model,
        format_bytes(disk.size_bytes),
        size_human,
        position,
        file_system,
        label_human,
        if initialize_as_gpt {
            " (includes initializing the disk as GPT)"
        } else {
            ""
        }
    );

    Ok(CreatePartitionPlan {
        disk: disk.clone(),
        size_request,
        offset_bytes,
        file_system,
        label,
        initialize_as_gpt,
        summary,
    })
}

/// Runs the result of `plan_create_partition` inside a transaction.
///
/// Steps:
/// 1. (Raw disks only) Initialize-Disk -PartitionStyle GPT
/// 2. New-Partition -DiskNumber N -Size B|UseMaximumSize -AssignDriveLetter
/// 3. fs::format_volume(drive letter, FS, label)
///
/// If any step fails, the transaction is finalized as failed and the error is propagated.
/// Partial success (e.g. 1 and 2 succeed, 3 fails) is not automatically rolled back: it is a simple
/// forward-only transaction. The user reads the log and recovers manually or retries. (Automatic cleanup considered for V2.)
#[instrument(skip(plan), fields(disk_id = %plan.disk.id))]
pub fn execute_create_partition(plan: CreatePartitionPlan) -> Result<()> {
    let current_disk = reload_disk(&plan.disk)?;
    let current_plan = plan_create_partition_at(
        &current_disk,
        plan.offset_bytes,
        plan.size_request,
        plan.file_system,
        plan.label.clone(),
    )?;
    require_fresh_plan(&plan, &current_plan)?;
    let plan = current_plan;
    // Run the disk guard once more on entry: the environment may have changed since planning.
    safety::check_disk_writable(&plan.disk)?;

    let disk_summary = format!(
        "Disk #{} {} ({}, {:?})",
        plan.disk.number,
        plan.disk.model,
        format_bytes(plan.disk.size_bytes),
        plan.disk.bus_type,
    );
    let mut txn = transaction::begin(BeginParams {
        operation: "create_partition",
        disk_id: &plan.disk.id,
        disk_summary: &disk_summary,
        plan_summary: &plan.summary,
    })?;

    let outcome = run_create_partition(&mut txn, &plan);
    match outcome {
        Ok(()) => txn.commit(),
        Err(e) => {
            let reason = e.to_string();
            // Even if finalizing the failure log itself fails, the original error takes priority.
            if let Err(re) = txn.fail(&reason) {
                tracing::warn!(
                    target: "parq::partition",
                    finalize_error = %re,
                    "Failed to finalize the failure log"
                );
            }
            Err(e)
        }
    }
}

fn run_create_partition(
    txn: &mut transaction::Transaction,
    plan: &CreatePartitionPlan,
) -> Result<()> {
    if plan.initialize_as_gpt {
        let disk_number = plan.disk.number;
        txn.run_step("initialize_disk_gpt", || {
            let script = format!(
                "Initialize-Disk -Number {disk_number} -PartitionStyle GPT -Confirm:$false"
            );
            powershell::run_command(&script).map(|_| ())
        })?;
    }

    let drive_letter = {
        let disk_number = plan.disk.number;
        let size_arg = match plan.size_request {
            SizeRequest::Bytes(b) => format!("-Size {b}"),
            SizeRequest::UseMaximum => "-UseMaximumSize".to_string(),
        };
        let offset_arg = plan
            .offset_bytes
            .map(|o| format!(" -Offset {o}"))
            .unwrap_or_default();
        txn.run_step("new_partition", move || {
            // Instead of forcing Out-String, print a single char and extract it with trim.
            let script = format!(
                "$p = New-Partition -DiskNumber {disk_number} {size_arg}{offset_arg} -AssignDriveLetter; \
                 [string]$p.DriveLetter"
            );
            let out = powershell::run_command(&script)?;
            let letter = out.stdout.trim().to_string();
            if letter.len() != 1 || !letter.chars().next().unwrap().is_ascii_alphabetic() {
                return Err(ParqError::Platform(format!(
                    "New-Partition did not return a valid drive letter: {letter:?}"
                )));
            }
            Ok(letter)
        })?
    };

    let fs = plan.file_system;
    let label = plan.label.clone();
    let dl = drive_letter.clone();
    txn.run_step("format_volume", move || {
        parq_fs::format_volume(&dl, fs, label.as_deref())
    })?;

    Ok(())
}

/// Plan for a `set_label` operation. The label is a metadata change, so it is allowed while mounted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetLabelPlan {
    pub disk: Disk,
    pub partition: Partition,
    pub new_label: String,
    pub summary: String,
}

/// Builds a plan to change a mounted partition's label to a new value. **read-only**.
#[instrument(skip(disk, new_label), fields(disk_id = %disk.id, partition_id = partition_id))]
pub fn plan_set_label(disk: &Disk, partition_id: &str, new_label: String) -> Result<SetLabelPlan> {
    let partition = disk
        .partitions
        .iter()
        .find(|p| p.id == partition_id)
        .ok_or_else(|| {
            ParqError::ValidationFailed(format!("Partition {partition_id} not found"))
        })?;

    safety::check_partition_metadata_writable(disk, partition)?;

    if partition.drive_letter.is_none() {
        return Err(ParqError::ValidationFailed(format!(
            "Partition {partition_id} has no drive letter. In V1 the label can only be changed \
             on mounted volumes (Set-Volume -DriveLetter)"
        )));
    }

    parq_fs::validate_label(&new_label, partition.file_system)?;

    let summary = format!(
        "Disk #{} ({}, {}): partition #{} ({}:) label \"{}\" → \"{}\"",
        disk.number,
        disk.model,
        format_bytes(disk.size_bytes),
        partition.index,
        partition.drive_letter.as_deref().unwrap_or(""),
        partition.label.as_deref().unwrap_or(""),
        new_label,
    );

    Ok(SetLabelPlan {
        disk: disk.clone(),
        partition: partition.clone(),
        new_label,
        summary,
    })
}

/// Runs the result of `plan_set_label` inside a transaction.
#[instrument(skip(plan), fields(disk_id = %plan.disk.id, partition_id = %plan.partition.id))]
pub fn execute_set_label(plan: SetLabelPlan) -> Result<()> {
    let current_disk = reload_disk(&plan.disk)?;
    let current_plan = plan_set_label(&current_disk, &plan.partition.id, plan.new_label.clone())?;
    require_fresh_plan(&plan, &current_plan)?;
    let plan = current_plan;
    safety::check_partition_metadata_writable(&plan.disk, &plan.partition)?;
    let drive_letter = plan
        .partition
        .drive_letter
        .clone()
        .ok_or_else(|| ParqError::ValidationFailed("Partition has no drive letter".into()))?;

    let disk_summary = format!(
        "Disk #{} {} ({}, {:?})",
        plan.disk.number,
        plan.disk.model,
        format_bytes(plan.disk.size_bytes),
        plan.disk.bus_type,
    );
    let mut txn = transaction::begin(BeginParams {
        operation: "set_label",
        disk_id: &plan.disk.id,
        disk_summary: &disk_summary,
        plan_summary: &plan.summary,
    })?;

    let fs = plan.partition.file_system;
    let new_label = plan.new_label.clone();
    let outcome = txn.run_step("set_volume_label", move || {
        parq_fs::set_volume_label(&drive_letter, fs, &new_label)
    });

    match outcome {
        Ok(()) => txn.commit(),
        Err(e) => {
            let reason = e.to_string();
            if let Err(re) = txn.fail(&reason) {
                tracing::warn!(
                    target: "parq::partition",
                    finalize_error = %re,
                    "Failed to finalize the failure log"
                );
            }
            Err(e)
        }
    }
}

/// Allowed resize range (result of PowerShell `Get-PartitionSupportedSize` + current size).
///
/// V1 only supports NTFS. min is decided by Windows based on where unmovable files (MFT, page file,
/// hibernation file, etc.) are. max is the largest size including adjacent unallocated space after the current position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResizeLimits {
    pub current_bytes: u64,
    pub min_bytes: u64,
    pub max_bytes: u64,
}

/// Queries a partition's resize limits. **read-only** (only queries Windows, no changes).
#[instrument(skip(disk), fields(disk_id = %disk.id, partition_id = partition_id))]
pub fn query_resize_limits(disk: &Disk, partition_id: &str) -> Result<ResizeLimits> {
    let partition = disk
        .partitions
        .iter()
        .find(|p| p.id == partition_id)
        .ok_or_else(|| {
            ParqError::ValidationFailed(format!("Partition {partition_id} not found"))
        })?;

    safety::check_partition_resize_writable(disk, partition)?;
    require_resizable_fs(partition.file_system)?;

    let supported = query_supported_size(disk.number, partition.index)?;
    Ok(ResizeLimits {
        current_bytes: partition.size_bytes,
        min_bytes: supported.size_min,
        max_bytes: supported.size_max,
    })
}

/// Plan for a `resize_partition` operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResizePartitionPlan {
    pub disk: Disk,
    pub partition: Partition,
    pub new_size_bytes: u64,
    pub current_size_bytes: u64,
    pub min_supported_bytes: u64,
    pub max_supported_bytes: u64,
    pub summary: String,
}

/// NTFS partition resize plan. **read-only** (Windows queries only, no disk changes).
#[instrument(skip(disk), fields(disk_id = %disk.id, partition_id = partition_id, new_size = new_size_bytes))]
pub fn plan_resize_partition(
    disk: &Disk,
    partition_id: &str,
    new_size_bytes: u64,
) -> Result<ResizePartitionPlan> {
    let partition = disk
        .partitions
        .iter()
        .find(|p| p.id == partition_id)
        .ok_or_else(|| {
            ParqError::ValidationFailed(format!("Partition {partition_id} not found"))
        })?;

    safety::check_partition_resize_writable(disk, partition)?;
    require_resizable_fs(partition.file_system)?;

    let supported = query_supported_size(disk.number, partition.index)?;
    let limits = ResizeLimits {
        current_bytes: partition.size_bytes,
        min_bytes: supported.size_min,
        max_bytes: supported.size_max,
    };
    validate_resize_size(new_size_bytes, &limits)?;

    let direction = if new_size_bytes > partition.size_bytes {
        "grow"
    } else {
        "shrink"
    };
    let summary = format!(
        "Disk #{} ({}, {}): partition #{} ({}) size {} → {} [{}] · allowed range [{} ~ {}]",
        disk.number,
        disk.model,
        format_bytes(disk.size_bytes),
        partition.index,
        partition
            .drive_letter
            .as_deref()
            .map(|d| format!("{d}:"))
            .unwrap_or_else(|| "not mounted".into()),
        format_bytes(partition.size_bytes),
        format_bytes(new_size_bytes),
        direction,
        format_bytes(limits.min_bytes),
        format_bytes(limits.max_bytes),
    );

    Ok(ResizePartitionPlan {
        disk: disk.clone(),
        partition: partition.clone(),
        new_size_bytes,
        current_size_bytes: partition.size_bytes,
        min_supported_bytes: limits.min_bytes,
        max_supported_bytes: limits.max_bytes,
        summary,
    })
}

/// Runs the result of `plan_resize_partition` inside a transaction.
///
/// Calls `Resize-Partition` via `resize_partition`, then `verify_resize` re-enumerates the actual size
/// to check it exactly matches the requested value.
#[instrument(skip(plan), fields(disk_id = %plan.disk.id, partition_id = %plan.partition.id))]
pub fn execute_resize_partition(plan: ResizePartitionPlan) -> Result<()> {
    let current_disk = reload_disk(&plan.disk)?;
    let current_plan =
        plan_resize_partition(&current_disk, &plan.partition.id, plan.new_size_bytes)?;
    require_fresh_plan(&plan, &current_plan)?;
    let plan = current_plan;
    safety::check_partition_resize_writable(&plan.disk, &plan.partition)?;
    require_resizable_fs(plan.partition.file_system)?;

    let disk_summary = format!(
        "Disk #{} {} ({}, {:?})",
        plan.disk.number,
        plan.disk.model,
        format_bytes(plan.disk.size_bytes),
        plan.disk.bus_type,
    );
    let mut txn = transaction::begin(BeginParams {
        operation: "resize_partition",
        disk_id: &plan.disk.id,
        disk_summary: &disk_summary,
        plan_summary: &plan.summary,
    })?;

    let disk_number = plan.disk.number;
    let partition_number = plan.partition.index;
    let new_size = plan.new_size_bytes;
    let expected_disk = plan.disk.clone();
    let expected_partition_id = plan.partition.id.clone();
    let outcome = (|| {
        txn.run_step("resize_partition", move || {
            let script = format!(
                "Resize-Partition -DiskNumber {disk_number} -PartitionNumber {partition_number} \
                 -Size {new_size} -Confirm:$false"
            );
            powershell::run_command(&script).map(|_| ())
        })?;
        txn.run_step("verify_resize", move || {
            let current_disk = reload_disk(&expected_disk)?;
            let current_partition = current_disk
                .partitions
                .iter()
                .find(|partition| partition.id == expected_partition_id)
                .ok_or_else(|| {
                    ParqError::ValidationFailed(
                        "Could not find the target partition again after resizing".into(),
                    )
                })?;
            if current_partition.size_bytes != new_size {
                return Err(ParqError::ValidationFailed(format!(
                    "Size verification failed after resize: actual={}, expected={new_size}",
                    current_partition.size_bytes
                )));
            }
            Ok(())
        })
    })();

    match outcome {
        Ok(()) => txn.commit(),
        Err(e) => {
            let reason = e.to_string();
            if let Err(re) = txn.fail(&reason) {
                tracing::warn!(
                    target: "parq::partition",
                    finalize_error = %re,
                    "Failed to finalize the failure log"
                );
            }
            Err(e)
        }
    }
}

fn require_resizable_fs(fs: FileSystemKind) -> Result<()> {
    match fs {
        FileSystemKind::Ntfs => Ok(()),
        other => Err(ParqError::ValidationFailed(format!(
            "V1 can only resize NTFS partitions (current file system: {other:?}). \
             Windows does not support resizing FAT32 / exFAT."
        ))),
    }
}

fn validate_resize_size(new_size_bytes: u64, limits: &ResizeLimits) -> Result<()> {
    if new_size_bytes == limits.current_bytes {
        return Err(ParqError::ValidationFailed(
            "No change: the new size equals the current size".into(),
        ));
    }
    if new_size_bytes < limits.min_bytes {
        return Err(ParqError::ValidationFailed(format!(
            "Requested size ({} B) is below the minimum size Windows allows ({} B), \
             because of where unmovable files are located (MFT / page file / hibernation, etc.)",
            new_size_bytes, limits.min_bytes
        )));
    }
    if new_size_bytes > limits.max_bytes {
        return Err(ParqError::ValidationFailed(format!(
            "Requested size ({} B) exceeds the maximum possible size ({} B): \
             not enough adjacent unallocated space after the partition",
            new_size_bytes, limits.max_bytes
        )));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct PsSupportedSize {
    #[serde(rename = "SizeMin")]
    size_min: u64,
    #[serde(rename = "SizeMax")]
    size_max: u64,
}

fn query_supported_size(disk_number: u32, partition_number: u32) -> Result<PsSupportedSize> {
    let script = format!(
        "Get-PartitionSupportedSize -DiskNumber {disk_number} -PartitionNumber \
         {partition_number} | Select-Object SizeMin, SizeMax | ConvertTo-Json -Compress"
    );
    powershell::run_json(&script)
}

/// Plan for a `dismount` operation. Only removes the drive letter; the data stays as is.
///
/// Often used as a step before destructive operations (delete / format): the V1 destructive guard
/// refuses mounted partitions, so this is how the user dismounts first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DismountPlan {
    pub disk: Disk,
    pub partition: Partition,
    pub drive_letter: String,
    pub summary: String,
}

/// Plan to remove the drive letter of a mounted partition. **read-only**.
///
/// Uses the `check_partition_metadata_writable` guard like the label change: it doesn't directly
/// damage data, so it is allowed while mounted.
#[instrument(skip(disk), fields(disk_id = %disk.id, partition_id = partition_id))]
pub fn plan_dismount(disk: &Disk, partition_id: &str) -> Result<DismountPlan> {
    let partition = disk
        .partitions
        .iter()
        .find(|p| p.id == partition_id)
        .ok_or_else(|| {
            ParqError::ValidationFailed(format!("Partition {partition_id} not found"))
        })?;

    safety::check_partition_metadata_writable(disk, partition)?;

    let drive_letter = partition.drive_letter.clone().ok_or_else(|| {
        ParqError::ValidationFailed(format!(
            "Partition {partition_id} has no drive letter (already dismounted)"
        ))
    })?;

    let summary = format!(
        "Disk #{} ({}, {}): partition #{} remove drive letter \"{}:\" (data is kept)",
        disk.number,
        disk.model,
        format_bytes(disk.size_bytes),
        partition.index,
        drive_letter,
    );

    Ok(DismountPlan {
        disk: disk.clone(),
        partition: partition.clone(),
        drive_letter,
        summary,
    })
}

/// Runs the result of `plan_dismount` inside a transaction.
#[instrument(skip(plan), fields(disk_id = %plan.disk.id, partition_id = %plan.partition.id))]
pub fn execute_dismount(plan: DismountPlan) -> Result<()> {
    let current_disk = reload_disk(&plan.disk)?;
    let current_plan = plan_dismount(&current_disk, &plan.partition.id)?;
    require_fresh_plan(&plan, &current_plan)?;
    let plan = current_plan;
    safety::check_partition_metadata_writable(&plan.disk, &plan.partition)?;

    let disk_summary = format!(
        "Disk #{} {} ({}, {:?})",
        plan.disk.number,
        plan.disk.model,
        format_bytes(plan.disk.size_bytes),
        plan.disk.bus_type,
    );
    let mut txn = transaction::begin(BeginParams {
        operation: "dismount",
        disk_id: &plan.disk.id,
        disk_summary: &disk_summary,
        plan_summary: &plan.summary,
    })?;

    let disk_number = plan.disk.number;
    let partition_number = plan.partition.index;
    let dl = plan.drive_letter.clone();
    let outcome = txn.run_step("remove_partition_access_path", move || {
        // The AccessPath is passed in "X:\" form.
        let script = format!(
            "Remove-PartitionAccessPath -DiskNumber {disk_number} -PartitionNumber \
             {partition_number} -AccessPath {} -Confirm:$false",
            powershell::quote_single(&format!("{dl}:\\"))
        );
        powershell::run_command(&script).map(|_| ())
    });

    match outcome {
        Ok(()) => txn.commit(),
        Err(e) => {
            let reason = e.to_string();
            if let Err(re) = txn.fail(&reason) {
                tracing::warn!(
                    target: "parq::partition",
                    finalize_error = %re,
                    "Failed to finalize the failure log"
                );
            }
            Err(e)
        }
    }
}

/// Plan for a `delete_partition` operation. Causes permanent data loss, so the strongest guard applies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeletePartitionPlan {
    pub disk: Disk,
    pub partition: Partition,
    /// Drive letter removed as the first step, if the partition has one.
    pub drive_letter: Option<String>,
    pub summary: String,
}

/// Delete-partition plan. **read-only**.
///
/// It must pass `check_partition_deletable`. A partition with a drive letter is allowed: execute
/// removes the letter first, in the same transaction, then deletes the partition.
#[instrument(skip(disk), fields(disk_id = %disk.id, partition_id = partition_id))]
pub fn plan_delete_partition(disk: &Disk, partition_id: &str) -> Result<DeletePartitionPlan> {
    let partition = disk
        .partitions
        .iter()
        .find(|p| p.id == partition_id)
        .ok_or_else(|| {
            ParqError::ValidationFailed(format!("Partition {partition_id} not found"))
        })?;

    safety::check_partition_deletable(disk, partition)?;

    let drive_letter = partition.drive_letter.clone();
    let letter_note = drive_letter
        .as_deref()
        .map(|l| format!(" · drive letter {l}: is removed first"))
        .unwrap_or_default();
    let summary = format!(
        "Disk #{} ({}, {}): delete partition #{} (size {}, label=\"{}\", FS={:?}){} \
         · the data on this partition will be permanently erased",
        disk.number,
        disk.model,
        format_bytes(disk.size_bytes),
        partition.index,
        format_bytes(partition.size_bytes),
        partition.label.as_deref().unwrap_or(""),
        partition.file_system,
        letter_note,
    );

    Ok(DeletePartitionPlan {
        disk: disk.clone(),
        partition: partition.clone(),
        drive_letter,
        summary,
    })
}

/// Runs the result of `plan_delete_partition` inside a transaction.
///
/// Steps: `remove_partition_access_path` (only if the partition has a drive letter), then
/// `remove_partition` (the `Remove-Partition` cmdlet). If the letter was removed but the deletion
/// fails, the data is untouched and the partition is left without a letter; the log records it.
/// If PowerShell refuses, the transaction is finalized as failed.
#[instrument(skip(plan), fields(disk_id = %plan.disk.id, partition_id = %plan.partition.id))]
pub fn execute_delete_partition(plan: DeletePartitionPlan) -> Result<()> {
    let current_disk = reload_disk(&plan.disk)?;
    let current_plan = plan_delete_partition(&current_disk, &plan.partition.id)?;
    require_fresh_plan(&plan, &current_plan)?;
    let plan = current_plan;
    safety::check_partition_deletable(&plan.disk, &plan.partition)?;

    let disk_summary = format!(
        "Disk #{} {} ({}, {:?})",
        plan.disk.number,
        plan.disk.model,
        format_bytes(plan.disk.size_bytes),
        plan.disk.bus_type,
    );
    let mut txn = transaction::begin(BeginParams {
        operation: "delete_partition",
        disk_id: &plan.disk.id,
        disk_summary: &disk_summary,
        plan_summary: &plan.summary,
    })?;

    let disk_number = plan.disk.number;
    let partition_number = plan.partition.index;
    let letter_outcome = match plan.drive_letter.clone() {
        Some(dl) => txn.run_step("remove_partition_access_path", move || {
            // The AccessPath is passed in "X:\" form.
            let script = format!(
                "Remove-PartitionAccessPath -DiskNumber {disk_number} -PartitionNumber \
                 {partition_number} -AccessPath {} -Confirm:$false",
                powershell::quote_single(&format!("{dl}:\\"))
            );
            powershell::run_command(&script).map(|_| ())
        }),
        None => Ok(()),
    };
    let outcome = letter_outcome.and_then(|()| {
        txn.run_step("remove_partition", move || {
            let script = format!(
                "Remove-Partition -DiskNumber {disk_number} -PartitionNumber {partition_number} \
             -Confirm:$false"
            );
            powershell::run_command(&script).map(|_| ())
        })
    });

    match outcome {
        Ok(()) => txn.commit(),
        Err(e) => {
            let reason = e.to_string();
            if let Err(re) = txn.fail(&reason) {
                tracing::warn!(
                    target: "parq::partition",
                    finalize_error = %re,
                    "Failed to finalize the failure log"
                );
            }
            Err(e)
        }
    }
}

/// Human-friendly byte formatting (disk sizes use the SI base-10 convention, matching `lsblk` and `Get-Disk`).
fn format_bytes(b: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut value = b as f64;
    let mut idx = 0;
    while value >= 1000.0 && idx + 1 < UNITS.len() {
        value /= 1000.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{b} B")
    } else {
        format!("{value:.1} {}", UNITS[idx])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BitLockerStatus, BusType, FileSystemKind, PartitionStyle};

    fn raw_usb_disk() -> Disk {
        Disk {
            id: "test-usb#1".into(),
            number: 1,
            model: "Test USB".into(),
            serial: Some("SN".into()),
            size_bytes: 32_000_000_000,
            bus_type: BusType::Usb,
            partition_style: PartitionStyle::Raw,
            is_removable: true,
            is_system: false,
            is_read_only: false,
            partitions: vec![],
            is_writable_v1: false,
        }
    }

    #[test]
    fn plan_creates_summary_for_raw_disk_with_gpt_init() {
        let disk = raw_usb_disk();
        let plan = plan_create_partition(
            &disk,
            SizeRequest::Bytes(1_000_000_000),
            FileSystemKind::Fat32,
            Some("MYUSB".into()),
        )
        .expect("plan");
        assert!(
            plan.initialize_as_gpt,
            "a Raw disk includes GPT initialization"
        );
        assert!(plan.summary.contains("Fat32") || plan.summary.contains("FAT32"));
        assert!(plan.summary.contains("MYUSB"));
    }

    #[test]
    fn plan_no_init_for_gpt_disk() {
        let mut disk = raw_usb_disk();
        disk.partition_style = PartitionStyle::Gpt;
        let plan =
            plan_create_partition(&disk, SizeRequest::UseMaximum, FileSystemKind::Ntfs, None)
                .expect("plan");
        assert!(!plan.initialize_as_gpt);
    }

    #[test]
    fn stale_or_modified_plan_is_rejected() {
        let disk = raw_usb_disk();
        let plan = plan_create_partition(
            &disk,
            SizeRequest::Bytes(1_000_000_000),
            FileSystemKind::Ntfs,
            Some("DATA".into()),
        )
        .expect("plan");
        assert!(require_fresh_plan(&plan, &plan).is_ok());

        let mut changed = plan.clone();
        changed.disk.size_bytes += 512;
        let err = require_fresh_plan(&plan, &changed).unwrap_err();
        assert!(err.to_string().contains("state changed"));
    }

    #[test]
    fn plan_rejects_unsupported_fs() {
        let disk = raw_usb_disk();
        let err = plan_create_partition(&disk, SizeRequest::UseMaximum, FileSystemKind::ReFs, None)
            .unwrap_err();
        assert!(matches!(err, ParqError::ValidationFailed(_)));
    }

    #[test]
    fn plan_rejects_zero_size() {
        let disk = raw_usb_disk();
        let err = plan_create_partition(&disk, SizeRequest::Bytes(0), FileSystemKind::Fat32, None)
            .unwrap_err();
        assert!(err.to_string().contains("0"));
    }

    #[test]
    fn plan_rejects_oversized_partition() {
        let disk = raw_usb_disk();
        let err = plan_create_partition(
            &disk,
            SizeRequest::Bytes(disk.size_bytes + 1),
            FileSystemKind::Fat32,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("exceeds"));
    }

    #[test]
    fn plan_rejects_label_violation() {
        let disk = raw_usb_disk();
        let err = plan_create_partition(
            &disk,
            SizeRequest::UseMaximum,
            FileSystemKind::Fat32,
            Some("123456789012".into()), // 12 chars > FAT32 max 11
        )
        .unwrap_err();
        assert!(err.to_string().contains("Label"));
    }

    #[test]
    fn plan_blocked_by_safety_for_internal_disk() {
        let _guard = crate::test_support::ENV_LOCK.lock().unwrap();
        std::env::remove_var("PARQ_DEV_ALLOW_INTERNAL_DISKS");
        let mut disk = raw_usb_disk();
        disk.bus_type = BusType::Nvme;
        disk.is_removable = false;
        let err =
            plan_create_partition(&disk, SizeRequest::UseMaximum, FileSystemKind::Fat32, None)
                .unwrap_err();
        assert!(err.to_string().contains("not external media"));
    }

    fn mounted_fat32_partition() -> Partition {
        Partition {
            id: "test-usb#1-part2".into(),
            index: 2,
            offset_bytes: 16_777_216,
            size_bytes: 1_000_000_000,
            drive_letter: Some("E".into()),
            label: Some("OLD-LABEL".into()),
            file_system: FileSystemKind::Fat32,
            is_boot: false,
            is_system: false,
            is_hidden: false,
            bitlocker_status: BitLockerStatus::NotEncrypted,
            is_in_use: true,
        }
    }

    fn usb_disk_with_partition() -> Disk {
        let mut d = raw_usb_disk();
        d.partition_style = PartitionStyle::Gpt;
        d.partitions = vec![mounted_fat32_partition()];
        d
    }

    #[test]
    fn plan_set_label_basic() {
        let disk = usb_disk_with_partition();
        let plan = plan_set_label(&disk, "test-usb#1-part2", "NEW-LABEL".into()).expect("plan");
        assert_eq!(plan.new_label, "NEW-LABEL");
        assert!(plan.summary.contains("OLD-LABEL"));
        assert!(plan.summary.contains("NEW-LABEL"));
    }

    #[test]
    fn plan_set_label_rejects_unknown_partition() {
        let disk = usb_disk_with_partition();
        let err = plan_set_label(&disk, "no-such-id", "X".into()).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn plan_set_label_rejects_unmounted_partition() {
        let mut disk = usb_disk_with_partition();
        disk.partitions[0].drive_letter = None;
        let err = plan_set_label(&disk, "test-usb#1-part2", "NEW".into()).unwrap_err();
        assert!(err.to_string().contains("drive letter"));
    }

    #[test]
    fn plan_set_label_rejects_invalid_label() {
        let disk = usb_disk_with_partition();
        // FAT32 max 11 chars
        let err =
            plan_set_label(&disk, "test-usb#1-part2", "TOO-LONG-FOR-FAT32".into()).unwrap_err();
        assert!(err.to_string().contains("Label"));
    }

    #[test]
    fn plan_set_label_rejects_boot_partition() {
        let mut disk = usb_disk_with_partition();
        disk.partitions[0].is_boot = true;
        let err = plan_set_label(&disk, "test-usb#1-part2", "X".into()).unwrap_err();
        assert!(matches!(err, ParqError::SystemPartitionProtected(_)));
    }

    #[test]
    fn plan_dismount_basic() {
        let disk = usb_disk_with_partition();
        let plan = plan_dismount(&disk, "test-usb#1-part2").expect("plan");
        assert_eq!(plan.drive_letter, "E");
        assert!(plan.summary.contains("E:"));
    }

    #[test]
    fn plan_dismount_rejects_unmounted() {
        let mut disk = usb_disk_with_partition();
        disk.partitions[0].drive_letter = None;
        disk.partitions[0].is_in_use = false;
        let err = plan_dismount(&disk, "test-usb#1-part2").unwrap_err();
        assert!(err.to_string().contains("already"));
    }

    #[test]
    fn plan_dismount_rejects_boot_partition() {
        let mut disk = usb_disk_with_partition();
        disk.partitions[0].is_boot = true;
        let err = plan_dismount(&disk, "test-usb#1-part2").unwrap_err();
        assert!(matches!(err, ParqError::SystemPartitionProtected(_)));
    }

    #[test]
    fn plan_delete_basic_unmounted() {
        let mut disk = usb_disk_with_partition();
        disk.partitions[0].drive_letter = None;
        disk.partitions[0].is_in_use = false;
        let plan = plan_delete_partition(&disk, "test-usb#1-part2").expect("plan");
        assert!(plan.summary.contains("permanently"));
        assert_eq!(plan.partition.index, 2);
    }

    #[test]
    fn plan_delete_mounted_removes_letter_first() {
        let disk = usb_disk_with_partition(); // is_in_use = true, drive_letter = E
        let plan = plan_delete_partition(&disk, "test-usb#1-part2").expect("plan");
        assert_eq!(plan.drive_letter.as_deref(), Some("E"));
        assert!(plan.summary.contains("drive letter E: is removed first"));
    }

    #[test]
    fn plan_delete_unmounted_has_no_letter_step() {
        let mut disk = usb_disk_with_partition();
        disk.partitions[0].drive_letter = None;
        disk.partitions[0].is_in_use = false;
        let plan = plan_delete_partition(&disk, "test-usb#1-part2").expect("plan");
        assert_eq!(plan.drive_letter, None);
        assert!(!plan.summary.contains("drive letter"));
    }

    #[test]
    fn plan_delete_rejects_unknown_bitlocker() {
        let mut disk = usb_disk_with_partition();
        disk.partitions[0].bitlocker_status = crate::disk::BitLockerStatus::Unknown;
        let err = plan_delete_partition(&disk, "test-usb#1-part2").unwrap_err();
        assert!(err.to_string().contains("BitLocker"));
    }

    #[test]
    fn plan_delete_rejects_boot_partition() {
        let mut disk = usb_disk_with_partition();
        disk.partitions[0].is_boot = true;
        disk.partitions[0].is_in_use = false;
        disk.partitions[0].drive_letter = None;
        let err = plan_delete_partition(&disk, "test-usb#1-part2").unwrap_err();
        assert!(matches!(err, ParqError::SystemPartitionProtected(_)));
    }

    #[test]
    fn plan_delete_rejects_unknown_partition() {
        let disk = usb_disk_with_partition();
        let err = plan_delete_partition(&disk, "no-such-id").unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn require_resizable_fs_ntfs_only() {
        assert!(require_resizable_fs(FileSystemKind::Ntfs).is_ok());
        for fs in [
            FileSystemKind::Fat32,
            FileSystemKind::ExFat,
            FileSystemKind::ReFs,
            FileSystemKind::Efi,
            FileSystemKind::Unknown,
        ] {
            let err = require_resizable_fs(fs).unwrap_err();
            assert!(err.to_string().contains("NTFS"));
        }
    }

    #[test]
    fn validate_resize_rejects_no_change() {
        let limits = ResizeLimits {
            current_bytes: 1_000_000_000,
            min_bytes: 100_000_000,
            max_bytes: 2_000_000_000,
        };
        let err = validate_resize_size(1_000_000_000, &limits).unwrap_err();
        assert!(err.to_string().contains("No change"));
    }

    #[test]
    fn validate_resize_rejects_below_min() {
        let limits = ResizeLimits {
            current_bytes: 1_000_000_000,
            min_bytes: 500_000_000,
            max_bytes: 2_000_000_000,
        };
        let err = validate_resize_size(100_000_000, &limits).unwrap_err();
        assert!(err.to_string().contains("minimum"));
    }

    #[test]
    fn validate_resize_rejects_above_max() {
        let limits = ResizeLimits {
            current_bytes: 1_000_000_000,
            min_bytes: 100_000_000,
            max_bytes: 2_000_000_000,
        };
        let err = validate_resize_size(3_000_000_000, &limits).unwrap_err();
        assert!(err.to_string().contains("maximum"));
    }

    #[test]
    fn validate_resize_accepts_within_range() {
        let limits = ResizeLimits {
            current_bytes: 1_000_000_000,
            min_bytes: 100_000_000,
            max_bytes: 2_000_000_000,
        };
        assert!(validate_resize_size(1_500_000_000, &limits).is_ok());
        assert!(validate_resize_size(500_000_000, &limits).is_ok());
        // Boundary values
        assert!(validate_resize_size(100_000_000, &limits).is_ok());
        assert!(validate_resize_size(2_000_000_000, &limits).is_ok());
    }

    #[test]
    fn format_bytes_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_000), "1.0 KB");
        assert_eq!(format_bytes(1_000_000), "1.0 MB");
        assert_eq!(format_bytes(10_000_000_000), "10.0 GB");
    }

    #[test]
    fn create_at_offset_aligns_and_checks_free_space() {
        // GPT disk, 32 GB, one 1 GB partition at 16 MiB.
        let disk = usb_disk_with_partition();
        // Free space after the partition: aligned up to 1 MiB.
        let after = 16_777_216 + 1_000_000_000;
        let plan = plan_create_partition_at(
            &disk,
            Some(after),
            SizeRequest::UseMaximum,
            FileSystemKind::Ntfs,
            None,
        )
        .expect("plan");
        let aligned = plan.offset_bytes.expect("offset");
        assert_eq!(aligned % (1024 * 1024), 0);
        assert!(aligned >= after);
        assert!(plan.summary.contains(" at "));

        // Free space before the partition: [1 MiB, 16 MiB) is 15 MiB.
        assert!(plan_create_partition_at(
            &disk,
            Some(1_048_576),
            SizeRequest::Bytes(10_000_000),
            FileSystemKind::Fat32,
            None,
        )
        .is_ok());
        let err = plan_create_partition_at(
            &disk,
            Some(1_048_576),
            SizeRequest::Bytes(100_000_000),
            FileSystemKind::Fat32,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("exceeds the free space"));
    }

    #[test]
    fn create_at_offset_rejects_inside_partition_and_raw_disk() {
        let disk = usb_disk_with_partition();
        let err = plan_create_partition_at(
            &disk,
            Some(16_777_216 + 4096),
            SizeRequest::UseMaximum,
            FileSystemKind::Ntfs,
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("inside partition #2"));

        let raw = raw_usb_disk();
        assert!(plan_create_partition_at(
            &raw,
            Some(1_048_576),
            SizeRequest::UseMaximum,
            FileSystemKind::Ntfs,
            None,
        )
        .is_err());
    }
}
