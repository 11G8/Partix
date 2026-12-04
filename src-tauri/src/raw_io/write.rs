//! Raw sector WRITE: **destructive primitive** (Phase 2 PR4). `docs/v2-raw-io.md §2.3·§3·§5`.
//!
//! ⚠ The code in this file **overwrites** disk sectors. A wrong target/offset permanently destroys data.
//! That is why the only path that opens a write handle (`open_writable`) sits behind two guards:
//!
//!   1. `safety::require_v2_destructive()`: the alpha gate (`PARQ_ENABLE_V2_DESTRUCTIVE`), charter §3-1.
//!   2. `safety::check_disk_writable()`: reuses the V1 disk guard, blocking system disk / read-only / not
//!      external (except with the dev bypass). **Even with approval, the code refuses raw writes to the system disk.**
//!
//! Per charter §3-5, write code is isolated in this file, separate from read code. The actual partition move
//! (offset computation, checkpoint, unchanged-neighbour verification) is built on top of this primitive in Phase 3.
#![deny(unsafe_op_in_unsafe_fn)]

use tracing::{info, instrument, warn};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, ReadFile, SetFilePointerEx, WriteFile, FILE_BEGIN,
    FILE_FLAG_NO_BUFFERING, FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::IOCTL_DISK_UPDATE_PROPERTIES;
use windows::Win32::System::IO::DeviceIoControl;

use super::{map_win_err, query_geometry, AlignedBuf, DiskGeometry};
use crate::{disk, safety, ParqError, Result};

/// Writable raw disk handle (RAII). Only created by `open_writable`.
///
/// `Drop` calls `CloseHandle`. Writes only go through `write_sectors`, which enforces alignment/range checks.
pub struct WritableDisk {
    handle: HANDLE,
    number: u32,
    geometry: DiskGeometry,
}

impl WritableDisk {
    #[must_use]
    pub fn number(&self) -> u32 {
        self.number
    }

    #[must_use]
    pub fn geometry(&self) -> DiskGeometry {
        self.geometry
    }

    /// Writes `data` (length a multiple of the sector size) starting at `lba`. **Destructive.**
    ///
    /// Checks: is the length a sector multiple / does the range stay within the disk. Alignment (§3): `data` is copied
    /// into an aligned buffer to guarantee `NO_BUFFERING` address alignment, offset/length are sector multiples. Explicit flush afterwards.
    #[instrument(skip(self, data), fields(number = self.number, lba, len = data.len()))]
    pub fn write_sectors(&self, lba: u64, data: &[u8]) -> Result<()> {
        let sector = self.geometry.logical_sector_bytes as usize;
        if sector == 0 {
            return Err(ParqError::Platform("Logical sector size is 0".into()));
        }
        if data.is_empty() || data.len() % sector != 0 {
            return Err(ParqError::ValidationFailed(format!(
                "Write length ({}) is not a multiple of the sector size ({sector})",
                data.len()
            )));
        }
        let count = (data.len() / sector) as u64;
        if lba.saturating_add(count) > self.geometry.sector_count() {
            return Err(ParqError::ValidationFailed(format!(
                "Write out of range: lba={lba} count={count} > sector_count={}",
                self.geometry.sector_count()
            )));
        }

        // NO_BUFFERING alignment: an arbitrary &[u8] address isn't guaranteed to be aligned, so copy into an aligned buffer.
        let mut buf = AlignedBuf::new(data.len())?;
        buf.as_mut_slice().copy_from_slice(data);

        let offset = (lba * sector as u64) as i64;
        // SAFETY: valid handle. Absolute offset from FILE_BEGIN (sector multiple).
        unsafe { SetFilePointerEx(self.handle, offset, None, FILE_BEGIN) }
            .map_err(|e| map_win_err("SetFilePointerEx(write)", &e))?;

        let total = data.len();
        let mut done = 0usize;
        while done < total {
            let mut written: u32 = 0;
            let slice = &buf.as_slice()[done..total];
            // SAFETY: valid handle. slice starts at a sector-multiple offset (done) of the aligned buffer → address/length stay aligned.
            unsafe { WriteFile(self.handle, Some(slice), Some(&mut written), None) }
                .map_err(|e| map_win_err("WriteFile", &e))?;
            if written == 0 {
                return Err(ParqError::Platform(format!(
                    "Zero-byte write (lba={lba}, done={done}, total={total})"
                )));
            }
            done += written as usize;
        }
        self.flush()?;
        Ok(())
    }

    /// Reads sectors `[lba, lba+out.len()/sector)` into `out`. Uses the read capability of the RW handle.
    ///
    /// Used by the move engine to read the src region (read+write with the same handle → one handle per move). Alignment
    /// is guaranteed by an internal aligned buffer. `out.len()` must be a sector multiple.
    pub fn read_sectors(&self, lba: u64, out: &mut [u8]) -> Result<()> {
        let sector = self.geometry.logical_sector_bytes as usize;
        if sector == 0 {
            return Err(ParqError::Platform("Logical sector size is 0".into()));
        }
        if out.is_empty() || out.len() % sector != 0 {
            return Err(ParqError::ValidationFailed(format!(
                "Read length ({}) is not a multiple of the sector size ({sector})",
                out.len()
            )));
        }
        let count = (out.len() / sector) as u64;
        if lba.saturating_add(count) > self.geometry.sector_count() {
            return Err(ParqError::ValidationFailed(format!(
                "Read out of range: lba={lba} count={count} > sector_count={}",
                self.geometry.sector_count()
            )));
        }

        let mut buf = AlignedBuf::new(out.len())?;
        let offset = (lba * sector as u64) as i64;
        // SAFETY: valid handle, sector-multiple offset.
        unsafe { SetFilePointerEx(self.handle, offset, None, FILE_BEGIN) }
            .map_err(|e| map_win_err("SetFilePointerEx(read)", &e))?;

        let total = out.len();
        let mut done = 0usize;
        while done < total {
            let mut read: u32 = 0;
            let slice = &mut buf.as_mut_slice()[done..total];
            // SAFETY: valid handle. slice starts at a sector-multiple offset of the aligned buffer → address/length stay aligned.
            unsafe { ReadFile(self.handle, Some(slice), Some(&mut read), None) }
                .map_err(|e| map_win_err("ReadFile", &e))?;
            if read == 0 {
                return Err(ParqError::Platform(format!(
                    "Zero-byte read (lba={lba}, done={done}, total={total})"
                )));
            }
            done += read as usize;
        }
        out.copy_from_slice(buf.as_slice());
        Ok(())
    }

    /// Cache flush. `WRITE_THROUGH` is already set, but this is defensive redundancy at checkpoint boundaries (§2.4).
    pub fn flush(&self) -> Result<()> {
        // SAFETY: valid handle.
        unsafe { FlushFileBuffers(self.handle) }.map_err(|e| map_win_err("FlushFileBuffers", &e))
    }

    /// After changing the partition table, asks the Windows storage stack to re-read the new layout.
    pub fn update_properties(&self) -> Result<()> {
        let mut returned = 0u32;
        // SAFETY: valid disk handle, IOCTL call with no input/output buffers.
        unsafe {
            DeviceIoControl(
                self.handle,
                IOCTL_DISK_UPDATE_PROPERTIES,
                None,
                0,
                None,
                0,
                Some(&mut returned),
                None,
            )
        }
        .map_err(|e| map_win_err("IOCTL_DISK_UPDATE_PROPERTIES", &e))
    }
}

impl Drop for WritableDisk {
    fn drop(&mut self) {
        // SAFETY: handle from a successful CreateFileW. Drop runs once → closed only once. Errors are ignored.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

/// Opens `\\.\PhysicalDriveN` **writable**. Only succeeds behind the two guards.
///
/// 1. Alpha gate (`require_v2_destructive`) 2. Disk safety guard (`check_disk_writable`).
/// System disk / read-only are refused here. Requires admin rights.
#[instrument]
pub fn open_writable(number: u32) -> Result<WritableDisk> {
    // (1) Alpha gate
    safety::require_v2_destructive()?;

    // (2) Reuse the V1 disk safety guard: re-enumerate the target disk and check it.
    let disks = disk::enumerate()?;
    let target = disks
        .iter()
        .find(|d| d.number == number)
        .ok_or_else(|| ParqError::DiskNotFound(format!("PhysicalDrive{number}")))?;
    safety::check_disk_writable(target)?;

    warn!(
        target: "parq::raw_io",
        number,
        model = %target.model,
        "Opening raw WRITABLE handle: destructive path (alpha gate + disk guard passed)"
    );

    let path = format!(r"\\.\PhysicalDrive{number}");
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: wide is NUL-terminated. RW + NO_BUFFERING + WRITE_THROUGH (§3). The returned handle is immediately wrapped in RAII.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH,
            HANDLE::default(),
        )
    }
    .map_err(|e| map_win_err(&format!("PhysicalDrive{number} writable open"), &e))?;

    let geometry = query_geometry(handle)?;
    let disk = WritableDisk {
        handle,
        number,
        geometry,
    };
    info!(
        target: "parq::raw_io",
        number,
        logical_sector = geometry.logical_sector_bytes,
        "Raw WRITABLE handle opened"
    );
    Ok(disk)
}
