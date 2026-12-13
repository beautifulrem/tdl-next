use std::sync::Arc;
use std::time::{Duration, Instant};

use tdl_core::{AppConfig, TransferId, TransferKind, TransferState, TransferTask};
use tdl_storage::StorageHandle;
use tempfile::tempdir;
use tokio::task::JoinSet;

use crate::bench_backend::{
    BenchFaultConfig, BenchInMemBackend, bench_download_options, bench_download_request,
    default_ns, fill_deterministic, open_bench_engine, seed_bench_messages,
};

use super::BenchOutput;

pub(super) async fn run_sqlite_kv_200(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const OPS: usize = 200;
    let val = "x".repeat(512);
    let keys: Vec<String> = (0..OPS).map(|i| format!("resume_key_{i:03}")).collect();

    let mut total_ns = 0u128;
    for i in 0..iters {
        let dir = tempdir()?;
        let st = StorageHandle::open_in_dir(&dir.path().join(format!("db_{i}"))).await?;

        let t0 = Instant::now();
        for k in &keys {
            st.save_app_metadata(k, &val, 1_700_000_000_000).await?;
        }
        for k in &keys {
            let got = st.get_app_metadata(k).await?.ok_or("missing key")?;
            assert_eq!(got.len(), val.len());
        }
        total_ns += t0.elapsed().as_nanos();
        st.shutdown().await?;
    }

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: total_ns as f64 / iters as f64,
        bytes_per_op: (OPS * 512 * 2) as u64,
        ops_per_iter: (OPS * 2) as u64,
        extra: serde_json::json!({}),
    })
}

pub(super) async fn run_sqlite_bitmap_200(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const OPS: usize = 200;
    const CHUNK: u64 = 512 * 1024;
    const TOTAL_SIZE: u64 = OPS as u64 * CHUNK;
    let mut total_ns = 0u128;

    for _ in 0..iters {
        let dir = tempdir()?;
        let st = StorageHandle::open_in_dir(dir.path()).await?;
        let task_id = TransferId::new();
        let mut task = TransferTask::new(
            default_ns(),
            TransferKind::Download,
            TOTAL_SIZE,
            1_700_000_000_000,
        );
        task.id = task_id;
        task.state = TransferState::Running;
        task.destination = Some(dir.path().join("bm.bin"));
        task.staging_path = Some(dir.path().join("bm.bin.part"));
        st.upsert_task(&task).await?;

        let t0 = Instant::now();
        for c in 0..OPS {
            st.mark_chunk_done(
                task_id,
                TOTAL_SIZE,
                c as u64 * CHUNK,
                CHUNK,
                None,
                1_700_000_000_000,
            )
            .await?;
        }
        st.flush().await?;
        let bm = st
            .get_resume_bitmap(task_id)
            .await?
            .ok_or("missing resume bitmap")?;
        assert_eq!(bm.completed_bytes(), TOTAL_SIZE);
        total_ns += t0.elapsed().as_nanos();
        st.shutdown().await?;
    }

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: total_ns as f64 / iters as f64,
        bytes_per_op: TOTAL_SIZE,
        ops_per_iter: OPS as u64,
        extra: serde_json::json!({}),
    })
}

pub(super) async fn run_f1_error_propagation(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const NUM_FILES: usize = 10;
    const FILE_SIZE: u64 = 1 << 20;

    let tmp = tempdir()?;
    let state_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir)?;

    let mut payload = vec![0u8; FILE_SIZE as usize];
    fill_deterministic(&mut payload, 0);
    let mut backend_inner = BenchInMemBackend::new(FILE_SIZE)
        .with_shared_payload(Arc::new(payload))
        .with_faults(BenchFaultConfig {
            fail_file_id: Some(3),
            fail_offset: 0,
            ..BenchFaultConfig::default()
        });
    let specs: Vec<(u64, String)> = (0..NUM_FILES)
        .map(|j| (FILE_SIZE, format!("f1_{j:02}.bin")))
        .collect();
    let sources = seed_bench_messages(&mut backend_inner, &specs);
    let engine = open_bench_engine(
        &state_dir,
        AppConfig {
            threads: 4,
            limit: 2,
            ..AppConfig::default()
        },
        Arc::new(backend_inner),
    )
    .await?;

    let mut completed_bytes = 0u128;
    let start = Instant::now();
    for i in 0..iters {
        let iter_dir = out_dir.join(format!("iter_{i}"));
        std::fs::create_dir_all(&iter_dir)?;
        let res = engine
            .submit_download(
                bench_download_options(iter_dir.clone(), sources.clone()),
                engine.cancel_token(),
            )
            .await;
        // File #3's error must not be swallowed: a partial batch returns a summary that
        // lists it as failed (only a batch where every item fails is an Err), and the
        // incomplete 3_f1_02.bin must never be finalized.
        let summary = res.map_err(|err| format!("expected a partial-batch summary: {err}"))?;
        assert_eq!(
            summary.failed.len(),
            1,
            "file #3 must be reported as failed: {:?}",
            summary.failed
        );
        assert_eq!(summary.completed.len(), NUM_FILES - 1);
        completed_bytes += summary
            .completed
            .iter()
            .map(|file| u128::from(file.total_bytes))
            .sum::<u128>();
        assert!(
            !iter_dir.join("3_f1_02.bin").exists(),
            "incomplete file #3 must NOT be finalized"
        );
        std::fs::remove_dir_all(&iter_dir)?;
    }
    let elapsed = start.elapsed();
    engine.shutdown().await?;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: (completed_bytes / iters as u128) as u64,
        ops_per_iter: NUM_FILES as u64,
        extra: serde_json::json!({ "error_propagated": true, "attempted_bytes": NUM_FILES as u64 * FILE_SIZE }),
    })
}

pub(super) async fn run_f2_stalled(
    scenario: &str,
    threads: usize,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const FILE_SIZE: u64 = 8 << 20;
    let tmp = tempdir()?;
    let state_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir)?;

    let mut payload = vec![0u8; FILE_SIZE as usize];
    fill_deterministic(&mut payload, 0);
    let backend = Arc::new(
        BenchInMemBackend::new(FILE_SIZE)
            .with_shared_payload(Arc::new(payload))
            .with_faults(BenchFaultConfig {
                chunk_delay: Some(Duration::from_millis(50)),
                stall_every_n: 4,
                stall_delay: Some(Duration::from_millis(150)),
                ..BenchFaultConfig::default()
            }),
    );
    let engine = open_bench_engine(
        &state_dir,
        AppConfig {
            threads,
            limit: 1,
            ..AppConfig::default()
        },
        Arc::clone(&backend),
    )
    .await?;

    let start = Instant::now();
    for i in 0..iters {
        let res = engine
            .run_download(
                bench_download_request(
                    out_dir.clone(),
                    format!("f2_{i}.bin"),
                    FILE_SIZE,
                    backend.doc_location(1),
                ),
                engine.cancel_token(),
            )
            .await?;
        assert_eq!(res.total_bytes, FILE_SIZE);
        std::fs::remove_file(&res.destination)?;
    }
    let elapsed = start.elapsed();
    engine.shutdown().await?;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: FILE_SIZE,
        ops_per_iter: 1,
        extra: serde_json::json!({ "threads": threads }),
    })
}

async fn measure_metadata_updates(
    st: &StorageHandle,
    existing_keys: usize,
    iters: usize,
) -> Result<Duration, Box<dyn std::error::Error>> {
    let values = ["y".repeat(512), "z".repeat(512)];
    for k in 0..existing_keys {
        st.save_app_metadata(&format!("seed_{k:04}"), &values[0], 1_700_000_000_000)
            .await?;
    }

    // Include the hot key in the initial count and change its bytes on every
    // iteration. SQLite can skip a page write for an identical update.
    let start = Instant::now();
    for i in 0..iters {
        st.save_app_metadata("seed_0000", &values[(i + 1) % 2], 1_700_000_000_000)
            .await?;
    }
    Ok(start.elapsed())
}

pub(super) async fn run_sqlite_overwrite_at_keys(
    scenario: &str,
    existing_keys: usize,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let st = StorageHandle::open_in_dir(dir.path()).await?;
    let elapsed = measure_metadata_updates(&st, existing_keys, iters).await?;
    st.shutdown().await?;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: 512,
        ops_per_iter: 1,
        extra: serde_json::json!({ "existing_keys": existing_keys, "alternating_values": true }),
    })
}

pub(super) async fn run_sqlite_concurrent8(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const TASKS: usize = 8;
    let val = Arc::new("z".repeat(256));
    let mut total_ns = 0u128;

    for _ in 0..iters {
        let dir = tempdir()?;
        let st = StorageHandle::open_in_dir(dir.path()).await?;
        let t0 = Instant::now();
        let mut set = JoinSet::new();
        for g in 0..TASKS {
            let s = st.clone();
            let v = Arc::clone(&val);
            set.spawn(async move {
                s.save_app_metadata(&format!("k_{g}"), &v, 1_700_000_000_000)
                    .await
            });
        }
        while let Some(r) = set.join_next().await {
            r??;
        }
        total_ns += t0.elapsed().as_nanos();
        // Verify zero lost updates (unlike Go DriverFile F4d)
        for g in 0..TASKS {
            assert!(
                st.get_app_metadata(&format!("k_{g}")).await?.is_some(),
                "lost concurrent key k_{g}"
            );
        }
        st.shutdown().await?;
    }

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: total_ns as f64 / iters as f64,
        bytes_per_op: (TASKS * 256) as u64,
        ops_per_iter: TASKS as u64,
        extra: serde_json::json!({ "zero_lost_updates": true }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn metadata_updates_always_change_an_existing_value() {
        let mut previous: Option<Vec<(String, String)>> = None;
        for iters in 0..=3 {
            let dir = tempdir().expect("temporary benchmark directory");
            let st = StorageHandle::open_in_dir(dir.path())
                .await
                .expect("storage");
            measure_metadata_updates(&st, 50, iters)
                .await
                .expect("updates");
            let rows = st.list_app_metadata_prefix("").await.expect("metadata");
            assert_eq!(rows.len(), 50);
            assert!(rows.iter().all(|(_, value)| value.len() == 512));
            if let Some(prior) = previous {
                let changes = rows.iter().zip(&prior).filter(|(a, b)| a != b).count();
                assert_eq!(changes, 1, "iteration {iters}");
            }
            previous = Some(rows);
            st.shutdown().await.expect("shutdown");
        }
    }
}
