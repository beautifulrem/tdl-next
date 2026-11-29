use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tdl_core::{
    AppConfig, MediaDescriptor, OriginRef, PeerIdKind, PeerRefData, TransferId, TransferKind,
    TransferState, TransferTask,
};
use tdl_engine::{DownloadOptions, KernelDownloadRequest};
use tdl_storage::StorageHandle;
use tempfile::tempdir;
use tokio::task::JoinSet;

use crate::bench_backend::{
    BenchFaultConfig, BenchInMemBackend, default_ns, fill_deterministic, open_bench_engine,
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
    let peer = PeerRefData {
        id: 1000,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    let mut sources = Vec::with_capacity(NUM_FILES);
    for j in 0..NUM_FILES {
        let msg_id = (j + 1) as i32;
        backend_inner.seed_message(
            peer.clone(),
            msg_id,
            (j + 1) as i64,
            FILE_SIZE,
            &format!("f1_{j:02}.bin"),
        );
        sources.push(format!("https://t.me/bench/{msg_id}"));
    }
    let backend = Arc::new(backend_inner);
    let engine = open_bench_engine(
        &state_dir,
        AppConfig {
            threads: 4,
            limit: 2,
            ..AppConfig::default()
        },
        backend,
    )
    .await?;

    let start = Instant::now();
    for i in 0..iters {
        let iter_dir = out_dir.join(format!("iter_{i}"));
        std::fs::create_dir_all(&iter_dir)?;
        let res = engine
            .submit_download(
                DownloadOptions {
                    namespace: default_ns(),
                    dir: iter_dir.clone(),
                    template: "{{ .MessageID }}_{{ .FileName }}".to_string(),
                    sources: sources.clone(),
                    overwrite: true,
                    restart: true,
                    ..DownloadOptions::default()
                },
                engine.cancel_token(),
            )
            .await;
        // Rust must NOT swallow file #3's error and must NOT finalize 3_f1_02.bin!
        assert!(res.is_err(), "expected submit_download to propagate error");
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
        bytes_per_op: NUM_FILES as u64 * FILE_SIZE,
        ops_per_iter: NUM_FILES as u64,
        extra: serde_json::json!({ "error_propagated": true }),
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
        let name = format!("f2_{i}.bin");
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: default_ns(),
                    media: MediaDescriptor {
                        file_name: Some(name.clone()),
                        mime_type: Some("application/octet-stream".into()),
                        size: Some(FILE_SIZE),
                        location: backend.doc_location(1),
                        origin: OriginRef::Unknown,
                        message_date: None,
                        grouped_id: None,
                        caption: None,
                    },
                    base_dir: out_dir.clone(),
                    relative_path: PathBuf::from(&name),
                    create_base_dir: false,
                    overwrite: true,
                    restart: true,
                    pause_on_cancel: true,
                    takeout: None,
                },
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

pub(super) async fn run_sqlite_overwrite_at_keys(
    scenario: &str,
    existing_keys: usize,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let st = StorageHandle::open_in_dir(dir.path()).await?;
    let val = "y".repeat(512);
    for k in 0..existing_keys {
        st.save_app_metadata(&format!("seed_{k:04}"), &val, 1_700_000_000_000)
            .await?;
    }

    let start = Instant::now();
    for _ in 0..iters {
        st.save_app_metadata("hot_key", &val, 1_700_000_000_000)
            .await?;
    }
    let elapsed = start.elapsed();
    st.shutdown().await?;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: 512,
        ops_per_iter: 1,
        extra: serde_json::json!({ "existing_keys": existing_keys }),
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
