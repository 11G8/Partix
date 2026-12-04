// Tool to check the read-only foundation of raw_io (open + geometry + sector read) without the GUI.
// **Read-only.** Writes nothing. For self-checking docs/v2-raw-io.md §7 (PR3 gate).
//
//   cargo run --example raw_read -- <disk_number> [start_lba] [length_sectors]
//
// Examples:
//   cargo run --example raw_read -- 2                # disk 2, first 32 sectors
//   cargo run --example raw_read -- 2 2048 4096      # disk 2, 4096 sectors from LBA 2048
//
// Must be run from an admin PowerShell (raw handle). Check the target disk number with Get-Disk.
// ※ Read-only, so there is no data risk, but disk numbers can change between runs, so check every time.
//
// SHA256 round-trip: the sha256 printed by this example **must match** the value of
// `scripts/hash-region.ps1 -DiskNumber N -StartLba L -LengthSectors C` for the same range
// (docs/v2-raw-io.md §7, PR3 gate). The hash is computed by streaming with for_each_chunk; raw_io itself
// still has no hashing dependency (sha2 is a dev-dependency, example/test only).

#[cfg(windows)]
fn main() {
    use partix_lib::raw_io;
    use sha2::{Digest, Sha256};

    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!(
            "Usage: cargo run --example raw_read -- <disk_number> [start_lba] [length_sectors]"
        );
        std::process::exit(2);
    }
    let number: u32 = match args[1].parse() {
        Ok(n) => n,
        Err(_) => {
            eprintln!("Failed to parse disk_number: {:?}", args[1]);
            std::process::exit(2);
        }
    };
    let start_lba: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let length_sectors: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(32);

    let disk = match raw_io::open_physical_drive_readonly(number) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("open failed: {e}");
            std::process::exit(1);
        }
    };

    let geo = disk.geometry();
    println!("== PhysicalDrive{number} (read-only) ==");
    println!("  logical_sector_bytes = {}", geo.logical_sector_bytes);
    println!("  total_bytes          = {}", geo.total_bytes);
    println!("  sector_count         = {}", geo.sector_count());
    println!(
        "  read range           = LBA {}..{} ({} sectors)\n",
        start_lba,
        start_lba + length_sectors,
        length_sectors
    );

    let mut hasher = Sha256::new();
    let mut bytes: u64 = 0;
    let mut first_chunk_dumped = false;

    let result = raw_io::for_each_chunk(&disk, start_lba, length_sectors, |chunk| {
        if !first_chunk_dumped {
            print!("  first 64 bytes:");
            for (i, b) in chunk.iter().take(64).enumerate() {
                if i % 16 == 0 {
                    print!("\n    ");
                }
                print!("{b:02x} ");
            }
            println!("\n");
            first_chunk_dumped = true;
        }
        hasher.update(chunk);
        bytes += chunk.len() as u64;
        Ok(())
    });

    match result {
        Ok(()) => {
            let digest = hasher.finalize();
            let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
            println!("  bytes_read = {bytes}");
            println!("  sha256     = {hex}");
            println!(
                "\nCompare with: scripts/hash-region.ps1 -DiskNumber {number} -StartLba {start_lba} -LengthSectors {length_sectors}"
            );
            println!("Read-only check complete. Nothing was written to the disk.");
        }
        Err(e) => {
            eprintln!("read failed: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("raw_read is Windows only.");
    std::process::exit(1);
}
