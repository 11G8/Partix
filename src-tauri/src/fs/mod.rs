// File system operations (format / label change).
//
// In V1 metadata is never written directly; everything goes through platform::powershell.
// The 4 stages of a destructive operation (plan/validate/preview/execute) are the caller's job
// (`partition::execute_*`, `commands/write.rs`); this module only exposes single, validated actions.

use crate::disk::FileSystemKind;
use crate::platform::powershell;
use crate::{ParqError, Result};

/// File systems V1 can format to.
///
/// Other variants (ReFS, EFI, etc.) are refused in V1.
fn fs_to_powershell(fs: FileSystemKind) -> Result<&'static str> {
    match fs {
        FileSystemKind::Fat32 => Ok("FAT32"),
        FileSystemKind::ExFat => Ok("exFAT"),
        FileSystemKind::Ntfs => Ok("NTFS"),
        other => Err(ParqError::ValidationFailed(format!(
            "V1 only supports FAT32 / exFAT / NTFS (requested: {other:?})"
        ))),
    }
}

/// Checks the file system is one Partix can format to (FAT32 / exFAT / NTFS).
pub fn require_formattable_fs(fs: FileSystemKind) -> Result<()> {
    fs_to_powershell(fs).map(|_| ())
}

/// Validates label length / allowed characters per file system.
///
/// FAT32: up to 11 chars. exFAT: up to 15 chars. NTFS: up to 32 chars.
/// Only ASCII letters/digits + space + `-` `_` are allowed (conservative V1 policy, avoids encoding issues).
pub fn validate_label(label: &str, fs: FileSystemKind) -> Result<()> {
    let max = match fs {
        FileSystemKind::Fat32 => 11,
        FileSystemKind::ExFat => 15,
        FileSystemKind::Ntfs => 32,
        other => {
            return Err(ParqError::ValidationFailed(format!(
                "V1 only supports FAT32 / exFAT / NTFS (requested: {other:?})"
            )))
        }
    };
    if label.chars().count() > max {
        return Err(ParqError::ValidationFailed(format!(
            "Label is too long: {} characters (max {max}, {fs:?})",
            label.chars().count()
        )));
    }
    if !label
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-' || c == '_')
    {
        return Err(ParqError::ValidationFailed(
            "Labels may only contain ASCII letters, digits, spaces, '-' and '_' (V1)".into(),
        ));
    }
    Ok(())
}

/// Formats a volume identified by its drive letter. The label is optional; if given it must pass `validate_label`.
///
/// Assumes the caller has passed `safety::check_partition_destructive` and calls this inside a
/// transaction step. This function does not call the safety guards again.
pub fn format_volume(letter: &str, fs: FileSystemKind, label: Option<&str>) -> Result<()> {
    if !is_single_drive_letter(letter) {
        return Err(ParqError::ValidationFailed(format!(
            "Invalid drive letter: {letter:?}"
        )));
    }
    let fs_name = fs_to_powershell(fs)?;
    if let Some(l) = label {
        validate_label(l, fs)?;
    }

    let label_arg = label
        .map(|l| format!(" -NewFileSystemLabel {}", powershell::quote_single(l)))
        .unwrap_or_default();
    let script = format!(
        "Format-Volume -DriveLetter {letter} -FileSystem {fs_name}{label_arg} \
         -Confirm:$false -Force | Out-Null"
    );
    powershell::run_command(&script)?;
    Ok(())
}

/// Formats a partition identified by disk and partition number. Works whether or not the partition
/// has a drive letter or an existing volume (`Get-Partition | Format-Volume`).
///
/// Same assumptions as `format_volume`: the caller has passed the safety guards and runs this
/// inside a transaction step.
pub fn format_partition(
    disk_number: u32,
    partition_number: u32,
    fs: FileSystemKind,
    label: Option<&str>,
) -> Result<()> {
    let fs_name = fs_to_powershell(fs)?;
    if let Some(l) = label {
        validate_label(l, fs)?;
    }
    let label_arg = label
        .map(|l| format!(" -NewFileSystemLabel {}", powershell::quote_single(l)))
        .unwrap_or_default();
    let script = format!(
        "Get-Partition -DiskNumber {disk_number} -PartitionNumber {partition_number} \
         -ErrorAction Stop | Format-Volume -FileSystem {fs_name}{label_arg} -Confirm:$false -Force | Out-Null"
    );
    powershell::run_command(&script)?;
    Ok(())
}

/// Parses a drive letter the user wants to assign: one letter C–Z, case-insensitive.
/// A and B are refused (reserved for floppy drives by Windows).
pub fn parse_assignable_letter(s: &str) -> Result<char> {
    let trimmed = s.trim().trim_end_matches(':');
    let mut chars = trimmed.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphabetic() => {
            let c = c.to_ascii_uppercase();
            if c == 'A' || c == 'B' {
                Err(ParqError::ValidationFailed(format!(
                    "Drive letter {c}: is reserved by Windows; pick C to Z"
                )))
            } else {
                Ok(c)
            }
        }
        _ => Err(ParqError::ValidationFailed(format!(
            "Invalid drive letter: {s:?}"
        ))),
    }
}

/// Drive letters already in use on this computer: local volumes, optical drives and mapped
/// network drives (`Win32_LogicalDisk`). Uppercase.
pub fn used_drive_letters() -> Result<Vec<char>> {
    let ids: Vec<String> = powershell::run_json(
        // -InputObject keeps a one-element list a JSON array (piping would unwrap it to a string).
        "ConvertTo-Json -Compress -InputObject @(Get-CimInstance Win32_LogicalDisk | ForEach-Object { $_.DeviceID })",
    )?;
    Ok(ids
        .iter()
        .filter_map(|id| id.chars().next())
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_uppercase())
        .collect())
}

/// Changes only the label of a mounted volume (no format). `Set-Volume -NewFileSystemLabel`.
pub fn set_volume_label(letter: &str, fs: FileSystemKind, label: &str) -> Result<()> {
    if !is_single_drive_letter(letter) {
        return Err(ParqError::ValidationFailed(format!(
            "Invalid drive letter: {letter:?}"
        )));
    }
    validate_label(label, fs)?;
    let script = format!(
        "Set-Volume -DriveLetter {letter} -NewFileSystemLabel {}",
        powershell::quote_single(label)
    );
    powershell::run_command(&script)?;
    Ok(())
}

fn is_single_drive_letter(s: &str) -> bool {
    s.len() == 1 && s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_label_fat32_max_length() {
        assert!(validate_label("12345678901", FileSystemKind::Fat32).is_ok()); // 11
        assert!(validate_label("123456789012", FileSystemKind::Fat32).is_err());
        // 12
    }

    #[test]
    fn validate_label_ntfs_allows_longer() {
        assert!(validate_label(&"X".repeat(32), FileSystemKind::Ntfs).is_ok());
        assert!(validate_label(&"X".repeat(33), FileSystemKind::Ntfs).is_err());
    }

    #[test]
    fn validate_label_rejects_non_ascii() {
        assert!(validate_label("étiquette", FileSystemKind::Ntfs).is_err());
    }

    #[test]
    fn validate_label_allows_spaces_and_underscore_and_dash() {
        assert!(validate_label("MY-DISK_01", FileSystemKind::Ntfs).is_ok());
        assert!(validate_label("a b c", FileSystemKind::Ntfs).is_ok());
    }

    #[test]
    fn validate_label_rejects_unsupported_fs() {
        assert!(validate_label("X", FileSystemKind::ReFs).is_err());
        assert!(validate_label("X", FileSystemKind::Efi).is_err());
        assert!(validate_label("X", FileSystemKind::Unknown).is_err());
    }

    #[test]
    fn drive_letter_validator() {
        assert!(is_single_drive_letter("C"));
        assert!(is_single_drive_letter("e"));
        assert!(!is_single_drive_letter("CC"));
        assert!(!is_single_drive_letter("C:"));
        assert!(!is_single_drive_letter(""));
        assert!(!is_single_drive_letter("1"));
    }
}
