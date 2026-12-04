// CLI test harness for the 4 stages of NTFS partition resize.
//
//   PARQ_DEV_ALLOW_INTERNAL_DISKS=1 \
//     cargo run --example resize_partition -- <DiskNumber> <PartitionIndex> <NewSizeBytes>
//
// V1 only supports NTFS (Resize-Partition limitation). The start LBA is fixed; only the end boundary moves.
// When shrinking, unmovable files (MFT, page file, etc.) raise the min limit.

use std::io::{self, BufRead, Write};

use partix_lib::disk;
use partix_lib::partition;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!(
            "Usage: {} <DiskNumber> <PartitionIndex> <NewSizeBytes>",
            args.first()
                .map(String::as_str)
                .unwrap_or("resize_partition")
        );
        std::process::exit(2);
    }

    let disk_number: u32 = args[1].parse().unwrap_or_else(|e| {
        eprintln!("Failed to parse DiskNumber: {e}");
        std::process::exit(2);
    });
    let partition_index: u32 = args[2].parse().unwrap_or_else(|e| {
        eprintln!("Failed to parse PartitionIndex: {e}");
        std::process::exit(2);
    });
    let new_size_bytes: u64 = args[3].parse().unwrap_or_else(|e| {
        eprintln!("Failed to parse NewSizeBytes: {e}");
        std::process::exit(2);
    });

    let disks = disk::enumerate().unwrap_or_else(|e| {
        eprintln!("disk::enumerate failed: {e}");
        std::process::exit(1);
    });
    let Some(target_disk) = disks.into_iter().find(|d| d.number == disk_number) else {
        eprintln!("Disk number {disk_number} not found");
        std::process::exit(1);
    };
    let Some(target_partition) = target_disk
        .partitions
        .iter()
        .find(|p| p.index == partition_index)
    else {
        eprintln!(
            "Disk #{}: partition #{} not found",
            disk_number, partition_index
        );
        std::process::exit(1);
    };
    let partition_id = target_partition.id.clone();

    // Show the limits to the user first, so they know the allowed range before a plan is refused.
    let limits = match partition::query_resize_limits(&target_disk, &partition_id) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("Failed to query resize limits: {e}");
            std::process::exit(1);
        }
    };
    println!();
    println!("=== resize limits ===");
    println!("current : {}", format_bytes(limits.current_bytes));
    println!("min     : {}", format_bytes(limits.min_bytes));
    println!("max     : {}", format_bytes(limits.max_bytes));
    println!("====================");

    let plan = match partition::plan_resize_partition(&target_disk, &partition_id, new_size_bytes) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Plan refused: {e}");
            std::process::exit(1);
        }
    };

    println!();
    println!("=== plan ===");
    println!("operation       : resize_partition");
    println!(
        "disk            : #{} {}",
        plan.disk.number, plan.disk.model
    );
    println!(
        "partition       : #{} ({:?}, label=\"{}\")",
        plan.partition.index,
        plan.partition.file_system,
        plan.partition.label.as_deref().unwrap_or(""),
    );
    println!(
        "size            : {} → {}",
        format_bytes(plan.current_size_bytes),
        format_bytes(plan.new_size_bytes),
    );
    println!("summary         : {}", plan.summary);
    println!("============");
    println!();
    if plan.new_size_bytes < plan.current_size_bytes {
        println!("⚠ shrink: data at the end will be cut off. Make sure you have a backup.");
    } else {
        println!("ℹ extend: absorbs the unallocated space after the partition.");
    }
    let confirmation = if plan.disk.is_system && plan.partition.is_boot {
        format!(
            "RESIZE {}: {}",
            plan.partition.drive_letter.as_deref().unwrap_or("SYSTEM"),
            plan.disk.serial.as_deref().unwrap_or(&plan.disk.model)
        )
    } else {
        plan.disk.model.clone()
    };
    print!("Type the confirmation phrase exactly\n(\"{confirmation}\"): ");
    let _ = io::stdout().flush();

    let mut buf = String::new();
    if io::stdin().lock().read_line(&mut buf).is_err() {
        eprintln!("Could not read input");
        std::process::exit(1);
    }
    let typed = buf.trim();
    if typed != confirmation {
        eprintln!("Confirmation phrase mismatch, cancelling (input: {typed:?})");
        std::process::exit(1);
    }

    println!("Running...");
    if let Err(e) = partition::execute_resize_partition(plan) {
        eprintln!("Execution failed: {e}");
        std::process::exit(1);
    }
    println!("Done. Transaction log: %LOCALAPPDATA%\\Parq\\transactions\\");
}

fn format_bytes(b: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB"];
    let mut value = b as f64;
    let mut idx = 0;
    while value >= 1000.0 && idx + 1 < UNITS.len() {
        value /= 1000.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{b} B")
    } else {
        format!("{value:.1} {}", UNITS[idx])
    }
}
