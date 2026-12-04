// Tool to check the read-only WMI calls of disk::enumerate() and the safety guard results without the GUI.
//
//   cargo run --example enumerate
//
// Prints disk/partition info + each disk's safety check result. Writes nothing.
// If you need to work on internal disks, run with PARQ_DEV_ALLOW_INTERNAL_DISKS=1.

use partix_lib::{disk, safety};

fn main() {
    let disks = match disk::enumerate() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("disk::enumerate failed: {e}");
            std::process::exit(1);
        }
    };

    println!("== {} disks ==\n", disks.len());
    for d in &disks {
        let writable = match safety::check_disk_writable(d) {
            Ok(()) => "WRITABLE".to_string(),
            Err(e) => format!("BLOCKED ({e})"),
        };
        println!(
            "Disk #{} {} ({:?}, {:?}) size={} GB system={} read_only={} removable={} → {writable}",
            d.number,
            d.model,
            d.bus_type,
            d.partition_style,
            d.size_bytes / 1_000_000_000,
            d.is_system,
            d.is_read_only,
            d.is_removable,
        );
        println!("  id={} serial={:?}", d.id, d.serial);
        for p in &d.partitions {
            println!(
                "  Part #{} offset={:>13} size={:>13} letter={:?} fs={:?} label={:?} bitlocker={:?} boot={} sys={} hidden={} in_use={}",
                p.index,
                p.offset_bytes,
                p.size_bytes,
                p.drive_letter,
                p.file_system,
                p.label,
                p.bitlocker_status,
                p.is_boot,
                p.is_system,
                p.is_hidden,
                p.is_in_use,
            );
        }
        println!();
    }
}
