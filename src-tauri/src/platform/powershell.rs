// Wrapper for running PowerShell commands.
//
// All V1 destructive operations go through PowerShell Storage module cmdlets
// (Initialize-Disk / New-Partition / Format-Volume / Set-Volume / Remove-Partition, etc.) instead of
// calling IOCTLs directly. This module spawns those cmdlets safely, captures stdout/stderr and
// converts failures into `ParqError::Platform`.
//
// Security / safety:
// - `-NoProfile -NonInteractive` keeps the user profile from affecting anything
// - `-ExecutionPolicy Bypass` is safe because no external .ps1 is run (inline scripts only)
// - User input that may contain shell metacharacters must be quoted by the caller with ' ', and ' escaped
//   as '' (PowerShell single-quote escaping). The `quote_single` helper does this.

use std::process::Command;

use serde::de::DeserializeOwned;
use tracing::{debug, instrument, warn};

use crate::{ParqError, Result};

/// stdout / stderr of a PowerShell run.
#[derive(Debug)]
pub struct PsOutput {
    pub stdout: String,
    pub stderr: String,
}

/// Runs an inline PowerShell script and returns stdout/stderr.
///
/// A non-zero exit code is converted into `ParqError::Platform`, with stderr included in the message.
/// The caller is responsible for quoting input. When splicing in user input, using `quote_single`
/// is recommended.
#[instrument(skip(script), fields(script_len = script.len()))]
pub fn run_command(script: &str) -> Result<PsOutput> {
    debug!(target: "parq::powershell", script = %script, "Running PowerShell");
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .output()
        .map_err(|e| ParqError::Platform(format!("Failed to run powershell.exe: {e}")))?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    if !output.status.success() {
        let code = output.status.code().unwrap_or(-1);
        warn!(
            target: "parq::powershell",
            exit = code,
            stderr = %stderr.trim(),
            "PowerShell failed"
        );
        return Err(ParqError::Platform(format!(
            "PowerShell failed (exit={code}): {}",
            stderr.trim()
        )));
    }
    Ok(PsOutput { stdout, stderr })
}

/// Deserializes and returns the JSON the script printed with `ConvertTo-Json`.
///
/// To absorb the asymmetry between a single object and a single-element array, callers are
/// encouraged to use `-Depth 5` and wrap explicitly in an array with `@(...)`.
#[instrument(skip(script), fields(script_len = script.len()))]
pub fn run_json<T: DeserializeOwned>(script: &str) -> Result<T> {
    let out = run_command(script)?;
    let trimmed = out.stdout.trim();
    serde_json::from_str(trimmed).map_err(|e| {
        ParqError::Platform(format!(
            "Failed to parse PowerShell JSON: {e}\nraw stdout: {}",
            if trimmed.len() > 500 {
                format!("{}…(truncated)", &trimmed[..500])
            } else {
                trimmed.to_string()
            }
        ))
    })
}

/// Safely quotes a value as a PowerShell single-quoted string.
/// Inside a single-quoted PowerShell string, ' is escaped as ''.
#[must_use]
pub fn quote_single(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_single_basic() {
        assert_eq!(quote_single("hello"), "'hello'");
    }

    #[test]
    fn quote_single_escapes_apostrophe() {
        assert_eq!(quote_single("it's"), "'it''s'");
    }

    #[test]
    fn quote_single_handles_empty() {
        assert_eq!(quote_single(""), "''");
    }

    #[test]
    fn quote_single_preserves_metacharacters() {
        // Inside single quotes, $ ` etc. are treated literally.
        assert_eq!(quote_single("$var; rm -rf /"), "'$var; rm -rf /'");
    }
}
