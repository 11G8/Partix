// Administrator (UAC elevation) detection.
//
// Without elevation, Windows refuses the BitLocker WMI query, every partition's BitLocker status
// becomes Unknown and the safety guards block all writes. The UI uses this to explain why.
// Release builds request elevation in their manifest (see build.rs), so this mostly matters in dev.

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// Whether the current process token is elevated (running as administrator).
/// Any failure to query the token is treated as "not elevated" (the safe answer).
pub fn is_elevated() -> bool {
    let mut token = HANDLE::default();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing. `token` is a valid
    //         out pointer; on success the returned token handle is closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    // SAFETY: valid token handle with TOKEN_QUERY access. The buffer is a TOKEN_ELEVATION and its
    //         exact size is passed, so Windows writes within bounds.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    }
    .is_ok();
    // SAFETY: token was opened above and is closed exactly once. Errors on close are ignored.
    let _ = unsafe { CloseHandle(token) };
    ok && elevation.TokenIsElevated != 0
}
