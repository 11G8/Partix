// Destructive tool to test move_engine on a **disposable VHD**.
// ⚠ Moves disk sectors (copy + overwrite). Do not run it on a real data disk.
//
//   $env:PARQ_ENABLE_V2_DESTRUCTIVE=1; $env:PARQ_DEV_ALLOW_INTERNAL_DISKS=1
//   cargo run --example move_region -- <disk> <max_bytes> <src_lba> <dst_lba> <len_sectors> <ckpt> [kill_at] [kill_phase]
//
// Safeguards: the alpha gate + disk guard of open_writable + this example's size cap (max_bytes) guard.
// kill_phase: before_cursor (after the data flush, before the checkpoint) | after_cursor (default).

#[cfg(windows)]
fn main() {
    use std::path::PathBuf;

    use partix_lib::move_engine;

    let a: Vec<String> = std::env::args().collect();
    if a.len() < 7 {
        eprintln!("Usage: move_region <disk> <max_bytes> <src_lba> <dst_lba> <len_sectors> <ckpt> [kill_at]");
        std::process::exit(2);
    }
    let disk: u32 = a[1].parse().unwrap();
    let max_bytes: u64 = a[2].parse().unwrap();
    let src_lba: u64 = a[3].parse().unwrap();
    let dst_lba: u64 = a[4].parse().unwrap();
    let len: u64 = a[5].parse().unwrap();
    let ckpt = PathBuf::from(&a[6]);
    let kill_at: Option<u64> = a.get(7).and_then(|s| s.parse().ok());
    let kill_phase = a.get(8).map(String::as_str).unwrap_or("after_cursor");
    if !matches!(kill_phase, "before_cursor" | "after_cursor") {
        eprintln!("kill_phase must be before_cursor or after_cursor");
        std::process::exit(2);
    }

    let plan = match move_engine::plan_move(disk, src_lba, dst_lba, len) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("plan_move failed: {e}");
            std::process::exit(1);
        }
    };
    println!(
        "plan: disk#{disk} src={src_lba} dst={dst_lba} len={len} dir={:?}",
        plan.direction
    );

    // Size cap guard: even if open_writable succeeds, block the move if the target disk is larger than the cap.
    // (plan_move doesn't open the disk, so instead of checking the geometry there, a read-only open checks it before execute.)
    if let Ok(rd) = partix_lib::raw_io::open_physical_drive_readonly(disk) {
        if rd.geometry().total_bytes > max_bytes {
            eprintln!(
                "Guard stop: disk size {} > cap {max_bytes}",
                rd.geometry().total_bytes
            );
            std::process::exit(1);
        }
    }

    let events = |event: move_engine::MoveEvent| match event {
        move_engine::MoveEvent::DataFlushed { chunk, total }
            if kill_phase == "before_cursor" && kill_at == Some(chunk) =>
        {
            eprintln!("  [KILL] abort after chunk {chunk}/{total} flush, before checkpoint");
            std::process::abort();
        }
        move_engine::MoveEvent::CheckpointPersisted { chunk, total } => {
            println!("  chunk {chunk}/{total}");
            if kill_phase == "after_cursor" && kill_at == Some(chunk) {
                eprintln!("  [KILL] abort after chunk {chunk} checkpoint");
                std::process::abort();
            }
        }
        _ => {}
    };

    match move_engine::execute_move_with_events(&plan, &ckpt, events) {
        Ok(o) => {
            println!(
                "[PASS] Move complete (resumed={}) dir={:?} chunks={} sha256={}",
                o.resumed, o.direction, o.chunks, o.sha256
            );
        }
        Err(e) => {
            eprintln!("execute_move failed: {e}");
            std::process::exit(1);
        }
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("move_region is Windows only.");
    std::process::exit(1);
}
