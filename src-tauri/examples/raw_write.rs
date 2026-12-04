// Destructive tool to test the raw_io::write primitive on a **disposable VHD**.
// ⚠ This tool overwrites disk sectors. Never run it on a real data disk.
//
//   $env:PARQ_ENABLE_V2_DESTRUCTIVE=1
//   $env:PARQ_DEV_ALLOW_INTERNAL_DISKS=1   # needed because a VHD is on an internal bus
//   cargo run --example raw_write -- <disk_number> <max_size_bytes> [start_lba] [length_sectors]
//
// Safeguards (layered):
//   - raw_io::write::open_writable enforces the alpha gate + check_disk_writable (system disk blocked).
//   - This example adds a **size cap guard**: it stops immediately unless the target disk's total_bytes is
//     <= <max_size_bytes>. Only a small test VHD (e.g. 64 MiB) passes → a 10GB/100GB real disk physically
//     can't be the target. Even with a wrong disk number, nothing is written if the size doesn't fit.
//   - After writing, reads back and checks the SHA256 round-trip.
//
// Pattern: per sector, first 8B = absolute LBA (LE), rest = (LBA & 0xFF) ^ 0x5A. (similar to vhd-matrix.ps1)

#[cfg(windows)]
fn main() {
    use partix_lib::raw_io;
    use sha2::{Digest, Sha256};

    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("Usage: cargo run --example raw_write -- <disk_number> <max_size_bytes> [start_lba] [length_sectors]");
        std::process::exit(2);
    }
    let number: u32 = args[1].parse().unwrap_or_else(|_| {
        eprintln!("Failed to parse disk_number");
        std::process::exit(2);
    });
    let max_size_bytes: u64 = args[2].parse().unwrap_or_else(|_| {
        eprintln!("Failed to parse max_size_bytes");
        std::process::exit(2);
    });
    let start_lba: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(0);
    let length_sectors: u64 = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(64);

    // Writable handle (the alpha gate + disk guard are enforced inside open_writable).
    let disk = match raw_io::write::open_writable(number) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("open_writable failed: {e}");
            std::process::exit(1);
        }
    };

    let geo = disk.geometry();
    // Size cap guard: an extra line of defence specific to this example.
    if geo.total_bytes > max_size_bytes {
        eprintln!(
            "Guard stop: target disk size {} > cap {max_size_bytes}. Only small test VHDs are allowed.",
            geo.total_bytes
        );
        std::process::exit(1);
    }

    let sector = geo.logical_sector_bytes as usize;
    if start_lba + length_sectors > geo.sector_count() {
        eprintln!("Out of range: disk sector_count={}", geo.sector_count());
        std::process::exit(1);
    }

    // Generate the deterministic pattern.
    let mut data = vec![0u8; length_sectors as usize * sector];
    for s in 0..length_sectors {
        let abs_lba = start_lba + s;
        let base = s as usize * sector;
        data[base..base + 8].copy_from_slice(&abs_lba.to_le_bytes());
        let fill = ((abs_lba & 0xFF) as u8) ^ 0x5A;
        for b in &mut data[base + 8..base + sector] {
            *b = fill;
        }
    }
    let expected: [u8; 32] = Sha256::digest(&data).into();

    println!("== raw_write (PARTIALLY DESTRUCTIVE) PhysicalDrive{number} ==");
    println!("  total_bytes = {} (cap {max_size_bytes})", geo.total_bytes);
    println!("  write LBA {start_lba}..{} ({length_sectors} sectors)", start_lba + length_sectors);

    if let Err(e) = disk.write_sectors(start_lba, &data) {
        eprintln!("write_sectors failed: {e}");
        std::process::exit(1);
    }
    println!("  write done. expected sha256 = {}", hex(&expected));

    // Read-back round-trip (read-only path).
    drop(disk);
    let rdisk = match raw_io::open_physical_drive_readonly(number) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("read-back open failed: {e}");
            std::process::exit(1);
        }
    };
    let mut hasher = Sha256::new();
    if let Err(e) = raw_io::for_each_chunk(&rdisk, start_lba, length_sectors, |c| {
        hasher.update(c);
        Ok(())
    }) {
        eprintln!("read-back failed: {e}");
        std::process::exit(1);
    }
    let actual: [u8; 32] = hasher.finalize().into();
    println!("  readback sha256 = {}", hex(&actual));

    if actual == expected {
        println!("\n[PASS] write→read SHA256 round-trip matches. raw write primitive verified.");
    } else {
        eprintln!("\n[FAIL] Round-trip mismatch: the write is incorrect.");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("raw_write is Windows only.");
    std::process::exit(1);
}
