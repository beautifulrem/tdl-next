use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use sha2::{Digest as _, Sha256};
use tdl_core::{
    AppConfig, MediaDescriptor, Namespace, OriginRef, PeerIdKind, PeerRefData, TransferState,
};
use tdl_engine::{
    DownloadOptions, EngineConfig, EngineHandle, KernelDownloadRequest, KernelUploadRequest,
};
use tdl_protocol::{BackendConfig, GrammersBackend, MtprotoBackend, ProxyConfig};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::MockTelegramCluster;
use tempfile::tempdir;
use tokio::task::JoinSet;

use crate::bench_backend::{
    BenchInMemBackend, default_ns, deterministic_byte, fill_deterministic, open_bench_engine,
    sha256_file_stream,
};
use crate::parity_scenarios::{BenchOutput, run_serve_ranges};

pub async fn run_r5_transfer_scenario(
    scenario: &str,
    iters: usize,
) -> Result<Option<BenchOutput>, Box<dyn std::error::Error>> {
    let out = match scenario {
        "S8b_mid_range_16x256kib" => {
            run_serve_ranges(scenario, 16 << 20, 256 << 10, 16, iters, true).await?
        }
        "R5_1a_mtproto_1mib" => run_mtproto_dl(scenario, 1 << 20, 4, 4, iters).await?,
        "R5_1a_mtproto_16mib" => run_mtproto_dl(scenario, 16 << 20, 4, 4, iters).await?,
        "R5_1a_mtproto_64mib" => run_mtproto_dl(scenario, 64 << 20, 4, 4, iters).await?,
        "R5_1a_mtproto_256mib" => run_mtproto_dl(scenario, 256 << 20, 4, 4, iters).await?,
        "R5_1b_dl_1gib" => run_large_inmem_dl(scenario, 1u64 << 30, 4, iters, true).await?,
        "R5_1b_ul_1gib" => run_large_inmem_ul(scenario, 1u64 << 30, 4, iters).await?,
        "R5_1c_dl_4gib" => run_large_inmem_dl(scenario, 4u64 << 30, 8, iters, false).await?,
        "R5_2a_small_50x64kib" => run_small_batch(scenario, 50, 64 * 1024, 4, 2, iters).await?,
        "R5_2b_small_100x64kib" => run_small_batch(scenario, 100, 64 * 1024, 4, 4, iters).await?,
        "R5_2c_small_100x128kib" => run_small_batch(scenario, 100, 128 * 1024, 4, 8, iters).await?,
        "R5_3_mixed_sizes" => run_mixed_sizes(scenario, iters).await?,
        "R5_4a_multi_dc" => run_multi_dc(scenario, iters).await?,
        "R5_4b_multi_ns" => run_multi_ns(scenario, iters).await?,
        _ => return Ok(None),
    };
    Ok(Some(out))
}

pub(crate) async fn setup_mtproto_engine(
    cluster: &MockTelegramCluster,
    app: AppConfig,
    proxy: ProxyConfig,
) -> Result<(tempfile::TempDir, EngineHandle, Arc<GrammersBackend>), Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let state_dir = tmp.path().join("state");
    let mut app_cfg = app;
    app_cfg.data_dir = state_dir.clone();
    let storage = StorageHandle::open(StorageOptions::in_data_dir(&state_dir)).await?;
    let secrets = SecretStore::open(&state_dir, SecretBackendMode::EncryptedFileOnly)?;
    let backend = Arc::new(
        GrammersBackend::connect(
            cluster.build_client_session(),
            BackendConfig {
                max_lanes_per_dc: app_cfg.pool_size,
                proxy,
                ..BackendConfig::default()
            },
        )
        .await?,
    );
    let cfg = EngineConfig::from_app_config(app_cfg)?;
    let engine = EngineHandle::open(
        cfg,
        storage,
        secrets,
        Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
        Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
    )
    .await?;
    Ok((tmp, engine, backend))
}

async fn run_mtproto_dl(
    scenario: &str,
    size: u64,
    threads: usize,
    pool_size: usize,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(size as usize, 0x5c);
    let expected_hash: [u8; 32] = Sha256::digest(&payload).into();
    let loc = cluster.seed_file(91_000 + size as i64, payload).await;

    let (tmp, engine, backend) = setup_mtproto_engine(
        &cluster,
        AppConfig {
            threads,
            pool_size,
            limit: 2,
            ..AppConfig::default()
        },
        ProxyConfig::Direct,
    )
    .await?;
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir)?;

    let start = Instant::now();
    for i in 0..iters {
        let name = format!("mtp_{i}.bin");
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: default_ns(),
                    media: MediaDescriptor {
                        file_name: Some(name.clone()),
                        mime_type: Some("application/octet-stream".into()),
                        size: Some(size),
                        location: loc.clone(),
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
        assert_eq!(res.total_bytes, size);
        let got_hash = sha256_file_stream(&res.destination)?;
        assert_eq!(got_hash, expected_hash);
        std::fs::remove_file(&res.destination)?;
    }
    let elapsed = start.elapsed();

    engine.shutdown().await?;
    backend.shutdown().await;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: size,
        ops_per_iter: 1,
        extra: serde_json::json!({ "threads": threads, "pool_size": pool_size }),
    })
}

async fn run_large_inmem_dl(
    scenario: &str,
    size: u64,
    threads: usize,
    iters: usize,
    full_sha256_verify: bool,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let state_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir)?;

    let backend = Arc::new(BenchInMemBackend::new(size));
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
        let name = format!("large_{i}.bin");
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: default_ns(),
                    media: MediaDescriptor {
                        file_name: Some(name.clone()),
                        mime_type: Some("application/octet-stream".into()),
                        size: Some(size),
                        location: backend.doc_location((i + 1) as i64),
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
        assert_eq!(res.total_bytes, size);
        let task = engine
            .get_task(res.task_id)
            .await?
            .ok_or("missing persisted task")?;
        assert_eq!(task.state, TransferState::Completed);
        assert!(task.bitmap.is_complete(), "ChunkBitmap must be complete");
        assert_eq!(task.bitmap.completed_bytes(), size);

        if full_sha256_verify {
            let got_hash = sha256_file_stream(&res.destination)?;
            let expected = crate::bench_backend::sha256_deterministic_stream(size);
            assert_eq!(got_hash, expected);
        } else {
            use std::io::Read;
            let mut f = File::open(&res.destination)?;
            let mut sample = [0u8; 4096];
            f.read_exact(&mut sample)?;
            for (idx, &b) in sample.iter().enumerate() {
                assert_eq!(b, deterministic_byte(idx as u64));
            }
            if size > u64::from(u32::MAX) {
                let boundary = u64::from(u32::MAX) - 1024;
                let mut boundary_buf = [0u8; 1025];
                f.seek(SeekFrom::Start(boundary))?;
                f.read_exact(&mut boundary_buf)?;
                for (idx, &b) in boundary_buf.iter().enumerate() {
                    assert_eq!(b, deterministic_byte(boundary + idx as u64));
                }
            }
            let tail_off = size - 4096;
            f.seek(SeekFrom::Start(tail_off))?;
            f.read_exact(&mut sample)?;
            for (idx, &b) in sample.iter().enumerate() {
                assert_eq!(b, deterministic_byte(tail_off + idx as u64));
            }
        }
        std::fs::remove_file(&res.destination)?;
    }
    let elapsed = start.elapsed();
    engine.shutdown().await?;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: size,
        ops_per_iter: 1,
        extra: serde_json::json!({ "threads": threads, "full_sha256": full_sha256_verify }),
    })
}

async fn run_large_inmem_ul(
    scenario: &str,
    size: u64,
    threads: usize,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let state_dir = tmp.path().join("state");
    let src_path = tmp.path().join("upload_1gib.bin");
    {
        let mut f = File::create(&src_path)?;
        let mut buf = vec![0u8; 1024 * 1024];
        let mut off = 0u64;
        while off < size {
            let chunk = (size - off).min(buf.len() as u64) as usize;
            fill_deterministic(&mut buf[..chunk], off);
            f.write_all(&buf[..chunk])?;
            off += chunk as u64;
        }
        f.sync_all()?;
    }

    let backend = Arc::new(BenchInMemBackend::new(size));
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
    for _ in 0..iters {
        let uploaded = engine
            .run_upload(
                KernelUploadRequest {
                    task_id: None,
                    namespace: default_ns(),
                    source_path: src_path.clone(),
                    upload_name: "upload_1gib.bin".to_string(),
                    mime_type: "application/octet-stream".to_string(),
                    is_photo: false,
                    caption: String::new(),
                    restart: true,
                },
                engine.cancel_token(),
            )
            .await?;
        assert_eq!(uploaded.total_bytes, size);
    }
    let elapsed = start.elapsed();
    assert!(backend.uploaded_bytes() >= size * iters as u64);
    assert!(backend.uploaded_parts() > 0);
    engine.shutdown().await?;
    std::fs::remove_file(&src_path)?;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: size,
        ops_per_iter: 1,
        extra: serde_json::json!({ "threads": threads, "parts_uploaded": backend.uploaded_parts() }),
    })
}

async fn run_small_batch(
    scenario: &str,
    num_files: usize,
    file_size: u64,
    threads: usize,
    limit: usize,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let state_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir)?;

    let mut payload = vec![0u8; file_size as usize];
    fill_deterministic(&mut payload, 0);
    let expected_hash: [u8; 32] = Sha256::digest(&payload).into();
    let mut backend_inner =
        BenchInMemBackend::new(file_size).with_shared_payload(Arc::new(payload));
    let peer = PeerRefData {
        id: 1000,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    let mut sources = Vec::with_capacity(num_files);
    for j in 0..num_files {
        let msg_id = (j + 1) as i32;
        backend_inner.seed_message(
            peer.clone(),
            msg_id,
            (j + 1) as i64,
            file_size,
            &format!("small_{j:03}.bin"),
        );
        sources.push(format!("https://t.me/bench/{msg_id}"));
    }
    let backend = Arc::new(backend_inner);
    let engine = open_bench_engine(
        &state_dir,
        AppConfig {
            threads,
            limit,
            ..AppConfig::default()
        },
        backend,
    )
    .await?;

    let start = Instant::now();
    for i in 0..iters {
        let iter_dir = out_dir.join(format!("iter_{i}"));
        std::fs::create_dir_all(&iter_dir)?;
        let summary = engine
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
            .await?;
        assert_eq!(summary.completed.len(), num_files);
        for item in &summary.completed {
            assert_eq!(sha256_file_stream(&item.destination)?, expected_hash);
        }
        std::fs::remove_dir_all(&iter_dir)?;
    }
    let elapsed = start.elapsed();
    engine.shutdown().await?;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: num_files as u64 * file_size,
        ops_per_iter: num_files as u64,
        extra: serde_json::json!({ "num_files": num_files, "threads": threads, "limit": limit }),
    })
}

async fn run_mixed_sizes(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let mut specs: Vec<(u64, String)> = Vec::new();
    for i in 0..20 {
        specs.push((32 * 1024, format!("tiny_{i:02}.bin")));
    }
    for i in 0..8 {
        specs.push((4 << 20, format!("med_{i:02}.bin")));
    }
    for i in 0..2 {
        specs.push(((64 << 20) + (123 << 10), format!("big_{i:02}.bin")));
    }
    let total_bytes: u64 = specs.iter().map(|(s, _)| *s).sum();

    let tmp = tempdir()?;
    let state_dir = tmp.path().join("state");
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir)?;

    let mut backend_inner = BenchInMemBackend::new(0);
    let peer = PeerRefData {
        id: 1000,
        kind: PeerIdKind::Channel,
        access_hash: Some(555),
    };
    let mut sources = Vec::with_capacity(specs.len());
    for (idx, (sz, name)) in specs.iter().enumerate() {
        let msg_id = (idx + 1) as i32;
        backend_inner.seed_message(peer.clone(), msg_id, (idx + 1) as i64, *sz, name);
        sources.push(format!("https://t.me/bench/{msg_id}"));
    }
    let backend = Arc::new(backend_inner);
    let engine = open_bench_engine(
        &state_dir,
        AppConfig {
            threads: 4,
            limit: 4,
            ..AppConfig::default()
        },
        backend,
    )
    .await?;

    let start = Instant::now();
    for i in 0..iters {
        let iter_dir = out_dir.join(format!("iter_{i}"));
        std::fs::create_dir_all(&iter_dir)?;
        let summary = engine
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
            .await?;
        assert_eq!(summary.completed.len(), specs.len());
        std::fs::remove_dir_all(&iter_dir)?;
    }
    let elapsed = start.elapsed();
    engine.shutdown().await?;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: total_bytes,
        ops_per_iter: specs.len() as u64,
        extra: serde_json::json!({ "files": specs.len() }),
    })
}

async fn run_multi_dc(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const SIZE: u64 = 16 << 20;
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(SIZE as usize, 0x71);
    let expected_hash: [u8; 32] = Sha256::digest(&payload).into();
    let loc_dc1 = cluster.seed_file(50_001, payload.clone()).await;
    let loc_dc2 = cluster.seed_file(50_002, payload).await.with_dc_id(2);

    let (tmp, engine, backend) = setup_mtproto_engine(
        &cluster,
        AppConfig {
            threads: 4,
            pool_size: 4,
            limit: 4,
            ..AppConfig::default()
        },
        ProxyConfig::Direct,
    )
    .await?;
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir)?;

    let start = Instant::now();
    for i in 0..iters {
        let mut set = JoinSet::new();
        for (idx, loc) in [loc_dc1.clone(), loc_dc2.clone()].into_iter().enumerate() {
            let eng = engine.clone();
            let dir = out_dir.clone();
            let name = format!("dc_{i}_{idx}.bin");
            set.spawn(async move {
                eng.run_download(
                    KernelDownloadRequest {
                        task_id: None,
                        namespace: default_ns(),
                        media: MediaDescriptor {
                            file_name: Some(name.clone()),
                            mime_type: Some("application/octet-stream".into()),
                            size: Some(SIZE),
                            location: loc,
                            origin: OriginRef::Unknown,
                            message_date: None,
                            grouped_id: None,
                            caption: None,
                        },
                        base_dir: dir,
                        relative_path: PathBuf::from(name),
                        create_base_dir: false,
                        overwrite: true,
                        restart: true,
                        pause_on_cancel: true,
                        takeout: None,
                    },
                    eng.cancel_token(),
                )
                .await
            });
        }
        while let Some(res) = set.join_next().await {
            let dl = res??;
            assert_eq!(sha256_file_stream(&dl.destination)?, expected_hash);
            std::fs::remove_file(&dl.destination)?;
        }
    }
    let elapsed = start.elapsed();

    let m1 = cluster.dc1_media.metrics().await;
    let m2 = cluster.dc2_media.metrics().await;
    assert!(m1.is_media_only && !m1.distinct_session_ids.is_empty());
    assert!(m2.is_media_only && !m2.distinct_session_ids.is_empty());

    engine.shutdown().await?;
    backend.shutdown().await;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: SIZE * 2,
        ops_per_iter: 2,
        extra: serde_json::json!({
            "dc1_media_sessions": m1.distinct_session_ids.len(),
            "dc2_media_sessions": m2.distinct_session_ids.len(),
        }),
    })
}

async fn run_multi_ns(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const SIZE: u64 = 16 << 20;
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(SIZE as usize, 0x72);
    let expected_hash: [u8; 32] = Sha256::digest(&payload).into();
    let loc = cluster.seed_file(51_001, payload).await;
    let namespaces = ["ns_a", "ns_b", "ns_c"];

    let mut handles = Vec::new();
    for ns_name in namespaces {
        let h = setup_mtproto_engine(
            &cluster,
            AppConfig {
                namespace: Namespace::new(ns_name)?,
                threads: 4,
                pool_size: 2,
                limit: 2,
                ..AppConfig::default()
            },
            ProxyConfig::Direct,
        )
        .await?;
        handles.push((ns_name, h));
    }

    let start = Instant::now();
    for i in 0..iters {
        let mut set = JoinSet::new();
        for (ns_name, (tmp, eng, _)) in &handles {
            let eng = eng.clone();
            let dir = tmp.path().join("out");
            std::fs::create_dir_all(&dir)?;
            let ns = Namespace::new(ns_name)?;
            let l = loc.clone();
            let name = format!("{ns_name}_{i}.bin");
            set.spawn(async move {
                eng.run_download(
                    KernelDownloadRequest {
                        task_id: None,
                        namespace: ns,
                        media: MediaDescriptor {
                            file_name: Some(name.clone()),
                            mime_type: Some("application/octet-stream".into()),
                            size: Some(SIZE),
                            location: l,
                            origin: OriginRef::Unknown,
                            message_date: None,
                            grouped_id: None,
                            caption: None,
                        },
                        base_dir: dir,
                        relative_path: PathBuf::from(name),
                        create_base_dir: false,
                        overwrite: true,
                        restart: true,
                        pause_on_cancel: true,
                        takeout: None,
                    },
                    eng.cancel_token(),
                )
                .await
            });
        }
        while let Some(res) = set.join_next().await {
            let dl = res??;
            assert_eq!(sha256_file_stream(&dl.destination)?, expected_hash);
            std::fs::remove_file(&dl.destination)?;
        }
    }
    let elapsed = start.elapsed();

    for (_, (_, eng, backend)) in handles {
        eng.shutdown().await?;
        backend.shutdown().await;
    }

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: SIZE * namespaces.len() as u64,
        ops_per_iter: namespaces.len() as u64,
        extra: serde_json::json!({ "namespaces": namespaces.len() }),
    })
}
