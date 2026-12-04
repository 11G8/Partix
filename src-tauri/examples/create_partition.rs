// CLI test harness for the 4 stages of partition creation (plan → validate → preview → execute).
// A tool to validate the backend alone on a test disk such as Disk #1, before the frontend UI work.
//
// Usage:
//   PARQ_DEV_ALLOW_INTERNAL_DISKS=1 \
//     cargo run --example create_partition -- <DiskNumber> <Size> <FS> [Label]
//
//   <Size> = "max" or a number of bytes
//   <FS>   = FAT32 | exFAT | NTFS
//
// Before running, you must type the disk model to confirm. This enforces the "explicit confirmation at
// the preview stage" policy from safety-model.md in the CLI too.

use std::io::{self, BufRead, Write};

use partix_lib::disk::{self, FileSystemKind};
use partix_lib::partition::{self, SizeRequest};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 || args.len() > 5 {
        eprintln!(
            "Usage: {} <DiskNumber> <max|bytes> <FAT32|exFAT|NTFS> [Label]",
            args.first().map(String::as_str).unwrap_or("create_partition")
        );
        std::process::exit(2);
    }

    let disk_number: u32 = match args[1].parse() {
        Ok(n) => n,
        Err(e) => {
            eprintln!("Failed to parse DiskNumber: {e}");
            std::process::exit(2);
        }
    };

    let size_request = parse_size(&args[2]).unwrap_or_else(|e| {
        eprintln!("Failed to parse size: {e}");
        std::process::exit(2);
    });

    let file_system = parse_fs(&args[3]).unwrap_or_else(|e| {
        eprintln!("Failed to parse file system: {e}");
        std::process::exit(2);
    });

    let label = args.get(4).cloned();

    // Step 1: enumerate disks, find the target
    let disks = match disk::enumerate() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("disk::enumerate failed: {e}");
            std::process::exit(1);
        }
    };
    let Some(target) = disks.into_iter().find(|d| d.number == disk_number) else {
        eprintln!("Disk number {disk_number} not found");
        std::process::exit(1);
    };

    // Step 2 & 3: build the plan (includes the safety guard, read-only)
    let plan = match partition::plan_create_partition(&target, size_request, file_system, label) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Plan refused: {e}");
            std::process::exit(1);
        }
    };

    // Preview
    println!();
    println!("=== plan ===");
    println!("operation       : create_partition");
    println!(
        "disk            : #{} {} ({}, {:?}, {:?})",
        plan.disk.number,
        plan.disk.model,
        format_bytes(plan.disk.size_bytes),
        plan.disk.bus_type,
        plan.disk.partition_style,
    );
    println!("size            : {:?}", plan.size_request);
    println!("file system     : {:?}", plan.file_system);
    println!(
        "label           : {}",
        plan.label.as_deref().unwrap_or("(none)")
    );
    println!("initialize GPT  : {}", plan.initialize_as_gpt);
    println!("summary         : {}", plan.summary);
    println!("============");
    println!();
    print!(
        "To run this operation, type the disk model exactly\n(\"{}\"): ",
        plan.disk.model
    );
    let _ = io::stdout().flush();

    let mut buf = String::new();
    let stdin = io::stdin();
    if stdin.lock().read_line(&mut buf).is_err() {
        eprintln!("Could not read input");
        std::process::exit(1);
    }
    let typed = buf.trim();
    if typed != plan.disk.model {
        eprintln!("Model mismatch, cancelling (input: {typed:?})");
        std::process::exit(1);
    }

    // Step 4: execute
    println!("Running...");
    if let Err(e) = partition::execute_create_partition(plan) {
        eprintln!("Execution failed: {e}");
        std::process::exit(1);
    }
    println!("Done. Transaction log: %LOCALAPPDATA%\\Parq\\transactions\\");
}

fn parse_size(s: &str) -> Result<SizeRequest, String> {
    if s.eq_ignore_ascii_case("max") {
        return Ok(SizeRequest::UseMaximum);
    }
    s.parse::<u64>()
        .map(SizeRequest::Bytes)
        .map_err(|e| format!("{e}"))
}

fn parse_fs(s: &str) -> Result<FileSystemKind, String> {
    match s.to_ascii_uppercase().as_str() {
        "FAT32" => Ok(FileSystemKind::Fat32),
        "EXFAT" => Ok(FileSystemKind::ExFat),
        "NTFS" => Ok(FileSystemKind::Ntfs),
        other => Err(format!("Unsupported file system: {other}")),
    }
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
