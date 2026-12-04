// Read-only Tauri commands. They never write anything to disk.

use tracing::{error, instrument};

use crate::disk::{self, Disk};
use crate::transaction::{self, TransactionLog};

/// Returns the built Parq version string. Used as an IPC smoke test.
#[tauri::command]
#[instrument]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Returns all stored transaction logs (`%LOCALAPPDATA%\Parq\transactions\*.json`).
/// **read-only**. Newest first.
#[tauri::command]
#[instrument]
pub async fn list_transactions() -> Result<Vec<TransactionLog>, String> {
    tauri::async_runtime::spawn_blocking(transaction::list_logs)
        .await
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "list_transactions worker panicked");
            format!("list_transactions terminated abnormally: {e}")
        })?
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "list_transactions failed");
            e.to_string()
        })
}

/// Enumerates every disk/partition attached to the system. **read-only**.
///
/// WMI queries block, so they are sent to a worker thread with `spawn_blocking` to avoid
/// blocking Tauri's async runtime. Errors are converted into strings to show to the user.
#[tauri::command]
#[instrument]
pub async fn list_disks() -> Result<Vec<Disk>, String> {
    tauri::async_runtime::spawn_blocking(disk::enumerate)
        .await
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "list_disks worker panicked");
            format!("Disk enumeration terminated abnormally: {e}")
        })?
        .map_err(|e| {
            error!(target: "parq::commands", error = %e, "list_disks failed");
            e.to_string()
        })
}

/// Whether Partix is running as administrator. Without it, Windows hides the BitLocker status
/// and every write is blocked, so the UI shows a banner explaining how to fix it.
#[tauri::command]
#[instrument]
pub fn is_elevated() -> bool {
    #[cfg(windows)]
    {
        crate::platform::elevation::is_elevated()
    }
    #[cfg(not(windows))]
    {
        false
    }
}
