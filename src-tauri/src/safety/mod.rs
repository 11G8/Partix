// Safety guards / validation logic.
//
// V1 policy: see docs/safety-model.md.
// - Writes are only allowed on external media (USB/SD/MMC/IEEE1394 or IsRemovable)
// - On the system disk, the only exception is online Windows resize of the running boot NTFS volume
// - Destructive operations (format/delete) are only allowed on dismounted partitions
// - V1 must never get a user-facing bypass flag (--force, etc.)
//
// Dev-only bypass: if the PARQ_DEV_ALLOW_INTERNAL_DISKS=1 environment variable is set, only the bus-type
// guard for non-external disks is bypassed (system/read-only/boot/system-partition guards still apply).
// This is only for dev environments like NVMe inside a VM / VHDs; the env var name is deliberately long
// so a regular user can't turn it on by accident. Never expose it in the UI.
//
// This module is read-only: it never writes anything to disk.

use tracing::{instrument, warn};

use crate::disk::{BitLockerStatus, Disk, FileSystemKind, Partition};
use crate::{ParqError, Result};

const DEV_BYPASS_ENV: &str = "PARQ_DEV_ALLOW_INTERNAL_DISKS";

/// Alpha gate environment variable for V2 destructive features (partition move / raw write). docs/v2-charter.md §3-1·§5.
const V2_DESTRUCTIVE_ENV: &str = "PARQ_ENABLE_V2_DESTRUCTIVE";
const OFFLINE_SYSTEM_MOVE_ENV: &str = "PARQ_ENABLE_OFFLINE_SYSTEM_MOVE";

fn env_enabled(name: &str) -> bool {
    std::env::var(name)
        .map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Checks whether the dev-only bus-type guard bypass is enabled via the environment variable.
/// Enabled if "1" or "true" (case-insensitive). Disabled otherwise.
fn dev_bypass_enabled() -> bool {
    env_enabled(DEV_BYPASS_ENV)
}

#[must_use]
pub fn is_windows_pe() -> bool {
    #[cfg(windows)]
    {
        let system_drive_is_x = std::env::var("SystemDrive")
            .map(|drive| drive.eq_ignore_ascii_case("X:"))
            .unwrap_or(false);
        let winpe_binary = std::path::Path::new(r"X:\Windows\System32\wpeutil.exe").is_file();
        let mini_nt_key = std::process::Command::new("reg.exe")
            .args(["query", r"HKLM\SYSTEM\CurrentControlSet\Control\MiniNT"])
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false);
        system_drive_is_x && winpe_binary && mini_nt_key
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[must_use]
pub fn offline_system_move_enabled() -> bool {
    env_enabled(OFFLINE_SYSTEM_MOVE_ENV) && is_windows_pe()
}

pub fn require_offline_system_move() -> Result<()> {
    require_v2_destructive()?;
    if !offline_system_move_enabled() {
        return Err(ParqError::ValidationFailed(format!(
            "Offline system move is only allowed in real Windows PE with {OFFLINE_SYSTEM_MOVE_ENV}=1 set"
        )));
    }
    Ok(())
}

/// V1 external-media allowlist.
///
/// Only disks whose BusType is USB/SD/MMC/IEEE1394, or that MSFT_Disk reports as IsRemovable=true, pass.
/// Internal SATA/NVMe will be added after V2 with separate validation.
#[must_use]
pub fn is_external_media(disk: &Disk) -> bool {
    disk.bus_type.is_removable_class() || disk.is_removable
}

/// Checks whether the disk itself passes the V1 write allowlist.
///
/// Refused when:
/// 1. It is the system disk (`MSFT_Disk.IsSystem` or `IsBoot`)
/// 2. The disk is marked read-only
/// 3. It is not external media
///
/// The primary guard for every destructive operation. Lower-level checks (`check_partition_*`) call this function.
#[instrument(skip(disk), fields(disk_id = %disk.id, disk_number = disk.number))]
pub fn check_disk_writable(disk: &Disk) -> Result<()> {
    let offline_system_move = offline_system_move_enabled();
    if disk.is_system && !offline_system_move {
        return Err(ParqError::SystemPartitionProtected(format!(
            "Disk {} ({}) is the system disk: blocked in V1",
            disk.number, disk.model
        )));
    }
    if disk.is_read_only {
        return Err(ParqError::ValidationFailed(format!(
            "Disk {} ({}) is in read-only mode",
            disk.number, disk.model
        )));
    }
    if !is_external_media(disk) {
        if offline_system_move {
            warn!(
                target: "parq::safety",
                disk_id = %disk.id,
                bus_type = ?disk.bus_type,
                is_system = disk.is_system,
                "Windows PE offline system move gate enabled: bypassing the internal/system disk guard"
            );
            return Ok(());
        }
        if dev_bypass_enabled() {
            warn!(
                target: "parq::safety",
                disk_id = %disk.id,
                bus_type = ?disk.bus_type,
                "{DEV_BYPASS_ENV} enabled: bypassing the bus-type guard (system/read-only guards still apply)"
            );
            return Ok(());
        }
        return Err(ParqError::ValidationFailed(format!(
            "Disk {} ({}) is not external media. V1 only supports USB/SD/MMC/IEEE1394 or \
             removable disks (BusType={:?})",
            disk.number, disk.model, disk.bus_type
        )));
    }
    Ok(())
}

/// Checks whether changing a partition's metadata (label change, etc.) is allowed.
///
/// `check_disk_writable` + blocks boot/system partitions. Mounted partitions are allowed: for operations that
/// don't directly damage data (e.g. PowerShell `Set-Volume -NewFileSystemLabel`).
#[instrument(skip(disk, partition), fields(disk_id = %disk.id, partition_id = %partition.id))]
pub fn check_partition_metadata_writable(disk: &Disk, partition: &Partition) -> Result<()> {
    check_disk_writable(disk)?;
    if partition.is_boot {
        return Err(ParqError::SystemPartitionProtected(format!(
            "Partition {} is the boot partition",
            partition.id
        )));
    }
    if partition.is_system {
        return Err(ParqError::SystemPartitionProtected(format!(
            "Partition {} has the system flag set",
            partition.id
        )));
    }
    check_bitlocker_writable(partition)
}

fn check_bitlocker_writable(partition: &Partition) -> Result<()> {
    match partition.bitlocker_status {
        BitLockerStatus::NotEncrypted => {}
        BitLockerStatus::Encrypted => {
            return Err(ParqError::ValidationFailed(format!(
            "Partition {} is BitLocker encrypted. Fully turn off protection and try again",
            partition.id
        )))
        }
        BitLockerStatus::Unknown => {
            return Err(ParqError::ValidationFailed(format!(
                "Could not determine the BitLocker status of partition {}, so writes are blocked for safety",
                partition.id
            )))
        }
    }
    Ok(())
}

/// Guard dedicated to NTFS resize.
///
/// Regular partitions require dismounting, per the existing V1 policy. On the system disk, the only exception is
/// the online resize of the running boot NTFS partition, which Windows officially supports. Other system disk
/// partitions such as EFI/MSR/Recovery, and BitLocker volumes, stay blocked.
#[instrument(skip(disk, partition), fields(disk_id = %disk.id, partition_id = %partition.id))]
pub fn check_partition_resize_writable(disk: &Disk, partition: &Partition) -> Result<()> {
    if !disk.is_system {
        return check_partition_destructive(disk, partition);
    }
    if disk.is_read_only {
        return Err(ParqError::ValidationFailed(format!(
            "System disk {} ({}) is in read-only mode",
            disk.number, disk.model
        )));
    }
    if !partition.is_boot
        || partition.is_system
        || partition.drive_letter.is_none()
        || partition.file_system != FileSystemKind::Ntfs
    {
        return Err(ParqError::SystemPartitionProtected(format!(
            "On the system disk only the currently booted NTFS volume can be resized online: {}",
            partition.id
        )));
    }
    check_bitlocker_writable(partition)
}

/// Checks whether operations that destroy a partition's data (format / delete / resize) are allowed.
///
/// `check_partition_metadata_writable` + requires dismount.
/// Instead of scanning active handles, V1 treats "has a drive letter = in use".
/// A stricter handle scan will be added in V2.
#[instrument(skip(disk, partition), fields(disk_id = %disk.id, partition_id = %partition.id))]
pub fn check_partition_destructive(disk: &Disk, partition: &Partition) -> Result<()> {
    check_partition_metadata_writable(disk, partition)?;
    if partition.is_in_use {
        return Err(ParqError::ValidationFailed(format!(
            "Partition {} is currently mounted and in use. Dismount it and try again",
            partition.id
        )));
    }
    Ok(())
}

/// Checks whether a partition may be formatted.
///
/// Like deletion, a drive letter is allowed: `Format-Volume` dismounts the volume itself while it
/// formats. Boot/system partitions, BitLocker and the disk guards still apply.
#[instrument(skip(disk, partition), fields(disk_id = %disk.id, partition_id = %partition.id))]
pub fn check_partition_formattable(disk: &Disk, partition: &Partition) -> Result<()> {
    check_partition_metadata_writable(disk, partition)
}

/// Checks whether a partition may be deleted.
///
/// Same as `check_partition_destructive` except that a drive letter is allowed: deletion removes
/// the drive letter itself as the first step of the same transaction, so the user doesn't have to
/// dismount separately. Boot/system partitions, BitLocker and the disk guards still apply.
#[instrument(skip(disk, partition), fields(disk_id = %disk.id, partition_id = %partition.id))]
pub fn check_partition_deletable(disk: &Disk, partition: &Partition) -> Result<()> {
    check_partition_metadata_writable(disk, partition)
}

#[instrument(skip(disk, partition), fields(disk_id = %disk.id, partition_id = %partition.id))]
pub fn check_partition_offline_system_move(disk: &Disk, partition: &Partition) -> Result<()> {
    check_partition_offline_system_move_lockable(disk, partition)?;
    if partition.is_in_use {
        return Err(ParqError::ValidationFailed(format!(
            "Offline move target {} is mounted. Remove its drive letter/access path",
            partition.id
        )));
    }
    Ok(())
}

#[instrument(skip(disk, partition), fields(disk_id = %disk.id, partition_id = %partition.id))]
pub fn check_partition_offline_system_move_lockable(
    disk: &Disk,
    partition: &Partition,
) -> Result<()> {
    require_offline_system_move()?;
    if disk.partition_style != crate::disk::PartitionStyle::Gpt {
        return Err(ParqError::ValidationFailed(
            "Offline Windows partition move only supports GPT disks".into(),
        ));
    }
    check_disk_writable(disk)?;
    if partition.is_boot || partition.is_system {
        return Err(ParqError::SystemPartitionProtected(format!(
            "The current WinPE boot/system partition cannot be moved: {}",
            partition.id
        )));
    }
    if !matches!(
        partition.file_system,
        FileSystemKind::Ntfs | FileSystemKind::Unknown
    ) {
        return Err(ParqError::ValidationFailed(
            "The offline Windows move target must be NTFS".into(),
        ));
    }
    check_bitlocker_writable(partition)
}

/// Whether the V2 destructive alpha gate is on. True only when `PARQ_ENABLE_V2_DESTRUCTIVE` is "1" or
/// "true" (case-insensitive). docs/v2-charter.md §3-1·§5.
///
/// **No effect at all on V1 features**: this gate only decides the V2 partition move / raw write paths.
/// Never expose it in the UI (charter §3-1: prevents accidental activation). Independent of `PARQ_DEV_ALLOW_INTERNAL_DISKS`.
#[must_use]
pub fn v2_enabled() -> bool {
    env_enabled(V2_DESTRUCTIVE_ENV)
}

/// Entry guard for V2 destructive paths. Refuses immediately when the gate is off.
///
/// Every V2 partition move / raw write command must pass this function before doing real work
/// (charter §3-1). No bypass flag is provided (charter §2 non-goal).
#[instrument]
pub fn require_v2_destructive() -> Result<()> {
    if !v2_enabled() {
        warn!(
            target: "parq::safety",
            "V2 destructive request rejected: {V2_DESTRUCTIVE_ENV} not set (alpha gate)"
        );
        return Err(ParqError::ValidationFailed(format!(
            "V2 destructive features are disabled. Set the {V2_DESTRUCTIVE_ENV}=1 \
             environment variable to enable them (alpha gate)"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::{BusType, FileSystemKind, PartitionStyle};
    use crate::test_support::ENV_LOCK;

    fn make_disk(bus_type: BusType) -> Disk {
        Disk {
            id: "disk-test".into(),
            number: 1,
            model: "Test Disk".into(),
            serial: Some("SN".into()),
            size_bytes: 32_000_000_000,
            bus_type,
            partition_style: PartitionStyle::Mbr,
            is_removable: false,
            is_system: false,
            is_read_only: false,
            partitions: vec![],
            is_writable_v1: false,
        }
    }

    fn make_partition() -> Partition {
        Partition {
            id: "disk1-part1".into(),
            index: 1,
            offset_bytes: 1_048_576,
            size_bytes: 1_000_000_000,
            drive_letter: Some("E".into()),
            label: None,
            file_system: FileSystemKind::ExFat,
            is_boot: false,
            is_system: false,
            is_hidden: false,
            bitlocker_status: BitLockerStatus::NotEncrypted,
            is_in_use: true,
        }
    }

    #[test]
    fn external_media_usb_sd_mmc_ieee1394_pass() {
        for bus in [BusType::Usb, BusType::Sd, BusType::Mmc, BusType::Ieee1394] {
            assert!(
                is_external_media(&make_disk(bus)),
                "{bus:?} should be external"
            );
        }
    }

    #[test]
    fn external_media_internal_buses_fail() {
        for bus in [BusType::Sata, BusType::Nvme, BusType::Scsi] {
            assert!(
                !is_external_media(&make_disk(bus)),
                "{bus:?} is not external"
            );
        }
    }

    #[test]
    fn external_media_falls_back_to_is_removable_flag() {
        let mut disk = make_disk(BusType::Unknown);
        assert!(!is_external_media(&disk));
        disk.is_removable = true;
        assert!(is_external_media(&disk));
    }

    #[test]
    fn check_disk_allows_usb() {
        let disk = make_disk(BusType::Usb);
        assert!(check_disk_writable(&disk).is_ok());
    }

    #[test]
    fn check_disk_denies_system_disk_even_if_usb() {
        // Cases like Windows To Go. is_system takes precedence.
        let mut disk = make_disk(BusType::Usb);
        disk.is_system = true;
        let err = check_disk_writable(&disk).unwrap_err();
        assert!(matches!(err, ParqError::SystemPartitionProtected(_)));
    }

    #[test]
    fn check_disk_denies_read_only() {
        let mut disk = make_disk(BusType::Usb);
        disk.is_read_only = true;
        let err = check_disk_writable(&disk).unwrap_err();
        assert!(matches!(err, ParqError::ValidationFailed(_)));
        assert!(err.to_string().contains("read-only"));
    }

    #[test]
    fn check_disk_denies_internal_nvme() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var(DEV_BYPASS_ENV);
        let disk = make_disk(BusType::Nvme);
        let err = check_disk_writable(&disk).unwrap_err();
        assert!(matches!(err, ParqError::ValidationFailed(_)));
        assert!(err.to_string().contains("not external media"));
    }

    #[test]
    fn dev_bypass_allows_internal_nvme_but_not_system_disk() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::set_var(DEV_BYPASS_ENV, "1");

        let disk = make_disk(BusType::Nvme);
        let allowed = check_disk_writable(&disk);

        let mut sys_disk = make_disk(BusType::Nvme);
        sys_disk.is_system = true;
        let denied = check_disk_writable(&sys_disk);

        std::env::remove_var(DEV_BYPASS_ENV);

        assert!(allowed.is_ok(), "NVMe should pass when bypass is enabled");
        assert!(
            matches!(denied, Err(ParqError::SystemPartitionProtected(_))),
            "the system disk must be rejected even with bypass enabled"
        );
    }

    #[test]
    fn metadata_change_allowed_on_mounted_usb_partition() {
        // Operations like a label change are allowed while mounted.
        let disk = make_disk(BusType::Usb);
        let mut p = make_partition();
        p.is_in_use = true;
        assert!(check_partition_metadata_writable(&disk, &p).is_ok());
    }

    #[test]
    fn metadata_change_denied_on_boot_partition() {
        let disk = make_disk(BusType::Usb);
        let mut p = make_partition();
        p.is_boot = true;
        let err = check_partition_metadata_writable(&disk, &p).unwrap_err();
        assert!(matches!(err, ParqError::SystemPartitionProtected(_)));
    }

    #[test]
    fn metadata_change_denied_on_system_partition() {
        let disk = make_disk(BusType::Usb);
        let mut p = make_partition();
        p.is_system = true;
        let err = check_partition_metadata_writable(&disk, &p).unwrap_err();
        assert!(matches!(err, ParqError::SystemPartitionProtected(_)));
    }

    #[test]
    fn metadata_change_denied_for_bitlocker_and_unknown_status() {
        let disk = make_disk(BusType::Usb);
        for status in [BitLockerStatus::Encrypted, BitLockerStatus::Unknown] {
            let mut partition = make_partition();
            partition.bitlocker_status = status;
            let err = check_partition_metadata_writable(&disk, &partition).unwrap_err();
            assert!(err.to_string().contains("BitLocker"));
        }
    }

    #[test]
    fn destructive_denied_when_partition_mounted() {
        let disk = make_disk(BusType::Usb);
        let mut p = make_partition();
        p.is_in_use = true;
        let err = check_partition_destructive(&disk, &p).unwrap_err();
        assert!(matches!(err, ParqError::ValidationFailed(_)));
        assert!(err.to_string().contains("mount"));
    }

    #[test]
    fn destructive_allowed_on_unmounted_usb_partition() {
        let disk = make_disk(BusType::Usb);
        let mut p = make_partition();
        p.is_in_use = false;
        p.drive_letter = None;
        assert!(check_partition_destructive(&disk, &p).is_ok());
    }

    #[test]
    fn system_boot_ntfs_resize_is_allowed_but_other_system_partitions_are_not() {
        let mut disk = make_disk(BusType::Nvme);
        disk.is_system = true;

        let mut windows = make_partition();
        windows.drive_letter = Some("C".into());
        windows.file_system = FileSystemKind::Ntfs;
        windows.is_boot = true;
        windows.is_system = false;
        windows.is_in_use = true;
        assert!(check_partition_resize_writable(&disk, &windows).is_ok());

        let mut efi = windows.clone();
        efi.is_boot = false;
        efi.is_system = true;
        efi.file_system = FileSystemKind::Efi;
        assert!(matches!(
            check_partition_resize_writable(&disk, &efi),
            Err(ParqError::SystemPartitionProtected(_))
        ));
    }

    #[test]
    fn system_resize_rejects_bitlocker_and_read_only_disk() {
        let mut disk = make_disk(BusType::Nvme);
        disk.is_system = true;
        let mut windows = make_partition();
        windows.drive_letter = Some("C".into());
        windows.file_system = FileSystemKind::Ntfs;
        windows.is_boot = true;
        windows.is_in_use = true;

        windows.bitlocker_status = BitLockerStatus::Encrypted;
        assert!(check_partition_resize_writable(&disk, &windows).is_err());

        windows.bitlocker_status = BitLockerStatus::NotEncrypted;
        disk.is_read_only = true;
        assert!(check_partition_resize_writable(&disk, &windows).is_err());
    }

    #[test]
    fn destructive_inherits_disk_check() {
        // If the disk guard fails, destructive operations must fail immediately too.
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var(DEV_BYPASS_ENV);
        let disk = make_disk(BusType::Nvme);
        let mut p = make_partition();
        p.is_in_use = false;
        let err = check_partition_destructive(&disk, &p).unwrap_err();
        assert!(matches!(err, ParqError::ValidationFailed(_)));
        assert!(err.to_string().contains("not external media"));
    }

    #[test]
    fn v2_gate_off_by_default_rejects() {
        let _guard = ENV_LOCK.lock().unwrap();
        std::env::remove_var(V2_DESTRUCTIVE_ENV);
        assert!(!v2_enabled());
        let err = require_v2_destructive().unwrap_err();
        assert!(matches!(err, ParqError::ValidationFailed(_)));
        assert!(err.to_string().contains(V2_DESTRUCTIVE_ENV));
    }

    #[test]
    fn v2_gate_on_allows() {
        let _guard = ENV_LOCK.lock().unwrap();
        for val in ["1", "true", "TRUE", "True"] {
            std::env::set_var(V2_DESTRUCTIVE_ENV, val);
            assert!(v2_enabled(), "{val:?} should enable the gate");
            assert!(require_v2_destructive().is_ok());
        }
        std::env::remove_var(V2_DESTRUCTIVE_ENV);
    }

    #[test]
    fn v2_gate_rejects_bogus_values() {
        let _guard = ENV_LOCK.lock().unwrap();
        for val in ["0", "false", "yes", "", "2"] {
            std::env::set_var(V2_DESTRUCTIVE_ENV, val);
            assert!(!v2_enabled(), "{val:?} must not enable the gate");
        }
        std::env::remove_var(V2_DESTRUCTIVE_ENV);
    }
}
