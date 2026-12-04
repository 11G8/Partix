// Disk / partition information queries. **read-only** module.
// Do not add write code here: grounds for rejecting a PR.
//
// Domain types map 1:1 to the frontend src/types.ts (camelCase serde).
// Update both sides together when changing them.

use serde::{Deserialize, Serialize};

use crate::Result;

/// Disk bus type. Used by the safety policy as the external-media allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BusType {
    #[serde(rename = "USB")]
    Usb,
    #[serde(rename = "SD")]
    Sd,
    #[serde(rename = "MMC")]
    Mmc,
    #[serde(rename = "IEEE1394")]
    Ieee1394,
    #[serde(rename = "SATA")]
    Sata,
    #[serde(rename = "NVMe")]
    Nvme,
    #[serde(rename = "SCSI")]
    Scsi,
    Virtual,
    Unknown,
}

impl BusType {
    /// V1 external-media allowlist. See docs/safety-model.md.
    #[must_use]
    pub fn is_removable_class(self) -> bool {
        matches!(
            self,
            BusType::Usb | BusType::Sd | BusType::Mmc | BusType::Ieee1394
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PartitionStyle {
    #[serde(rename = "MBR")]
    Mbr,
    #[serde(rename = "GPT")]
    Gpt,
    #[serde(rename = "RAW")]
    Raw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileSystemKind {
    #[serde(rename = "NTFS")]
    Ntfs,
    #[serde(rename = "FAT32")]
    Fat32,
    #[serde(rename = "exFAT")]
    ExFat,
    #[serde(rename = "ReFS")]
    ReFs,
    #[serde(rename = "EFI")]
    Efi,
    #[serde(rename = "Unknown")]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum BitLockerStatus {
    #[serde(rename = "NotEncrypted")]
    NotEncrypted,
    #[serde(rename = "Encrypted")]
    Encrypted,
    #[default]
    #[serde(rename = "Unknown")]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Disk {
    /// Stable identifier (serial or disk GUID). Do not use the disk number: it changes between boots.
    pub id: String,
    pub number: u32,
    pub model: String,
    pub serial: Option<String>,
    pub size_bytes: u64,
    pub bus_type: BusType,
    pub partition_style: PartitionStyle,
    pub is_removable: bool,
    pub is_system: bool,
    pub is_read_only: bool,
    pub partitions: Vec<Partition>,
    /// Whether the disk passes the V1 safety guard in the current environment (including `PARQ_DEV_ALLOW_INTERNAL_DISKS`).
    /// Filled in by `disk::enumerate`; hand-built fixtures default to false.
    #[serde(default)]
    pub is_writable_v1: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Partition {
    pub id: String,
    pub index: u32,
    /// Byte offset from the start of the disk.
    pub offset_bytes: u64,
    pub size_bytes: u64,
    pub drive_letter: Option<String>,
    pub label: Option<String>,
    pub file_system: FileSystemKind,
    pub is_boot: bool,
    pub is_system: bool,
    pub is_hidden: bool,
    /// Windows BitLocker status. Query failures stay Unknown and writes are blocked to be safe.
    #[serde(default)]
    pub bitlocker_status: BitLockerStatus,
    /// True when mounted and in use: the primary signal for blocking writes in V1.
    pub is_in_use: bool,
}

/// Enumerates every disk and partition attached to the system. **read-only**.
///
/// Delegates to the platform implementation in `platform::wmi`, then post-processes the result
/// with V1 safety checks to fill in `is_writable_v1`. Non-Windows builds return `NotImplemented`.
pub fn enumerate() -> Result<Vec<Disk>> {
    #[cfg(windows)]
    {
        let mut disks = crate::platform::wmi::enumerate_disks()?;
        for d in &mut disks {
            d.is_writable_v1 = crate::safety::check_disk_writable(d).is_ok();
        }
        Ok(disks)
    }
    #[cfg(not(windows))]
    {
        Err(crate::ParqError::NotImplemented(
            "disk::enumerate (non-Windows)",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bus_type_removable_class() {
        assert!(BusType::Usb.is_removable_class());
        assert!(BusType::Sd.is_removable_class());
        assert!(BusType::Mmc.is_removable_class());
        assert!(BusType::Ieee1394.is_removable_class());
        assert!(!BusType::Sata.is_removable_class());
        assert!(!BusType::Nvme.is_removable_class());
        assert!(!BusType::Virtual.is_removable_class());
        assert!(!BusType::Unknown.is_removable_class());
    }

    #[test]
    fn disk_serializes_camel_case() {
        let disk = Disk {
            id: "disk-1".into(),
            number: 1,
            model: "Test".into(),
            serial: Some("SN1".into()),
            size_bytes: 1024,
            bus_type: BusType::Usb,
            partition_style: PartitionStyle::Gpt,
            is_removable: true,
            is_system: false,
            is_read_only: false,
            partitions: vec![],
            is_writable_v1: false,
        };
        let json = serde_json::to_string(&disk).expect("serialize");
        // Check for camelCase keys compatible with the frontend types.ts.
        assert!(json.contains("\"sizeBytes\":1024"));
        assert!(json.contains("\"busType\":\"USB\""));
        assert!(json.contains("\"partitionStyle\":\"GPT\""));
        assert!(json.contains("\"isRemovable\":true"));
    }

    #[test]
    fn partition_serializes_camel_case() {
        let p = Partition {
            id: "p-1".into(),
            index: 1,
            offset_bytes: 1_048_576,
            size_bytes: 2048,
            drive_letter: Some("E".into()),
            label: None,
            file_system: FileSystemKind::ExFat,
            is_boot: false,
            is_system: false,
            is_hidden: false,
            bitlocker_status: BitLockerStatus::NotEncrypted,
            is_in_use: false,
        };
        let json = serde_json::to_string(&p).expect("serialize");
        assert!(json.contains("\"offsetBytes\":1048576"));
        assert!(json.contains("\"driveLetter\":\"E\""));
        assert!(json.contains("\"fileSystem\":\"exFAT\""));
        assert!(json.contains("\"bitlockerStatus\":\"NotEncrypted\""));
        assert!(json.contains("\"isInUse\":false"));
    }
}
