// Transaction execution audit log.
//
// Every destructive operation follows the begin → run_step → commit | fail flow.
// Logs are written with fsync to `%LOCALAPPDATA%\Parq\transactions\<id>.json`.
// After a crash and restart, logs with `result == None` can be found and reported to the user (to be implemented in V2).
//
// Times are stored as unix_nanos (u128), serializable without a new dependency like chrono. Human-readable ISO-8601
// conversion will be added later.
//
// Tests / isolation: the log directory can be overridden with the PARQ_TRANSACTIONS_DIR environment variable.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{info, instrument, warn};

use crate::{ParqError, Result};

const TRANSACTIONS_DIR_ENV: &str = "PARQ_TRANSACTIONS_DIR";

static TXN_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Metadata needed to call `begin`.
///
/// Takes only identifiers instead of the whole disk object, so the transaction module doesn't depend on
/// the disk module. The caller (commands / partition / fs) builds the human-readable summary and passes it in.
#[derive(Debug, Clone)]
pub struct BeginParams<'a> {
    /// Operation kind, snake_case recommended. E.g. `"create_partition"`, `"set_label"`.
    pub operation: &'a str,
    /// Stable identifier of the target disk (`Disk::id`).
    pub disk_id: &'a str,
    /// Disk summary (model, size, bus, etc.). Needed when a human reads the log.
    pub disk_summary: &'a str,
    /// The plan summary shown to the user beforehand. For later auditing.
    pub plan_summary: &'a str,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    Running,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    pub name: String,
    pub started_at_unix_nanos: u128,
    pub ended_at_unix_nanos: Option<u128>,
    pub status: StepStatus,
    /// Error message or extra metadata. None on success.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionLog {
    pub id: String,
    pub started_at_unix_nanos: u128,
    pub operation: String,
    pub disk_id: String,
    pub disk_summary: String,
    pub plan_summary: String,
    pub steps: Vec<Step>,
    pub ended_at_unix_nanos: Option<u128>,
    /// Final result. `"committed"` / `"failed: <reason>"` / `"dropped_without_finalize"`, etc.
    pub result: Option<String>,
}

/// Handle to an in-progress transaction.
///
/// Must end with `commit` or `fail`. If it is dropped without either, the log is finalized as
/// `dropped_without_finalize`, leaving a trace on disk (best-effort fsync).
pub struct Transaction {
    log_path: PathBuf,
    log: TransactionLog,
    finalized: bool,
}

impl Transaction {
    #[must_use]
    pub fn id(&self) -> &str {
        &self.log.id
    }

    #[must_use]
    pub fn log_path(&self) -> &std::path::Path {
        &self.log_path
    }

    /// Runs a step closure and records the result in the log.
    ///
    /// fsyncs at both start and end: if a crash happens during the closure the step stays `Running`,
    /// and on normal completion it is updated to `Done` or `Failed`.
    #[instrument(skip(self, f), fields(txn_id = %self.log.id, step = name))]
    pub fn run_step<F, T>(&mut self, name: &str, f: F) -> Result<T>
    where
        F: FnOnce() -> Result<T>,
    {
        let idx = self.log.steps.len();
        self.log.steps.push(Step {
            name: name.into(),
            started_at_unix_nanos: now_unix_nanos(),
            ended_at_unix_nanos: None,
            status: StepStatus::Running,
            detail: None,
        });
        self.write_to_disk()?;

        let result = f();

        let step = &mut self.log.steps[idx];
        step.ended_at_unix_nanos = Some(now_unix_nanos());
        match &result {
            Ok(_) => {
                step.status = StepStatus::Done;
            }
            Err(e) => {
                step.status = StepStatus::Failed;
                step.detail = Some(e.to_string());
            }
        }
        self.write_to_disk()?;
        result
    }

    /// Finalizes the transaction as successful.
    #[instrument(skip(self), fields(txn_id = %self.log.id))]
    pub fn commit(mut self) -> Result<()> {
        self.log.ended_at_unix_nanos = Some(now_unix_nanos());
        self.log.result = Some("committed".into());
        self.write_to_disk()?;
        self.finalized = true;
        info!(target: "parq::transaction", id = %self.log.id, "committed");
        Ok(())
    }

    /// Records the failure and finalizes. No compensating action to restore the disk state is performed.
    #[instrument(skip(self), fields(txn_id = %self.log.id))]
    pub fn fail(mut self, reason: &str) -> Result<()> {
        self.log.ended_at_unix_nanos = Some(now_unix_nanos());
        self.log.result = Some(format!("failed: {reason}"));
        self.write_to_disk()?;
        self.finalized = true;
        warn!(target: "parq::transaction", id = %self.log.id, %reason, "operation failed");
        Ok(())
    }

    /// Simple serialization + atomic replace (tmp → rename) + fsync.
    fn write_to_disk(&self) -> Result<()> {
        let json = serde_json::to_vec_pretty(&self.log)
            .map_err(|e| ParqError::Transaction(format!("Failed to serialize log: {e}")))?;
        let tmp = self.log_path.with_extension("json.tmp");
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)
            .map_err(|e| {
                ParqError::Transaction(format!("Failed to create temporary log file ({}): {e}", tmp.display()))
            })?;
        f.write_all(&json)
            .map_err(|e| ParqError::Transaction(format!("Failed to write log: {e}")))?;
        f.sync_all()
            .map_err(|e| ParqError::Transaction(format!("Log fsync failed: {e}")))?;
        drop(f);
        fs::rename(&tmp, &self.log_path).map_err(|e| {
            ParqError::Transaction(format!(
                "Log rename failed ({} → {}): {e}",
                tmp.display(),
                self.log_path.display()
            ))
        })?;
        Ok(())
    }
}

impl Drop for Transaction {
    fn drop(&mut self) {
        if !self.finalized {
            self.log.ended_at_unix_nanos = Some(now_unix_nanos());
            self.log.result = Some("dropped_without_finalize".into());
            // best-effort: errors on the drop path are not turned into panics.
            if let Err(e) = self.write_to_disk() {
                warn!(
                    target: "parq::transaction",
                    id = %self.log.id,
                    error = %e,
                    "Failed to finalize log on drop"
                );
            } else {
                warn!(
                    target: "parq::transaction",
                    id = %self.log.id,
                    "Dropped without commit/fail: finalizing log as dropped_without_finalize"
                );
            }
        }
    }
}

/// Reads and returns all stored transaction logs (`started_at` descending). **read-only**.
///
/// Corrupted files / JSON parse failures are skipped with only a warn log: one broken file doesn't
/// prevent returning the whole list. Returns an empty array if the directory itself doesn't exist.
#[instrument]
pub fn list_logs() -> Result<Vec<TransactionLog>> {
    let dir = transactions_dir()?;
    let mut logs = Vec::new();
    let entries = match fs::read_dir(&dir) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(logs),
        Err(e) => {
            return Err(ParqError::Transaction(format!(
                "Failed to read transaction directory ({}): {e}",
                dir.display()
            )))
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        match fs::read_to_string(&path).and_then(|s| {
            serde_json::from_str::<TransactionLog>(&s)
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        }) {
            Ok(log) => logs.push(log),
            Err(e) => {
                warn!(
                    target: "parq::transaction",
                    path = %path.display(),
                    error = %e,
                    "Failed to parse transaction log, skipping"
                );
            }
        }
    }
    logs.sort_by_key(|l| std::cmp::Reverse(l.started_at_unix_nanos));
    Ok(logs)
}

/// Starts a new transaction. Creates the log file and fsyncs the initial metadata.
#[instrument(skip(params), fields(operation = params.operation, disk_id = params.disk_id))]
pub fn begin(params: BeginParams<'_>) -> Result<Transaction> {
    let dir = transactions_dir()?;
    fs::create_dir_all(&dir).map_err(|e| {
        ParqError::Transaction(format!("Failed to create directory ({}): {e}", dir.display()))
    })?;

    let id = new_txn_id();
    let log_path = dir.join(format!("{id}.json"));
    let log = TransactionLog {
        id: id.clone(),
        started_at_unix_nanos: now_unix_nanos(),
        operation: params.operation.into(),
        disk_id: params.disk_id.into(),
        disk_summary: params.disk_summary.into(),
        plan_summary: params.plan_summary.into(),
        steps: Vec::new(),
        ended_at_unix_nanos: None,
        result: None,
    };
    let txn = Transaction {
        log_path,
        log,
        finalized: false,
    };
    txn.write_to_disk()?;
    info!(
        target: "parq::transaction",
        id = %txn.log.id,
        operation = %params.operation,
        disk_id = %params.disk_id,
        path = %txn.log_path.display(),
        "begin"
    );
    Ok(txn)
}

fn transactions_dir() -> Result<PathBuf> {
    if let Ok(override_path) = std::env::var(TRANSACTIONS_DIR_ENV) {
        return Ok(PathBuf::from(override_path));
    }
    #[cfg(windows)]
    {
        let local = std::env::var("LOCALAPPDATA").map_err(|_| {
            ParqError::Transaction("The LOCALAPPDATA environment variable is not set".into())
        })?;
        Ok(PathBuf::from(local).join("Parq").join("transactions"))
    }
    #[cfg(not(windows))]
    {
        let home = std::env::var("HOME")
            .map_err(|_| ParqError::Transaction("The HOME environment variable is not set".into()))?;
        Ok(PathBuf::from(home).join(".parq").join("transactions"))
    }
}

fn now_unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// Uniqueness within the process: even with equal nanos, the atomic counter and PID tell them apart.
/// It is not an ID that needs external trust, so a real UUID isn't used.
fn new_txn_id() -> String {
    let nanos = now_unix_nanos();
    let pid = std::process::id();
    let seq = TXN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("txn-{nanos:x}-{pid:x}-{seq:x}")
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Serializes tests that touch PARQ_TRANSACTIONS_DIR.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Sets PARQ_TRANSACTIONS_DIR to a new temporary directory for each test.
    /// When the returned guard is dropped, it cleans up the env and deletes the directory.
    struct TempTxnDir {
        path: PathBuf,
    }

    impl TempTxnDir {
        fn new(test_name: &str) -> Self {
            let path = std::env::temp_dir()
                .join("parq-test")
                .join(format!("{test_name}-{}", new_txn_id()));
            fs::create_dir_all(&path).expect("create temp dir");
            std::env::set_var(TRANSACTIONS_DIR_ENV, &path);
            Self { path }
        }
    }

    impl Drop for TempTxnDir {
        fn drop(&mut self) {
            std::env::remove_var(TRANSACTIONS_DIR_ENV);
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn read_log(path: &std::path::Path) -> TransactionLog {
        let raw = fs::read_to_string(path).expect("read log");
        serde_json::from_str(&raw).expect("parse log")
    }

    fn sample_params<'a>() -> BeginParams<'a> {
        BeginParams {
            operation: "create_partition",
            disk_id: "disk-test#1",
            disk_summary: "Test Disk 10GB NVMe",
            plan_summary: "create 1GB FAT32 at offset 1MiB",
        }
    }

    #[test]
    fn begin_writes_initial_log_and_returns_handle() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _dir = TempTxnDir::new("begin_writes");

        let txn = begin(sample_params()).expect("begin");
        let log_path = txn.log_path().to_path_buf();
        assert!(log_path.exists(), "log file should exist immediately");

        let log = read_log(&log_path);
        assert_eq!(log.operation, "create_partition");
        assert_eq!(log.disk_id, "disk-test#1");
        assert!(log.steps.is_empty());
        assert!(log.ended_at_unix_nanos.is_none());
        assert!(log.result.is_none());

        // Commit explicitly so it doesn't go through the drop handler.
        txn.commit().expect("commit");
    }

    #[test]
    fn run_step_records_running_then_done() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _dir = TempTxnDir::new("run_step_done");
        let mut txn = begin(sample_params()).expect("begin");
        let log_path = txn.log_path().to_path_buf();

        let result: Result<u32> = txn.run_step("dummy", || Ok(42));
        assert_eq!(result.expect("ok"), 42);

        let log = read_log(&log_path);
        assert_eq!(log.steps.len(), 1);
        assert_eq!(log.steps[0].name, "dummy");
        assert_eq!(log.steps[0].status, StepStatus::Done);
        assert!(log.steps[0].ended_at_unix_nanos.is_some());
        assert!(log.steps[0].detail.is_none());

        txn.commit().expect("commit");
    }

    #[test]
    fn run_step_records_failed_with_detail() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _dir = TempTxnDir::new("run_step_failed");
        let mut txn = begin(sample_params()).expect("begin");
        let log_path = txn.log_path().to_path_buf();

        let result: Result<()> = txn.run_step("explodes", || {
            Err(ParqError::ValidationFailed("intentional failure".into()))
        });
        assert!(result.is_err());

        let log = read_log(&log_path);
        assert_eq!(log.steps.len(), 1);
        assert_eq!(log.steps[0].status, StepStatus::Failed);
        assert!(log.steps[0]
            .detail
            .as_ref()
            .expect("detail")
            .contains("intentional failure"));

        txn.fail("intentional failure").expect("fail");
    }

    #[test]
    fn commit_finalizes_log() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _dir = TempTxnDir::new("commit");
        let txn = begin(sample_params()).expect("begin");
        let log_path = txn.log_path().to_path_buf();

        txn.commit().expect("commit");

        let log = read_log(&log_path);
        assert_eq!(log.result.as_deref(), Some("committed"));
        assert!(log.ended_at_unix_nanos.is_some());
    }

    #[test]
    fn fail_finalizes_with_reason() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _dir = TempTxnDir::new("fail");
        let txn = begin(sample_params()).expect("begin");
        let log_path = txn.log_path().to_path_buf();

        txn.fail("disk disappeared").expect("fail");

        let log = read_log(&log_path);
        let result = log.result.expect("result");
        assert!(result.starts_with("failed: "));
        assert!(result.contains("disk disappeared"));
        assert!(log.ended_at_unix_nanos.is_some());
    }

    #[test]
    fn drop_without_finalize_records_dropped() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _dir = TempTxnDir::new("drop_without_finalize");

        let log_path = {
            let txn = begin(sample_params()).expect("begin");
            txn.log_path().to_path_buf()
            // txn drops here without commit/fail
        };

        let log = read_log(&log_path);
        assert_eq!(log.result.as_deref(), Some("dropped_without_finalize"));
        assert!(log.ended_at_unix_nanos.is_some());
    }

    #[test]
    fn list_logs_returns_empty_when_dir_missing() {
        let _guard = ENV_LOCK.lock().unwrap();
        let path = std::env::temp_dir()
            .join("parq-test-missing")
            .join(new_txn_id());
        std::env::set_var(TRANSACTIONS_DIR_ENV, &path);
        let result = list_logs().expect("ok");
        std::env::remove_var(TRANSACTIONS_DIR_ENV);
        assert!(result.is_empty());
    }

    #[test]
    fn list_logs_returns_logs_sorted_newest_first() {
        let _guard = ENV_LOCK.lock().unwrap();
        let _dir = TempTxnDir::new("list_logs_sorted");

        // Create two transactions; the second is more recent.
        let t1 = begin(sample_params()).expect("t1");
        t1.commit().expect("commit t1");
        // No need to wait: TXN_COUNTER + nanos guarantee monotonic increase.
        let t2 = begin(BeginParams {
            operation: "set_label",
            ..sample_params()
        })
        .expect("t2");
        t2.commit().expect("commit t2");

        let logs = list_logs().expect("ok");
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].operation, "set_label");
        assert_eq!(logs[1].operation, "create_partition");
    }

    #[test]
    fn list_logs_skips_broken_files() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = TempTxnDir::new("list_logs_broken");

        // One valid log
        let t = begin(sample_params()).expect("begin");
        t.commit().expect("commit");
        // Add one corrupted JSON file
        fs::write(dir.path.join("garbage.json"), "{not valid json").expect("write garbage");

        let logs = list_logs().expect("ok");
        assert_eq!(logs.len(), 1, "only valid logs should be returned");
    }

    #[test]
    fn ids_are_unique_within_process() {
        let mut ids = std::collections::HashSet::new();
        for _ in 0..1000 {
            let id = new_txn_id();
            assert!(ids.insert(id), "duplicate id");
        }
    }
}
