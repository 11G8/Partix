// Maintenance operations: format a partition, change its drive letter, wipe a disk,
// convert an empty disk between MBR and GPT, and read partition details.
//
// Same 4-stage pattern as the rest of `partition`: plan (read-only) → validate (safety guards)
// → preview (summary shown to the user, typed confirmation) → execute (inside a transaction,
// after re-enumerating the disk and checking the plan is still identical).

use serde::{Deserialize, Serialize};
use tracing::instrument;

use super::{format_bytes, reload_disk, require_fresh_plan};
use crate::disk::{Disk, FileSystemKind, Partition, PartitionStyle};
use crate::platform::powershell;
use crate::transaction::{self, BeginParams, Transaction};
use crate::{fs as parq_fs, safety, ParqError, Result};

/// Windows refuses to format FAT32 volumes larger than 32 GiB.
const FAT32_MAX_BYTES: u64 = 32 * 1024 * 1024 * 1024;
/// MBR can address at most 2 TiB with 512-byte sectors.
const MBR_MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024 * 1024;

fn find_partition<'a>(disk: &'a Disk, partition_id: &str) -> Result<&'a Partition> {
    disk.partitions
        .iter()
        .find(|p| p.id == partition_id)
        .ok_or_else(|| ParqError::ValidationFailed(format!("Partition {partition_id} not found")))
}

fn disk_summary(disk: &Disk) -> String {
    format!(
        "Disk #{} {} ({}, {:?})",
        disk.number,
        disk.model,
        format_bytes(disk.size_bytes),
        disk.bus_type,
    )
}

/// Commits the transaction on success; on failure records the reason and returns the original error.
fn finish(txn: Transaction, outcome: Result<()>) -> Result<()> {
    match outcome {
        Ok(()) => txn.commit(),
        Err(e) => {
            if let Err(re) = txn.fail(&e.to_string()) {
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

fn style_name(style: PartitionStyle) -> Result<&'static str> {
    match style {
        PartitionStyle::Gpt => Ok("GPT"),
        PartitionStyle::Mbr => Ok("MBR"),
        PartitionStyle::Raw => Err(ParqError::ValidationFailed(
            "The target partition style must be GPT or MBR".into(),
        )),
    }
}

fn check_style_fits(disk: &Disk, style: PartitionStyle) -> Result<()> {
    if style == PartitionStyle::Mbr && disk.size_bytes > MBR_MAX_BYTES {
        return Err(ParqError::ValidationFailed(format!(
            "MBR can't use more than 2 TiB; this disk is {}. Use GPT",
            format_bytes(disk.size_bytes)
        )));
    }
    Ok(())
}

// ===== Format =====

/// Plan for formatting an existing partition. Erases everything on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FormatPartitionPlan {
    pub disk: Disk,
    pub partition: Partition,
    pub file_system: FileSystemKind,
    pub label: Option<String>,
    pub summary: String,
}

/// Format plan. **read-only**. A drive letter is allowed: Windows dismounts the volume while formatting.
#[instrument(skip(disk, label), fields(disk_id = %disk.id, partition_id = partition_id))]
pub fn plan_format_partition(
    disk: &Disk,
    partition_id: &str,
    file_system: FileSystemKind,
    label: Option<String>,
) -> Result<FormatPartitionPlan> {
    let partition = find_partition(disk, partition_id)?;
    safety::check_partition_formattable(disk, partition)?;
    parq_fs::require_formattable_fs(file_system)?;
    if file_system == FileSystemKind::Fat32 && partition.size_bytes > FAT32_MAX_BYTES {
        return Err(ParqError::ValidationFailed(format!(
            "Windows can't format FAT32 above 32 GB; this partition is {}. Use exFAT or NTFS",
            format_bytes(partition.size_bytes)
        )));
    }
    let label = label.filter(|l| !l.is_empty());
    if let Some(l) = &label {
        parq_fs::validate_label(l, file_system)?;
    }

    let summary = format!(
        "Disk #{} ({}, {}): format partition #{}{} ({}) as {:?}, label={} \
         · everything on this partition will be permanently erased",
        disk.number,
        disk.model,
        format_bytes(disk.size_bytes),
        partition.index,
        partition
            .drive_letter
            .as_deref()
            .map(|l| format!(" ({l}:)"))
            .unwrap_or_default(),
        format_bytes(partition.size_bytes),
        file_system,
        label.as_deref().unwrap_or("(none)"),
    );

    Ok(FormatPartitionPlan {
        disk: disk.clone(),
        partition: partition.clone(),
        file_system,
        label,
        summary,
    })
}

/// Runs a format plan inside a transaction (single step `format_volume`).
#[instrument(skip(plan), fields(disk_id = %plan.disk.id, partition_id = %plan.partition.id))]
pub fn execute_format_partition(plan: FormatPartitionPlan) -> Result<()> {
    let current_disk = reload_disk(&plan.disk)?;
    let current = plan_format_partition(
        &current_disk,
        &plan.partition.id,
        plan.file_system,
        plan.label.clone(),
    )?;
    require_fresh_plan(&plan, &current)?;
    let plan = current;
    safety::check_partition_formattable(&plan.disk, &plan.partition)?;

    let mut txn = transaction::begin(BeginParams {
        operation: "format_partition",
        disk_id: &plan.disk.id,
        disk_summary: &disk_summary(&plan.disk),
        plan_summary: &plan.summary,
    })?;
    let (disk_number, partition_number) = (plan.disk.number, plan.partition.index);
    let (fs, label) = (plan.file_system, plan.label.clone());
    let outcome = txn.run_step("format_volume", move || {
        parq_fs::format_partition(disk_number, partition_number, fs, label.as_deref())
    });
    finish(txn, outcome)
}

// ===== Drive letter =====

/// Plan for assigning or changing a partition's drive letter. Data is not touched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetDriveLetterPlan {
    pub disk: Disk,
    pub partition: Partition,
    pub new_letter: String,
    pub summary: String,
}

/// Drive letter plan. **read-only**. `used_letters` are the letters already taken on this
/// computer (all disks, network drives, optical drives); see `fs::used_drive_letters`.
#[instrument(skip(disk, used_letters), fields(disk_id = %disk.id, partition_id = partition_id))]
pub fn plan_set_drive_letter(
    disk: &Disk,
    partition_id: &str,
    new_letter: &str,
    used_letters: &[char],
) -> Result<SetDriveLetterPlan> {
    let partition = find_partition(disk, partition_id)?;
    safety::check_partition_metadata_writable(disk, partition)?;

    let letter = parq_fs::parse_assignable_letter(new_letter)?;
    let current = partition
        .drive_letter
        .as_deref()
        .and_then(|l| l.chars().next())
        .map(|c| c.to_ascii_uppercase());
    if current == Some(letter) {
        return Err(ParqError::ValidationFailed(format!(
            "No change: the partition already uses {letter}:"
        )));
    }
    if used_letters
        .iter()
        .any(|u| u.to_ascii_uppercase() == letter)
    {
        return Err(ParqError::ValidationFailed(format!(
            "Drive letter {letter}: is already in use"
        )));
    }

    let change = match current {
        Some(c) => format!("change drive letter {c}: → {letter}:"),
        None => format!("assign drive letter {letter}:"),
    };
    let summary = format!(
        "Disk #{} ({}, {}): partition #{} ({}) {change} · data is kept",
        disk.number,
        disk.model,
        format_bytes(disk.size_bytes),
        partition.index,
        format_bytes(partition.size_bytes),
    );

    Ok(SetDriveLetterPlan {
        disk: disk.clone(),
        partition: partition.clone(),
        new_letter: letter.to_string(),
        summary,
    })
}

/// Runs a drive letter plan inside a transaction.
///
/// Changing a letter: `Set-Partition -NewDriveLetter`. Assigning one to a partition without a letter:
/// `Add-PartitionAccessPath`, which also works for partitions that don't have a volume yet.
#[instrument(skip(plan), fields(disk_id = %plan.disk.id, partition_id = %plan.partition.id))]
pub fn execute_set_drive_letter(plan: SetDriveLetterPlan) -> Result<()> {
    let current_disk = reload_disk(&plan.disk)?;
    let used = parq_fs::used_drive_letters()?;
    let current =
        plan_set_drive_letter(&current_disk, &plan.partition.id, &plan.new_letter, &used)?;
    require_fresh_plan(&plan, &current)?;
    let plan = current;
    safety::check_partition_metadata_writable(&plan.disk, &plan.partition)?;

    let mut txn = transaction::begin(BeginParams {
        operation: "set_drive_letter",
        disk_id: &plan.disk.id,
        disk_summary: &disk_summary(&plan.disk),
        plan_summary: &plan.summary,
    })?;
    let (disk_number, partition_number) = (plan.disk.number, plan.partition.index);
    let letter = plan.new_letter.clone();
    let has_letter = plan.partition.drive_letter.is_some();
    let outcome = txn.run_step("set_drive_letter", move || {
        let script = if has_letter {
            format!(
                "Set-Partition -DiskNumber {disk_number} -PartitionNumber {partition_number} \
                 -NewDriveLetter {letter}"
            )
        } else {
            format!(
                "Add-PartitionAccessPath -DiskNumber {disk_number} -PartitionNumber \
                 {partition_number} -AccessPath {}",
                powershell::quote_single(&format!("{letter}:\\"))
            )
        };
        powershell::run_command(&script).map(|_| ())
    });
    finish(txn, outcome)
}

// ===== Wipe disk =====

/// Plan for wiping a whole disk (every partition) and initializing it with a partition style.
///
/// A quick wipe only removes the partition table: the old data is still on the disk and recovery
/// tools can find it. A secure wipe (`secure = true`) overwrites every sector with zeros
/// (`diskpart clean all`), so the data can't be recovered with software. It takes a long time
/// (roughly the time to write the whole disk).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WipeDiskPlan {
    pub disk: Disk,
    pub partition_style: PartitionStyle,
    pub secure: bool,
    pub summary: String,
}

/// Wipe plan. **read-only**. Only the disk guard applies (system disk, internal disk, read-only):
/// every partition on the disk is destroyed, mounted or not.
#[instrument(skip(disk), fields(disk_id = %disk.id))]
pub fn plan_wipe_disk(
    disk: &Disk,
    partition_style: PartitionStyle,
    secure: bool,
) -> Result<WipeDiskPlan> {
    safety::check_disk_writable(disk)?;
    if let Some(p) = disk.partitions.iter().find(|p| p.is_boot || p.is_system) {
        return Err(ParqError::SystemPartitionProtected(format!(
            "Partition {} is a boot/system partition; this disk can't be wiped",
            p.id
        )));
    }
    let style = style_name(partition_style)?;
    check_style_fits(disk, partition_style)?;

    let method = if secure {
        "SECURE wipe: overwrite every sector with zeros (data can't be recovered; this takes a long time)"
    } else {
        "quick wipe: remove all partitions (recovery tools could still find old data)"
    };
    let summary = format!(
        "Disk #{} ({}, {}): {method}, then initialize it as {style} \
         · all {} partition(s) and everything on this disk will be permanently erased",
        disk.number,
        disk.model,
        format_bytes(disk.size_bytes),
        disk.partitions.len(),
    );
    Ok(WipeDiskPlan {
        disk: disk.clone(),
        partition_style,
        secure,
        summary,
    })
}

/// Runs a wipe plan, then `initialize_disk`:
/// - quick: `clear_disk` (skipped if the disk is already RAW);
/// - secure: `secure_erase` (`diskpart clean all`, always, even on a RAW disk, since old data
///   may still be there).
#[instrument(skip(plan), fields(disk_id = %plan.disk.id))]
pub fn execute_wipe_disk(plan: WipeDiskPlan) -> Result<()> {
    let current_disk = reload_disk(&plan.disk)?;
    let current = plan_wipe_disk(&current_disk, plan.partition_style, plan.secure)?;
    require_fresh_plan(&plan, &current)?;
    let plan = current;
    safety::check_disk_writable(&plan.disk)?;

    let mut txn = transaction::begin(BeginParams {
        operation: "wipe_disk",
        disk_id: &plan.disk.id,
        disk_summary: &disk_summary(&plan.disk),
        plan_summary: &plan.summary,
    })?;
    let disk_number = plan.disk.number;
    let style = style_name(plan.partition_style)?;
    let clear = if plan.secure {
        let script = secure_erase_script(&plan.disk);
        txn.run_step("secure_erase", move || {
            powershell::run_command(&script).map(|_| ())
        })
    } else if plan.disk.partition_style == PartitionStyle::Raw {
        Ok(())
    } else {
        txn.run_step("clear_disk", move || {
            let script =
                format!("Clear-Disk -Number {disk_number} -RemoveData -RemoveOEM -Confirm:$false");
            powershell::run_command(&script).map(|_| ())
        })
    };
    let outcome = clear.and_then(|()| {
        txn.run_step("initialize_disk", move || {
            // Refresh Windows' view first: diskpart changes aren't always seen by the Storage module.
            let script = format!(
                "Update-HostStorageCache; \
                 Initialize-Disk -Number {disk_number} -PartitionStyle {style}"
            );
            powershell::run_command(&script).map(|_| ())
        })
    });
    finish(txn, outcome)
}

/// PowerShell script for a secure erase of the whole disk with `diskpart clean all`, which writes
/// zeros to every sector. Right before running diskpart it re-checks that disk number N is still the
/// same disk (model + size): disk numbers can change if drives are plugged in or out, and diskpart
/// only knows numbers. diskpart reads its commands from a temporary script file.
fn secure_erase_script(disk: &Disk) -> String {
    let n = disk.number;
    format!(
        "$d = Get-Disk -Number {n} -ErrorAction Stop; \
         if ($d.Size -ne {size} -or ([string]$d.Model).Trim() -ne {model}) {{ \
           throw 'Disk {n} is not the planned disk anymore (model or size changed). Secure wipe aborted, nothing was written.' }}; \
         if ($d.IsSystem -or $d.IsBoot) {{ throw 'Disk {n} is a system/boot disk. Secure wipe aborted.' }}; \
         $f = [System.IO.Path]::GetTempFileName(); \
         try {{ \
           Set-Content -LiteralPath $f -Value \"select disk {n}`r`nclean all\" -Encoding Ascii; \
           $out = diskpart.exe /s $f; \
           if ($LASTEXITCODE -ne 0) {{ throw \"diskpart failed (exit $LASTEXITCODE): $($out -join ' ')\" }} \
         }} finally {{ Remove-Item -LiteralPath $f -ErrorAction SilentlyContinue }}",
        size = disk.size_bytes,
        model = powershell::quote_single(&disk.model),
    )
}

// ===== Convert MBR <-> GPT =====

/// Plan for converting an empty disk to another partition style (or initializing a RAW disk).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertDiskPlan {
    pub disk: Disk,
    pub target_style: PartitionStyle,
    pub summary: String,
}

/// Conversion plan. **read-only**. Only empty disks: converting with partitions on it would
/// require rewriting them, which Windows' tools don't do without data loss.
#[instrument(skip(disk), fields(disk_id = %disk.id))]
pub fn plan_convert_disk(disk: &Disk, target_style: PartitionStyle) -> Result<ConvertDiskPlan> {
    safety::check_disk_writable(disk)?;
    let target = style_name(target_style)?;
    if disk.partition_style == target_style {
        return Err(ParqError::ValidationFailed(format!(
            "No change: the disk is already {target}"
        )));
    }
    if !disk.partitions.is_empty() {
        return Err(ParqError::ValidationFailed(format!(
            "The disk still has {} partition(s). Delete them first, or use Wipe disk",
            disk.partitions.len()
        )));
    }
    check_style_fits(disk, target_style)?;

    let action = if disk.partition_style == PartitionStyle::Raw {
        format!("initialize the empty disk as {target}")
    } else {
        format!(
            "convert the empty disk {:?} → {target}",
            disk.partition_style
        )
    };
    let summary = format!(
        "Disk #{} ({}, {}): {action}",
        disk.number,
        disk.model,
        format_bytes(disk.size_bytes),
    );
    Ok(ConvertDiskPlan {
        disk: disk.clone(),
        target_style,
        summary,
    })
}

/// Runs a conversion plan: `Initialize-Disk` for a RAW disk, `Set-Disk -PartitionStyle` otherwise.
#[instrument(skip(plan), fields(disk_id = %plan.disk.id))]
pub fn execute_convert_disk(plan: ConvertDiskPlan) -> Result<()> {
    let current_disk = reload_disk(&plan.disk)?;
    let current = plan_convert_disk(&current_disk, plan.target_style)?;
    require_fresh_plan(&plan, &current)?;
    let plan = current;
    safety::check_disk_writable(&plan.disk)?;

    let mut txn = transaction::begin(BeginParams {
        operation: "convert_disk",
        disk_id: &plan.disk.id,
        disk_summary: &disk_summary(&plan.disk),
        plan_summary: &plan.summary,
    })?;
    let disk_number = plan.disk.number;
    let style = style_name(plan.target_style)?;
    let is_raw = plan.disk.partition_style == PartitionStyle::Raw;
    let outcome = txn.run_step("set_partition_style", move || {
        let script = if is_raw {
            format!("Initialize-Disk -Number {disk_number} -PartitionStyle {style}")
        } else {
            format!("Set-Disk -Number {disk_number} -PartitionStyle {style}")
        };
        powershell::run_command(&script).map(|_| ())
    });
    finish(txn, outcome)
}

// ===== Properties (read-only) =====

/// Extra details for the properties dialog. Every field is optional: partitions without a
/// volume (no file system) have no usage figures.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartitionDetails {
    /// Windows partition type, e.g. "Basic", "System", "Reserved", "Recovery", "IFS".
    pub partition_type: Option<String>,
    pub gpt_type: Option<String>,
    pub mbr_type: Option<u32>,
    pub volume_size_bytes: Option<u64>,
    pub free_bytes: Option<u64>,
    pub health_status: Option<String>,
}

/// Queries Windows for a partition's type and usage. **read-only**.
#[instrument]
pub fn get_partition_details(disk_number: u32, partition_number: u32) -> Result<PartitionDetails> {
    #[derive(Deserialize)]
    #[serde(rename_all = "PascalCase")]
    struct Raw {
        #[serde(rename = "PartType")]
        part_type: Option<String>,
        gpt_type: Option<String>,
        mbr_type: Option<u32>,
        size: Option<u64>,
        size_remaining: Option<u64>,
        health_status: Option<String>,
    }
    let script = format!(
        "$p = Get-Partition -DiskNumber {disk_number} -PartitionNumber {partition_number} \
         -ErrorAction Stop; \
         $v = $p | Get-Volume -ErrorAction SilentlyContinue; \
         [pscustomobject]@{{ PartType = [string]$p.Type; GptType = $p.GptType; \
         MbrType = $p.MbrType; Size = $v.Size; SizeRemaining = $v.SizeRemaining; \
         HealthStatus = [string]$v.HealthStatus }} | ConvertTo-Json -Compress"
    );
    let raw: Raw = powershell::run_json(&script)?;
    let non_empty = |s: Option<String>| s.filter(|s| !s.is_empty());
    Ok(PartitionDetails {
        partition_type: non_empty(raw.part_type),
        gpt_type: non_empty(raw.gpt_type),
        mbr_type: raw.mbr_type,
        volume_size_bytes: raw.size,
        free_bytes: raw.size_remaining,
        health_status: non_empty(raw.health_status),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BitLockerStatus, BusType};

    fn usb_disk() -> Disk {
        Disk {
            id: "test-usb#1".into(),
            number: 1,
            model: "Test USB".into(),
            serial: Some("SN1".into()),
            size_bytes: 64_000_000_000,
            bus_type: BusType::Usb,
            partition_style: PartitionStyle::Gpt,
            is_removable: true,
            is_system: false,
            is_read_only: false,
            partitions: vec![Partition {
                id: "test-usb#1-part2".into(),
                index: 2,
                offset_bytes: 1_048_576,
                size_bytes: 16_000_000_000,
                drive_letter: Some("E".into()),
                label: Some("DATA".into()),
                file_system: FileSystemKind::Ntfs,
                is_boot: false,
                is_system: false,
                is_hidden: false,
                bitlocker_status: BitLockerStatus::NotEncrypted,
                is_in_use: true,
            }],
            is_writable_v1: true,
        }
    }

    const PART: &str = "test-usb#1-part2";

    #[test]
    fn format_plan_allows_mounted_and_mentions_erase() {
        let plan =
            plan_format_partition(&usb_disk(), PART, FileSystemKind::ExFat, Some("NEW".into()))
                .expect("plan");
        assert_eq!(plan.file_system, FileSystemKind::ExFat);
        assert!(plan.summary.contains("permanently erased"));
    }

    #[test]
    fn format_plan_rejects_big_fat32() {
        let mut disk = usb_disk();
        disk.partitions[0].size_bytes = 40 * 1024 * 1024 * 1024;
        let err = plan_format_partition(&disk, PART, FileSystemKind::Fat32, None).unwrap_err();
        assert!(err.to_string().contains("32 GB"));
    }

    #[test]
    fn format_plan_rejects_unsupported_fs_and_bad_label() {
        assert!(plan_format_partition(&usb_disk(), PART, FileSystemKind::ReFs, None).is_err());
        let err = plan_format_partition(
            &usb_disk(),
            PART,
            FileSystemKind::Fat32,
            Some("WAY TOO LONG LABEL".into()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Label"));
    }

    #[test]
    fn format_plan_rejects_unknown_bitlocker() {
        let mut disk = usb_disk();
        disk.partitions[0].bitlocker_status = BitLockerStatus::Unknown;
        assert!(plan_format_partition(&disk, PART, FileSystemKind::Ntfs, None).is_err());
    }

    #[test]
    fn drive_letter_plan_change_and_assign() {
        let plan = plan_set_drive_letter(&usb_disk(), PART, "g", &['C', 'E']).expect("plan");
        assert_eq!(plan.new_letter, "G");
        assert!(plan.summary.contains("E: → G:"));

        let mut disk = usb_disk();
        disk.partitions[0].drive_letter = None;
        let plan = plan_set_drive_letter(&disk, PART, "G", &['C']).expect("plan");
        assert!(plan.summary.contains("assign drive letter G:"));
    }

    #[test]
    fn drive_letter_plan_rejects_taken_same_and_invalid() {
        let disk = usb_disk();
        assert!(plan_set_drive_letter(&disk, PART, "D", &['C', 'D'])
            .unwrap_err()
            .to_string()
            .contains("already in use"));
        assert!(plan_set_drive_letter(&disk, PART, "E", &['C'])
            .unwrap_err()
            .to_string()
            .contains("No change"));
        for bad in ["A", "B", "1", "EF", ""] {
            assert!(
                plan_set_drive_letter(&disk, PART, bad, &[]).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn wipe_plan_and_guards() {
        let plan = plan_wipe_disk(&usb_disk(), PartitionStyle::Mbr, false).expect("plan");
        assert!(plan.summary.contains("initialize it as MBR"));
        assert!(plan.summary.contains("quick wipe"));
        assert!(!plan.secure);
        assert!(plan_wipe_disk(&usb_disk(), PartitionStyle::Raw, false).is_err());

        let mut system = usb_disk();
        system.is_system = true;
        assert!(plan_wipe_disk(&system, PartitionStyle::Gpt, true).is_err());

        let mut huge = usb_disk();
        huge.size_bytes = 3 * 1024 * 1024 * 1024 * 1024;
        assert!(plan_wipe_disk(&huge, PartitionStyle::Mbr, false)
            .unwrap_err()
            .to_string()
            .contains("2 TiB"));
    }

    #[test]
    fn secure_wipe_plan_and_script() {
        let plan = plan_wipe_disk(&usb_disk(), PartitionStyle::Gpt, true).expect("plan");
        assert!(plan.secure);
        assert!(plan.summary.contains("SECURE wipe"));

        let script = secure_erase_script(&usb_disk());
        // Targets the right disk, re-checks its identity first, and wipes every sector.
        assert!(script.contains("Get-Disk -Number 1 "));
        assert!(script.contains("$d.Size -ne 64000000000"));
        assert!(script.contains("-ne 'Test USB'"));
        assert!(script.contains("select disk 1"));
        assert!(script.contains("clean all"));
        assert!(
            script.find("throw 'Disk 1 is not").unwrap() < script.find("diskpart.exe").unwrap()
        );
    }

    #[test]
    fn convert_plan_requires_empty_disk() {
        let err = plan_convert_disk(&usb_disk(), PartitionStyle::Mbr).unwrap_err();
        assert!(err.to_string().contains("Wipe disk"));

        let mut empty = usb_disk();
        empty.partitions.clear();
        let plan = plan_convert_disk(&empty, PartitionStyle::Mbr).expect("plan");
        assert!(plan.summary.contains("convert the empty disk Gpt → MBR"));
        assert!(plan_convert_disk(&empty, PartitionStyle::Gpt)
            .unwrap_err()
            .to_string()
            .contains("already"));

        empty.partition_style = PartitionStyle::Raw;
        let plan = plan_convert_disk(&empty, PartitionStyle::Gpt).expect("plan");
        assert!(plan.summary.contains("initialize the empty disk as GPT"));
    }
}
