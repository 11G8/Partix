// Windows-only adapters.
//
// In V1, instead of calling IOCTLs directly, we wrap proven system tools (PowerShell Storage module, WMI).
// Direct IOCTLs come after V2, once there is enough test infrastructure.
//
// - `wmi`        : read-only enumeration of MSFT_Disk / MSFT_Partition / MSFT_Volume
// - `powershell` : wrapper that runs PowerShell commands for destructive operations

#[cfg(windows)]
pub mod powershell;

#[cfg(windows)]
pub mod wmi;

// - `elevation`  : is the process running as administrator
#[cfg(windows)]
pub mod elevation;
