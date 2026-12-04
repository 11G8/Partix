// kill-test harness (mock). docs/v2-test-infrastructure.md §3, docs/v2-checkpoint-format.md §3·§4.
//
//   cargo run --example kill_test
//
// **Does not touch any disk.** Since the real move engine doesn't exist yet, it runs "chunk copy +
// checkpoint" as a mock move on temporary files to self-check the harness mechanism (force-kill child → restart → recover → integrity).
// Invariants checked:
//
//   checkpoint write order (§3): (1) data write → (2) flush → (3) record cursor (chunks_done) → fsync.
//   Whenever it dies, on restart dst must be recovered byte-exact to src (idempotent re-copy).
//
// One binary acts as both parent (harness) and child (mock mover). PARQ_KILLTEST_CHILD=1 means child.
// The child calls process::abort() at a deterministic point given by KILL_AT_CHUNK / KILL_PHASE → simulates a power cut.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const CHUNK_BYTES: usize = 4096;
const TOTAL_CHUNKS: u64 = 16;

#[derive(Serialize, Deserialize, Default)]
struct Checkpoint {
    chunks_done: u64,
    total: u64,
}

fn env_child() -> bool {
    std::env::var("PARQ_KILLTEST_CHILD").as_deref() == Ok("1")
}

fn main() {
    if env_child() {
        child_main();
    } else {
        std::process::exit(parent_main());
    }
}

// ---------- Child: mock move (checkpoint order §3) ----------

fn child_main() {
    let src = PathBuf::from(std::env::var("KT_SRC").expect("KT_SRC"));
    let dst = PathBuf::from(std::env::var("KT_DST").expect("KT_DST"));
    let ckpt = PathBuf::from(std::env::var("KT_CKPT").expect("KT_CKPT"));
    let kill_at: Option<u64> = std::env::var("KILL_AT_CHUNK").ok().and_then(|s| s.parse().ok());
    // "before_cursor" = after the data flush / before recording the cursor (between 3↔4 in §3). "after_cursor" = after recording the cursor.
    let kill_phase = std::env::var("KILL_PHASE").unwrap_or_else(|_| "before_cursor".into());

    // Load checkpoint → decide where to resume (§4 copying recovery).
    let mut cp: Checkpoint = fs::read_to_string(&ckpt)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Checkpoint {
            chunks_done: 0,
            total: TOTAL_CHUNKS,
        });
    if cp.total == 0 {
        cp.total = TOTAL_CHUNKS;
    }

    let mut fsrc = File::open(&src).expect("open src");
    let mut fdst = OpenOptions::new().write(true).open(&dst).expect("open dst");

    let mut buf = vec![0u8; CHUNK_BYTES];
    for i in cp.chunks_done..cp.total {
        let off = i * CHUNK_BYTES as u64;

        // (1) read the src chunk
        fsrc.seek(SeekFrom::Start(off)).unwrap();
        fsrc.read_exact(&mut buf).unwrap();

        // (2) write the dst chunk + (3) flush (simulates reaching the medium)
        fdst.seek(SeekFrom::Start(off)).unwrap();
        fdst.write_all(&buf).unwrap();
        fdst.sync_all().unwrap();

        // kill-point: data flushed but cursor not yet → checks this chunk is re-copied on restart (idempotent).
        if kill_at == Some(i) && kill_phase == "before_cursor" {
            std::process::abort();
        }

        // (4) advance cursor + fsync (§3: cursor after data)
        cp.chunks_done = i + 1;
        write_checkpoint(&ckpt, &cp);

        // kill-point: after the cursor is recorded → checks it resumes from the next chunk on restart.
        if kill_at == Some(i) && kill_phase == "after_cursor" {
            std::process::abort();
        }
    }
    // Normal completion. (Mock, so the partition table update step is skipped.)
    std::process::exit(0);
}

fn write_checkpoint(path: &Path, cp: &Checkpoint) {
    // Reuses the tmp→rename→fsync pattern from transaction/mod.rs (atomic replace).
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_vec(cp).unwrap();
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&tmp)
        .unwrap();
    f.write_all(&json).unwrap();
    f.sync_all().unwrap();
    drop(f);
    fs::rename(&tmp, path).unwrap();
}

// ---------- Parent: harness ----------

struct Scenario {
    name: &'static str,
    kill_at: Option<u64>,
    phase: &'static str,
}

fn parent_main() -> i32 {
    let dir = std::env::temp_dir().join("parq-killtest");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let src = dir.join("src.bin");
    let dst = dir.join("dst.bin");
    let ckpt = dir.join("move.ckpt.json");

    // src: stamp pattern per chunk (to detect offset/alignment errors). dst: zero-initialized.
    let src_sha = make_src(&src);

    let scenarios = [
        Scenario { name: "no-kill baseline", kill_at: None, phase: "before_cursor" },
        Scenario { name: "kill@0 before_cursor", kill_at: Some(0), phase: "before_cursor" },
        Scenario { name: "kill@7 before_cursor (idempotent re-copy)", kill_at: Some(7), phase: "before_cursor" },
        Scenario { name: "kill@7 after_cursor (resume next)", kill_at: Some(7), phase: "after_cursor" },
        Scenario { name: "kill@15 (last) before_cursor", kill_at: Some(15), phase: "before_cursor" },
    ];

    let exe = std::env::current_exe().unwrap();
    let mut passed = 0;
    let mut failed = 0;

    for s in &scenarios {
        // Reset dst + remove checkpoint (clean start).
        zero_fill(&dst, TOTAL_CHUNKS * CHUNK_BYTES as u64);
        let _ = fs::remove_file(&ckpt);

        // First run: if a kill-point is set, the child must abort.
        if let Some(k) = s.kill_at {
            let status = spawn_child(&exe, &src, &dst, &ckpt, Some(k), s.phase);
            if status.success() {
                println!("  [FAIL] {}: child exited normally instead of aborting", s.name);
                failed += 1;
                continue;
            }
        }

        // Second (or only) run: no kill → must recover/finish.
        let status = spawn_child(&exe, &src, &dst, &ckpt, None, s.phase);
        if !status.success() {
            println!("  [FAIL] {}: recovery run exited with failure ({status:?})", s.name);
            failed += 1;
            continue;
        }

        // Integrity: dst == src (byte-exact).
        let dst_sha = sha256_file(&dst);
        if dst_sha == src_sha {
            println!("  [PASS] {}", s.name);
            passed += 1;
        } else {
            println!("  [FAIL] {}: dst SHA mismatch (corrupted after recovery)", s.name);
            failed += 1;
        }
    }

    let _ = fs::remove_dir_all(&dir);
    println!("\nkill-test mock: {passed} passed, {failed} failed");
    i32::from(failed != 0)
}

fn spawn_child(
    exe: &Path,
    src: &Path,
    dst: &Path,
    ckpt: &Path,
    kill_at: Option<u64>,
    phase: &str,
) -> std::process::ExitStatus {
    let mut cmd = std::process::Command::new(exe);
    cmd.env("PARQ_KILLTEST_CHILD", "1")
        .env("KT_SRC", src)
        .env("KT_DST", dst)
        .env("KT_CKPT", ckpt)
        .env("KILL_PHASE", phase);
    if let Some(k) = kill_at {
        cmd.env("KILL_AT_CHUNK", k.to_string());
    } else {
        cmd.env_remove("KILL_AT_CHUNK");
    }
    cmd.status().expect("failed to spawn child process")
}

fn make_src(path: &Path) -> [u8; 32] {
    let mut f = File::create(path).unwrap();
    for i in 0..TOTAL_CHUNKS {
        // Chunk i is filled with the value (i*7+13) → copying from a wrong offset is caught by a SHA mismatch.
        let val = ((i.wrapping_mul(7).wrapping_add(13)) & 0xFF) as u8;
        f.write_all(&vec![val; CHUNK_BYTES]).unwrap();
    }
    f.sync_all().unwrap();
    drop(f);
    sha256_file(path)
}

fn zero_fill(path: &Path, len: u64) {
    let f = File::create(path).unwrap();
    f.set_len(len).unwrap();
    f.sync_all().unwrap();
}

fn sha256_file(path: &Path) -> [u8; 32] {
    let mut f = File::open(path).unwrap();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    hasher.finalize().into()
}
