//! V2 raw disk I/O: **read-only foundation** (Phase 2 PR1–3).
//!
//! Basis: `docs/v2-raw-io.md`. This module opens `\\.\PhysicalDriveN` **read-only** and only does
//! geometry queries + sector reads. **It never writes**: a PR that adds a `WriteFile` / FSCTL write
//! call to this file is rejected. The raw write / move engine are separate PRs (charter §3-5, Phase 3).
//!
//! Safety rules (docs/v2-raw-io.md §5):
//! - Every `unsafe` block has a `// SAFETY:` comment.
//! - Handles are wrapped in RAII (`RawDisk`) so `Drop` guarantees `CloseHandle`.
//! - Alignment: `FILE_FLAG_NO_BUFFERING`, so offset/length/buffer address are all sector multiples (§3).
//!
//! Windows only. This module is not compiled on non-Windows builds (`#[cfg(windows)]` in lib.rs).
#![deny(unsafe_op_in_unsafe_fn)]

use core::ffi::c_void;
use std::alloc::{alloc, dealloc, Layout};

use tracing::{debug, instrument};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HANDLE};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, SetFilePointerEx, FILE_BEGIN, FILE_FLAG_NO_BUFFERING, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{DISK_GEOMETRY_EX, IOCTL_DISK_GET_DRIVE_GEOMETRY_EX};
use windows::Win32::System::IO::DeviceIoControl;

use crate::{ParqError, Result};

/// Volume lock / dismount wrapper (write preparation, not a data write). docs/v2-raw-io.md §4.
pub mod volume;

/// Raw sector WRITE primitive (**destructive**, behind the alpha gate). docs/v2-raw-io.md §2.3·§5.
pub mod write;

/// Upper bound for buffer alignment. Covers both 512e (512) and 4Kn (4096). Required by `FILE_FLAG_NO_BUFFERING` (§3).
const BUFFER_ALIGN: usize = 4096;

/// Streaming read chunk size (bytes). 1 MiB (§3). Rounded down to a multiple of the sector size.
const CHUNK_BYTES: u64 = 1024 * 1024;

/// Disk geometry. Only the needed fields from the `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX` result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskGeometry {
    /// Logical sector size (bytes). The base unit for raw I/O alignment (§2.2).
    pub logical_sector_bytes: u32,
    /// Total disk size in bytes.
    pub total_bytes: u64,
}

impl DiskGeometry {
    /// Total number of logical sectors.
    #[must_use]
    pub fn sector_count(&self) -> u64 {
        if self.logical_sector_bytes == 0 {
            0
        } else {
            self.total_bytes / self.logical_sector_bytes as u64
        }
    }
}

/// Sector-aligned heap buffer. Target for `NO_BUFFERING` reads.
///
/// `Vec<u8>` is u8-aligned (1), so it can't meet the `NO_BUFFERING` requirement (sector/page alignment).
/// So 4096-aligned memory is allocated directly with `alloc`.
struct AlignedBuf {
    ptr: *mut u8,
    len: usize,
    layout: Layout,
}

impl AlignedBuf {
    fn new(len: usize) -> Result<Self> {
        debug_assert!(len > 0);
        let layout = Layout::from_size_align(len, BUFFER_ALIGN)
            .map_err(|e| ParqError::Platform(format!("Aligned buffer layout failed: {e}")))?;
        // SAFETY: layout size > 0 (guaranteed by the caller, a chunk is at least 1 sector). Null-checked on alloc failure.
        let ptr = unsafe { alloc(layout) };
        if ptr.is_null() {
            return Err(ParqError::Platform(format!(
                "Aligned buffer allocation failed ({len} bytes)"
            )));
        }
        Ok(Self { ptr, len, layout })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: ptr was validly allocated with len bytes in new. Valid until Drop. Only a shared borrow.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: same as above. &mut self guarantees an exclusive borrow.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuf {
    fn drop(&mut self) {
        // SAFETY: ptr/layout pair exactly with the alloc in new. Deallocated only once.
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

/// Read-only raw disk handle (RAII).
///
/// Only created by `open_physical_drive_readonly`. `Drop` calls `CloseHandle` to prevent handle leaks.
pub struct RawDisk {
    handle: HANDLE,
    number: u32,
    geometry: DiskGeometry,
}

impl RawDisk {
    #[must_use]
    pub fn number(&self) -> u32 {
        self.number
    }

    #[must_use]
    pub fn geometry(&self) -> DiskGeometry {
        self.geometry
    }
}

impl Drop for RawDisk {
    fn drop(&mut self) {
        // SAFETY: handle is a valid handle obtained from a successful CreateFileW. Closed only once (Drop runs once).
        //         The returned error is ignored: we don't turn it into a panic on the Drop path.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

/// Opens `\\.\PhysicalDriveN` **read-only** and queries its geometry.
///
/// - Only requests `GENERIC_READ`. No write bits.
/// - `FILE_SHARE_READ | FILE_SHARE_WRITE`: coexists with enumeration tools (§2.1).
/// - `FILE_FLAG_NO_BUFFERING`: enforces the alignment rules (§3).
///
/// Requires admin rights. Without them, `ERROR_ACCESS_DENIED` → `Platform` error.
#[instrument]
pub fn open_physical_drive_readonly(number: u32) -> Result<RawDisk> {
    let path = format!(r"\\.\PhysicalDrive{number}");
    let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

    // SAFETY: wide is NUL-terminated UTF-16. Arguments are read-only as per docs/v2-raw-io.md §2.1.
    //         The returned handle is immediately wrapped in RawDisk (RAII) below.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_NO_BUFFERING,
            HANDLE::default(),
        )
    }
    .map_err(|e| map_win_err(&format!("PhysicalDrive{number} open"), &e))?;

    let mut disk = RawDisk {
        handle,
        number,
        geometry: DiskGeometry {
            logical_sector_bytes: 0,
            total_bytes: 0,
        },
    };
    disk.geometry = query_geometry(handle)?;
    debug!(
        target: "parq::raw_io",
        number,
        logical_sector = disk.geometry.logical_sector_bytes,
        total_bytes = disk.geometry.total_bytes,
        "Opening raw disk read-only"
    );
    Ok(disk)
}

/// Queries the logical sector size + total bytes with `IOCTL_DISK_GET_DRIVE_GEOMETRY_EX`. read-only.
pub(super) fn query_geometry(handle: HANDLE) -> Result<DiskGeometry> {
    let mut geo = DISK_GEOMETRY_EX::default();
    let mut returned: u32 = 0;

    // SAFETY: the out buffer is sized exactly to DISK_GEOMETRY_EX. Read-only IOCTL (no input buffer).
    unsafe {
        DeviceIoControl(
            handle,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            None,
            0,
            Some(&mut geo as *mut _ as *mut c_void),
            std::mem::size_of::<DISK_GEOMETRY_EX>() as u32,
            Some(&mut returned),
            None,
        )
    }
    .map_err(|e| map_win_err("geometry IOCTL", &e))?;

    let bps = geo.Geometry.BytesPerSector;
    if bps == 0 {
        return Err(ParqError::Platform(
            "Disk reported a logical sector size of 0".into(),
        ));
    }
    Ok(DiskGeometry {
        logical_sector_bytes: bps,
        total_bytes: geo.DiskSize as u64,
    })
}

/// Reads sectors `[lba, lba+count)` into `buf`. read-only.
///
/// Alignment (§3): offset = `lba * sector`, length = `count * sector`, both sector multiples. `buf` is an
/// `AlignedBuf`, so its address is aligned too. Loops to handle partial transfers (§2.3).
fn read_sectors(disk: &RawDisk, lba: u64, count: u32, buf: &mut AlignedBuf) -> Result<()> {
    let sector = disk.geometry.logical_sector_bytes as u64;
    let want = count as u64 * sector;

    if (buf.len as u64) < want {
        return Err(ParqError::ValidationFailed(format!(
            "Buffer ({} bytes) is smaller than the request ({want} bytes)",
            buf.len
        )));
    }
    // Don't read past the end of the disk.
    if lba.saturating_add(count as u64) > disk.geometry.sector_count() {
        return Err(ParqError::ValidationFailed(format!(
            "Read out of range: lba={lba} count={count} > sector_count={}",
            disk.geometry.sector_count()
        )));
    }

    let offset = (lba * sector) as i64;
    // SAFETY: valid handle + absolute offset from FILE_BEGIN (sector multiple). The new pointer isn't needed, so None.
    unsafe { SetFilePointerEx(disk.handle, offset, None, FILE_BEGIN) }
        .map_err(|e| map_win_err("SetFilePointerEx", &e))?;

    let want = want as usize;
    let mut done: usize = 0;
    while done < want {
        let mut read: u32 = 0;
        let slice = &mut buf.as_mut_slice()[done..want];
        // SAFETY: valid handle. slice starts at a sector-multiple offset (done) of the aligned buffer → address/length stay aligned.
        unsafe { ReadFile(disk.handle, Some(slice), Some(&mut read), None) }
            .map_err(|e| map_win_err("ReadFile", &e))?;
        if read == 0 {
            return Err(ParqError::Platform(format!(
                "Unexpected early EOF (lba={lba}, done={done}, want={want})"
            )));
        }
        done += read as usize;
    }
    Ok(())
}

/// Streams the range `[start_lba, start_lba+length_sectors)` in 1 MiB chunks and passes them to `f`.
///
/// The caller owns hashing / comparison, so this module has no hashing dependency (sha2 etc.).
/// The SHA256 round-trip of the PR3 gate (docs/v2-raw-io.md §7) is done by the caller (example/test) in `f`.
#[instrument(skip(disk, f), fields(number = disk.number))]
pub fn for_each_chunk<F>(
    disk: &RawDisk,
    start_lba: u64,
    length_sectors: u64,
    mut f: F,
) -> Result<()>
where
    F: FnMut(&[u8]) -> Result<()>,
{
    let sector = disk.geometry.logical_sector_bytes as u64;
    let chunk_sectors = (CHUNK_BYTES / sector).max(1);
    let mut buf = AlignedBuf::new((chunk_sectors * sector) as usize)?;

    let mut lba = start_lba;
    let mut remaining = length_sectors;
    while remaining > 0 {
        let n = remaining.min(chunk_sectors);
        read_sectors(disk, lba, n as u32, &mut buf)?;
        let byte_len = (n * sector) as usize;
        f(&buf.as_slice()[..byte_len])?;
        lba += n;
        remaining -= n;
    }
    Ok(())
}

/// Maps Windows errors to ParqError (docs/v2-raw-io.md §6).
fn map_win_err(ctx: &str, e: &windows::core::Error) -> ParqError {
    const E_ACCESS_DENIED: i32 = -0x7FF8_FFFB; // 0x80070005
    const E_SHARING_VIOLATION: i32 = -0x7FF8_FFE0; // 0x80070020
    let code = e.code().0;
    if code == E_ACCESS_DENIED {
        return ParqError::Platform(format!(
            "{ctx}: access denied. Administrator rights are required, or the disk is in use ({e})"
        ));
    }
    if code == E_SHARING_VIOLATION {
        return ParqError::ValidationFailed(format!("{ctx}: the volume is in use ({e})"));
    }
    ParqError::Platform(format!("{ctx}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Only pure logic that can be tested without a disk. Raw handle tests belong to the VHD integration tests (Phase 1 harness).

    #[test]
    fn sector_count_divides_total() {
        let g = DiskGeometry {
            logical_sector_bytes: 512,
            total_bytes: 512 * 2048,
        };
        assert_eq!(g.sector_count(), 2048);
    }

    #[test]
    fn sector_count_zero_sector_is_zero_not_panic() {
        let g = DiskGeometry {
            logical_sector_bytes: 0,
            total_bytes: 12345,
        };
        assert_eq!(g.sector_count(), 0);
    }

    #[test]
    fn sector_count_4kn() {
        let g = DiskGeometry {
            logical_sector_bytes: 4096,
            total_bytes: 4096 * 100,
        };
        assert_eq!(g.sector_count(), 100);
    }

    #[test]
    fn aligned_buf_is_sector_aligned_and_usable() {
        let mut buf = AlignedBuf::new(4096).expect("alloc");
        assert_eq!(buf.ptr as usize % BUFFER_ALIGN, 0, "buffer is not aligned");
        // Check the memory is valid with a write/read round-trip.
        buf.as_mut_slice()[0] = 0xAB;
        buf.as_mut_slice()[4095] = 0xCD;
        assert_eq!(buf.as_slice()[0], 0xAB);
        assert_eq!(buf.as_slice()[4095], 0xCD);
    }
}
