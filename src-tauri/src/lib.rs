use anyhow::Context as _;
use tracing::info;

pub mod commands;
pub mod disk;
pub mod error;
pub mod fs;
// V2 partition move engine (Phase 3). Checkpoint/direction/round-trip on top of raw_io write. Windows only.
#[cfg(windows)]
pub mod move_engine;
pub mod partition;
pub mod platform;
// V2 raw disk I/O: read-only foundation (Phase 2). Windows only. docs/v2-raw-io.md.
#[cfg(windows)]
pub mod raw_io;
pub mod safety;
pub mod transaction;

pub use error::{ParqError, Result};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() -> anyhow::Result<()> {
    init_tracing();
    info!(target: "parq::startup", "Partix starting");

    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            commands::read::version,
            commands::read::list_disks,
            commands::read::list_transactions,
            commands::read::is_elevated,
            commands::write::plan_create_partition,
            commands::write::execute_create_partition_dangerous,
            commands::write::plan_set_label,
            commands::write::execute_set_label_dangerous,
            commands::write::plan_delete_partition,
            commands::write::execute_delete_partition_dangerous,
            commands::write::plan_dismount,
            commands::write::execute_dismount_dangerous,
            commands::write::get_resize_limits,
            commands::write::plan_resize_partition,
            commands::write::execute_resize_partition_dangerous,
            commands::maintenance::plan_format_partition,
            commands::maintenance::execute_format_partition_dangerous,
            commands::maintenance::get_free_drive_letters,
            commands::maintenance::plan_set_drive_letter,
            commands::maintenance::execute_set_drive_letter_dangerous,
            commands::maintenance::plan_wipe_disk,
            commands::maintenance::execute_wipe_disk_dangerous,
            commands::maintenance::plan_convert_disk,
            commands::maintenance::execute_convert_disk_dangerous,
            commands::maintenance::get_partition_details,
            commands::v2::v2_destructive_enabled,
            commands::v2::plan_move_partition,
            commands::v2::execute_move_partition_dangerous,
        ])
        .run(tauri::generate_context!())
        .context("Failed to run the Tauri application")
}

fn init_tracing() {
    use tracing_subscriber::{fmt, EnvFilter};

    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,parq=debug"));

    let _ = fmt().with_env_filter(filter).with_target(true).try_init();
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Shared lock to serialize access to environment variables / global state across tests.
    //! Tests touching the same env vars are spread across modules, so it is managed at the crate level.
    use std::sync::Mutex;
    pub static ENV_LOCK: Mutex<()> = Mutex::new(());
}
