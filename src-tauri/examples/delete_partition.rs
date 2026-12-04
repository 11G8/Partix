// CLI test harness for the 4 stages of partition deletion.
//
//   PARQ_DEV_ALLOW_INTERNAL_DISKS=1 \
//     cargo run --example delete_partition -- <DiskNumber> <PartitionIndex>
//
// safety::check_partition_destructive refuses mounted partitions, so remove the drive letter first
// (`Remove-PartitionAccessPath` or Windows Disk Management).

use std::io::{self, BufRead, Write};

use partix_lib::disk;
use partix_lib::partition;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!(
            "Usage: {} <DiskNumber> <PartitionIndex>",
            args.first().map(String::as_str).unwrap_or("delete_partition")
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

    let plan = match partition::plan_delete_partition(&target_disk, &partition_id) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Plan refused: {e}");
            std::process::exit(1);
        }
    };

    println!();
    println!("=== plan ===");
    println!("operation       : delete_partition");
    println!(
        "disk            : #{} {}",
        plan.disk.number, plan.disk.model
    );
    println!(
        "partition       : #{} ({}, {:?}, label=\"{}\")",
        plan.partition.index,
        format_bytes(plan.partition.size_bytes),
        plan.partition.file_system,
        plan.partition.label.as_deref().unwrap_or(""),
    );
    println!("summary         : {}", plan.summary);
    println!("============");
    println!();
    println!("⚠ This operation permanently destroys data. It cannot be undone.");
    print!(
        "To confirm, type the disk model exactly\n(\"{}\"): ",
        plan.disk.model
    );
    let _ = io::stdout().flush();

    let mut buf = String::new();
    if io::stdin().lock().read_line(&mut buf).is_err() {
        eprintln!("Could not read input");
        std::process::exit(1);
    }
    let typed = buf.trim();
    if typed != plan.disk.model {
        eprintln!("Model mismatch, cancelling (input: {typed:?})");
        std::process::exit(1);
    }

    println!("Running...");
    if let Err(e) = partition::execute_delete_partition(plan) {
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
