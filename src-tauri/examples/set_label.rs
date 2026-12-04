// CLI test harness for the 4-stage label change pattern.
//
//   PARQ_DEV_ALLOW_INTERNAL_DISKS=1 \
//     cargo run --example set_label -- <DiskNumber> <PartitionIndex> <NewLabel>
//
// Runs after confirming by typing the disk model: preview is enforced the same way as in create_partition.

use std::io::{self, BufRead, Write};

use partix_lib::disk;
use partix_lib::partition;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        eprintln!(
            "Usage: {} <DiskNumber> <PartitionIndex> <NewLabel>",
            args.first().map(String::as_str).unwrap_or("set_label")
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
    let new_label = args[3].clone();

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

    let plan = match partition::plan_set_label(&target_disk, &partition_id, new_label) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Plan refused: {e}");
            std::process::exit(1);
        }
    };

    println!();
    println!("=== plan ===");
    println!("operation       : set_label");
    println!(
        "disk            : #{} {}",
        plan.disk.number, plan.disk.model
    );
    println!(
        "partition       : #{} ({}: {} → {})",
        plan.partition.index,
        plan.partition.drive_letter.as_deref().unwrap_or(""),
        plan.partition.label.as_deref().unwrap_or("(none)"),
        plan.new_label,
    );
    println!("file system     : {:?}", plan.partition.file_system);
    println!("summary         : {}", plan.summary);
    println!("============");
    println!();
    print!(
        "To run this operation, type the disk model exactly\n(\"{}\"): ",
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
    if let Err(e) = partition::execute_set_label(plan) {
        eprintln!("Execution failed: {e}");
        std::process::exit(1);
    }
    println!("Done. Transaction log: %LOCALAPPDATA%\\Parq\\transactions\\");
}
