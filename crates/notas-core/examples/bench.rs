//! Benchmark harness for the performance budgets that are measurable in the core crate.
//!
//! Run with:
//!   cargo run --release -p notas-core --example bench

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use notas_core::index::Index;
use notas_core::sync::{
    CryptoContext, SyncOptions, SyncOutcome, SyncReport, VaultSecrets, run_sync,
};
use object_store::memory::InMemory;

const NOTE_COUNT: usize = 10_000;
const BIG_NOTE_BYTES: usize = 1024 * 1024;

fn millis(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn completed(outcome: SyncOutcome) -> Result<SyncReport> {
    match outcome {
        SyncOutcome::Completed(report) => Ok(report),
        SyncOutcome::ConfirmationRequired(plan) => {
            anyhow::bail!(
                "benchmark unexpectedly planned {} deletions",
                plan.deletions.len()
            )
        }
    }
}

fn generate_vault(root: &Path) -> Result<()> {
    for index in 0..NOTE_COUNT {
        let folder = format!("folder-{:02}", index % 32);
        let dir = root.join(&folder);
        if index < 32 {
            fs::create_dir_all(&dir)?;
        }
        let mut content = format!(
            "# Note {index}\n\nThis note belongs to {folder}. It mentions the quick brown fox, \
             project planning, release checklists, and a unique marker item-{index:05}.\n\n"
        );
        content.push_str("本地优先的笔记软件，支持中文搜索与 S3 同步。\n\n");
        content.push_str(&format!("- [ ] task {}\n- [x] done item\n", index % 17));
        fs::write(dir.join(format!("note-{index:05}.md")), content)?;
    }

    let paragraph = "A long paragraph used to measure Markdown rendering and preview refresh. \
                     The quick brown fox jumps over the lazy dog while notes stay local first. \
                     本地优先的笔记软件支持高性能编辑与同步。\n\n";
    let mut big = String::with_capacity(BIG_NOTE_BYTES + 256);
    big.push_str("# Large document\n\n");
    while big.len() < BIG_NOTE_BYTES {
        big.push_str(paragraph);
    }
    fs::write(root.join("big.md"), big)?;
    Ok(())
}

fn main() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().join("vault");
    fs::create_dir_all(&root)?;
    let generate_start = Instant::now();
    generate_vault(&root)?;
    eprintln!(
        "generated {} notes + 1MB doc in {:.1} ms",
        NOTE_COUNT,
        millis(generate_start)
    );

    let index_path = dir.path().join("data/index.sqlite");
    let open_start = Instant::now();
    let mut index = Index::open(&index_path)?;
    let open_ms = millis(open_start);
    let build_start = Instant::now();
    let report = index.sync_with_vault(&root, false)?;
    let build_ms = millis(build_start);
    println!("index_open_ms: {open_ms:.2}");
    println!(
        "index_build_10k_ms: {:.2} (added {}, skipped_non_utf8 {})",
        build_ms, report.added, report.skipped_non_utf8
    );

    let incremental_start = Instant::now();
    let report = index.sync_with_vault(&root, false)?;
    println!(
        "index_incremental_unchanged_ms: {:.2} (unchanged {})",
        millis(incremental_start),
        report.unchanged
    );

    for (label, query) in [
        ("search_english", "unique marker item-09999"),
        ("search_english_common", "project planning"),
        ("search_chinese_trigram", "本地优先"),
        ("search_short_like_fallback", "同步"),
    ] {
        let start = Instant::now();
        let hits = index.search(query, 50)?;
        println!(
            "{label}_ms: {:.2} (hits {}, first {:?} line {})",
            millis(start),
            hits.len(),
            hits.first().map(|hit| hit.title.as_str()),
            hits.first().map(|hit| hit.line).unwrap_or(0)
        );
    }

    let start = Instant::now();
    let hits = index.quick_open("note-0999", 50)?;
    println!("quick_open_ms: {:.2} (hits {})", millis(start), hits.len());
    println!("indexed_note_count: {}", index.note_count()?);
    drop(index);

    // 1 MB file read + BLAKE3 hash.
    let big_path = root.join("big.md");
    let start = Instant::now();
    let big_bytes = fs::read(&big_path)?;
    let hash = blake3::hash(&big_bytes).to_hex().to_string();
    println!(
        "big_note_read_hash_ms: {:.2} ({} bytes, hash prefix {})",
        millis(start),
        big_bytes.len(),
        &hash[..8]
    );
    drop(big_bytes);

    // Full in-memory sync: initial publish and an unchanged convergence pass.
    let store = Arc::new(InMemory::new());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let state_path = dir.path().join("data/sync_state.json");
    let device_id = "bench-device";
    let now = 1_800_000_000;
    runtime.block_on(async {
        let options = SyncOptions::new(&root, &state_path, "notas", device_id, now);
        let start = Instant::now();
        let result = completed(run_sync(store.as_ref(), &options).await?)?;
        println!(
            "sync_initial_10k_ms: {:.2} (uploaded {}, entries {})",
            millis(start),
            result.uploaded,
            result.active_entries
        );
        let start = Instant::now();
        let result = completed(run_sync(store.as_ref(), &options).await?)?;
        println!(
            "sync_unchanged_10k_ms: {:.2} (uploaded {}, downloaded {}, conflicts {})",
            millis(start),
            result.uploaded,
            result.downloaded,
            result.conflicts
        );

        let encrypted_store = Arc::new(InMemory::new());
        let encrypted_state_path = dir.path().join("data/sync_state_encrypted.json");
        let security = VaultSecrets::generate(
            CryptoContext::new(
                "0198a000-0000-7000-8000-0000000000ef",
                "benchmark-keyset",
                1,
            ),
            device_id,
        )?;
        let encrypted_options = SyncOptions::new(
            &root,
            &encrypted_state_path,
            "notas-encrypted",
            device_id,
            now,
        )
        .with_security(&security)
        .with_encrypted_bootstrap();
        let start = Instant::now();
        let result = completed(run_sync(encrypted_store.as_ref(), &encrypted_options).await?)?;
        println!(
            "sync_e2ee_initial_10k_ms: {:.2} (uploaded {}, entries {})",
            millis(start),
            result.uploaded,
            result.active_entries
        );
        let start = Instant::now();
        let result = completed(run_sync(encrypted_store.as_ref(), &encrypted_options).await?)?;
        println!(
            "sync_e2ee_unchanged_10k_ms: {:.2} (uploaded {}, downloaded {}, conflicts {})",
            millis(start),
            result.uploaded,
            result.downloaded,
            result.conflicts
        );
        Ok::<(), anyhow::Error>(())
    })?;

    #[cfg(not(windows))]
    if let Ok(status) = fs::read_to_string("/proc/self/status")
        && let Some(line) = status.lines().find(|line| line.starts_with("VmRSS:"))
    {
        println!("process_{}", line.trim());
    }
    #[cfg(windows)]
    println!("process_VmRSS:    {} kB", working_set_kilobytes());
    Ok(())
}

/// Resident set size of this process in kilobytes, reported like `VmRSS` on Linux.
#[cfg(windows)]
fn working_set_kilobytes() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS>()).unwrap_or_default(),
        ..Default::default()
    };
    // SAFETY: `counters` is a valid output buffer whose `cb` holds its own size.
    let retrieved =
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if retrieved != 0 {
        counters.WorkingSetSize as u64 / 1024
    } else {
        0
    }
}
