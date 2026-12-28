use std::collections::HashSet;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{
    AppConfig, ExportStreamParser, FileTemplateContext, Namespace, TemplateRenderer, TransferId,
    TransferKind, TransferState, TransferTask,
};
use tdl_engine::{EngineHandle, KernelDownloadRequest};
use tdl_protocol::ProxyConfig;
use tdl_storage::{StorageHandle, compute_part_header_crc32};
use tdl_testkit::MockTelegramCluster;
use tempfile::tempdir;

use crate::bench_backend::{
    BenchInMemBackend, bench_download_request, deterministic_byte, open_bench_engine,
    seed_checked_file, sha256_deterministic_stream, sha256_file_stream, start_bench_serve,
    transfer_dirs, write_synthetic_desktop_export,
};
use crate::r5_transfer::open_mtproto_engine_in;

type Check = Result<(), Box<dyn std::error::Error>>;

pub async fn run_sanity() -> Check {
    let tmp = tempdir()?;
    let root = tmp.path();
    check_downloads(root).await?;
    check_serve(root).await?;
    check_wal(root).await?;
    check_export_and_template(root)?;
    check_mtproto(root).await?;
    check_resume_integrity(root).await?;

    println!(
        "SANITY OK: all SHA-256, HTTP 206 mid-range, SQLite WAL, export, template, MTProto, and resume checks passed"
    );
    Ok(())
}

async fn check_download(
    engine: EngineHandle,
    req: KernelDownloadRequest,
    expected: [u8; 32],
) -> Check {
    let size = req.media.size.expect("known benchmark size");
    let download = engine.run_download(req, engine.cancel_token()).await;
    let shutdown = engine.shutdown().await;
    let result = download?;
    shutdown?;
    assert_eq!(result.total_bytes, size);
    assert_eq!(
        sha256_file_stream(&result.destination)?,
        expected,
        "SHA-256 mismatch for size={size}"
    );
    Ok(())
}

async fn check_downloads(root: &Path) -> Check {
    // Independent expected bytes on either side of the 4 GiB boundary.
    assert_eq!(deterministic_byte((1 << 32) - 1), 232);
    assert_eq!(deterministic_byte(1 << 32), 7);
    for (idx, size) in [64 * 1024u64, 1 << 20, 5 * 1024 * 1024 + 12345]
        .into_iter()
        .enumerate()
    {
        let dir = root.join(format!("dl_sanity_{idx}"));
        let (state_dir, out_dir) = transfer_dirs(&dir)?;

        let backend = Arc::new(BenchInMemBackend::new(size));
        let app = AppConfig {
            threads: 4,
            limit: 2,
            ..AppConfig::default()
        };
        let loc = backend.doc_location((idx + 1) as i64);
        let engine = open_bench_engine(&state_dir, app, backend).await?;
        let req = bench_download_request(out_dir, format!("sanity_{size}.bin"), size, loc);
        check_download(engine, req, sha256_deterministic_stream(size)).await?;
    }
    Ok(())
}

async fn check_serve(root: &Path) -> Check {
    let serve_size = 2 * 1024 * 1024u64;
    let dir = root.join("serve_sanity");
    let backend = Arc::new(BenchInMemBackend::new(serve_size));
    let (engine, srv, url, token, client) =
        start_bench_serve(&dir, backend, 100, 1, "serve_test.bin", 77, serve_size).await?;
    let check: Check = async {
        // Full GET
        let full_resp = client.get(&url).bearer_auth(&token).send().await?;
        assert_eq!(full_resp.status(), reqwest::StatusCode::OK);
        let full_bytes = full_resp.bytes().await?;
        assert_eq!(full_bytes.len(), serve_size as usize);
        let full_hash: [u8; 32] = Sha256::digest(&full_bytes).into();
        assert_eq!(full_hash, sha256_deterministic_stream(serve_size));

        // End-aligned and mid-file closed ranges must both be byte-exact.
        for range in [1_835_008..2_097_152, 262_144..524_288] {
            let response = client
                .get(&url)
                .bearer_auth(&token)
                .header(
                    reqwest::header::RANGE,
                    format!("bytes={}-{}", range.start, range.end - 1),
                )
                .send()
                .await?;
            assert_eq!(response.status(), reqwest::StatusCode::PARTIAL_CONTENT);
            assert_eq!(&response.bytes().await?[..], &full_bytes[range]);
        }
        Ok(())
    }
    .await;
    let stopped = srv.shutdown().await;
    let closed = engine.shutdown().await;
    check?;
    stopped?;
    closed?;
    Ok(())
}

async fn check_wal(root: &Path) -> Check {
    let dir = root.join("sqlite_sanity");
    let st = StorageHandle::open_in_dir(&dir).await?;
    let task = TransferTask::new(Namespace::default(), TransferKind::Download, 12_288, 100);
    st.upsert_task(&task).await?;
    for offset in [8192, 0] {
        st.mark_chunk_done(task.id, 12_288, offset, 4096, None, 101)
            .await?;
    }
    let val = "x".repeat(512);
    for i in 0..200 {
        st.save_app_metadata(&format!("resume_key_{i:03}"), &val, 1_700_000_000_000)
            .await?;
    }
    for i in 0..200 {
        let got = st
            .get_app_metadata(&format!("resume_key_{i:03}"))
            .await?
            .ok_or("missing sqlite metadata key")?;
        assert_eq!(got, val);
    }
    st.shutdown().await?;
    let reopened = StorageHandle::open_in_dir(&dir).await?;
    let bitmap = reopened
        .get_resume_bitmap(task.id)
        .await?
        .ok_or("missing persisted bitmap")?;
    assert_eq!(bitmap.completed_bytes(), 8192);
    assert!(bitmap.contains_range(0, 4096));
    assert!(!bitmap.contains_range(4096, 4096));
    assert!(bitmap.contains_range(8192, 4096));
    reopened.shutdown().await?;
    Ok(())
}

fn check_export_and_template(root: &Path) -> Check {
    let json_path = root.join("result_sanity.json");
    write_synthetic_desktop_export(&json_path, 12345, 200)?;
    let file = File::open(&json_path)?;
    let (chat_id, ids) = ExportStreamParser::collect_message_ids(file, true)?;
    assert_eq!(chat_id, 12345);
    assert!(ids.into_iter().eq(1..=200));

    let tpl =
        TemplateRenderer::compile("{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}")?;
    let ctx = FileTemplateContext::from_raw(
        10000,
        1,
        1_704_110_400,
        "测试中文文件名：报告(2026)/v1?.pdf",
        "",
        1024,
        1_704_110_400,
    );
    let rendered = tpl.render(&ctx);
    assert!(
        !rendered.contains('/'),
        "filenamify must strip slash: {rendered}"
    );
    Ok(())
}

async fn check_mtproto(root: &Path) -> Check {
    let cluster = MockTelegramCluster::start().await;
    let (loc, expected_hash) = seed_checked_file(&cluster, 88_001, 1 << 20, 0x3a).await;

    let dir = root.join("mtproto_sanity");
    let (state_dir, out_dir) = transfer_dirs(&dir)?;

    let (engine, backend) = open_mtproto_engine_in(
        &cluster,
        &state_dir,
        AppConfig {
            threads: 4,
            pool_size: 4,
            ..AppConfig::default()
        },
        ProxyConfig::Direct,
        Some(Duration::from_millis(50)),
    )
    .await?;

    let req = bench_download_request(out_dir, "mtproto_sanity.bin", 1 << 20, loc);
    let result = check_download(engine, req, expected_hash).await;
    backend.shutdown().await;
    result
}

async fn check_resume_integrity(root: &Path) -> Check {
    const SIZE: u64 = 16 << 20;
    const CHUNK: usize = 512 << 10;
    const RESUME_BYTES: usize = 9 * CHUNK; // 4.5 MiB

    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(SIZE as usize, 0x5c);
    let expected_hash: [u8; 32] = Sha256::digest(&payload).into();
    let loc = cluster.seed_file(88_002, payload.clone()).await;

    // 1. Exact 4.5 MiB resume: zero duplicate RPCs, exact 11.5 MiB served, byte-identical output.
    {
        let dir = root.join("resume_exact_4_5mib");
        let (state_dir, out_dir) = transfer_dirs(&dir)?;
        let task_id = TransferId::new();
        let mut req =
            bench_download_request(out_dir.clone(), "exact_resume.bin", SIZE, loc.clone());
        req.task_id = Some(task_id);
        req.media.mime_type = None;
        req.restart = false;
        let paths =
            tdl_engine::resolve_download_paths(&req.base_dir, &req.relative_path, task_id, false)?;
        let part_path = paths.part_path.as_path().to_path_buf();
        let final_path = paths.final_path.as_path().to_path_buf();

        let mut staged = vec![0u8; SIZE as usize];
        staged[..RESUME_BYTES].copy_from_slice(&payload[..RESUME_BYTES]);
        std::fs::write(&part_path, &staged)?;
        let header_crc = compute_part_header_crc32(&payload[..4096]);

        let storage = StorageHandle::open_in_dir(&state_dir).await?;
        let mut task = TransferTask::new(Namespace::default(), TransferKind::Download, SIZE, 100);
        task.id = task_id;
        task.state = TransferState::Paused;
        task.media = Some(req.media.clone());
        task.destination = Some(final_path);
        task.staging_path = Some(part_path.clone());
        storage
            .upsert_task_with_crc(&task, Some(header_crc))
            .await?;
        for idx in 0..9 {
            let offset = (idx * CHUNK) as u64;
            let slice = &payload[idx * CHUNK..(idx + 1) * CHUNK];
            storage
                .mark_download_chunk_done(
                    task_id,
                    SIZE,
                    offset,
                    slice,
                    (idx == 0).then_some(header_crc),
                    101 + idx as i64,
                )
                .await?;
        }
        storage.flush().await?;
        storage.shutdown().await?;

        let (engine, backend) = open_mtproto_engine_in(
            &cluster,
            &state_dir,
            AppConfig {
                threads: 4,
                pool_size: 4,
                ..AppConfig::default()
            },
            ProxyConfig::Direct,
            None,
        )
        .await?;
        let report = engine.reconcile_on_startup().await?;
        assert!(report.preserved_for_resume.contains(&task_id));

        let res = engine.run_download(req, engine.cancel_token()).await?;
        let row = engine
            .get_task(task_id)
            .await?
            .ok_or("missing completed resume task")?;
        engine.shutdown().await?;
        backend.shutdown().await;

        let (served, phase_recs) = cluster.finish_get_file_phase().await;
        let mut seen = HashSet::new();
        let dup_rpcs = phase_recs
            .iter()
            .filter(|rec| !seen.insert(rec.offset))
            .count();
        assert_eq!(res.resumed_bytes, RESUME_BYTES as u64);
        assert_eq!(served, SIZE - RESUME_BYTES as u64);
        assert_eq!(dup_rpcs, 0, "exact resume must have zero duplicate RPCs");
        assert_eq!(row.state, TransferState::Completed);
        assert!(
            !part_path.exists(),
            ".part must be removed after completion"
        );
        assert_eq!(sha256_file_stream(&res.destination)?, expected_hash);
    }

    // 2. Repeated recovery across 3 checkpoints (4.5 -> 9.0 -> 13.5 -> 16.0 MiB).
    {
        let dir = root.join("resume_repeated_3x");
        let (state_dir, out_dir) = transfer_dirs(&dir)?;
        let task_id = TransferId::new();
        let mut req = bench_download_request(out_dir.clone(), "repeated.bin", SIZE, loc.clone());
        req.task_id = Some(task_id);
        req.media.mime_type = None;
        req.restart = false;
        let repeated_part =
            tdl_engine::resolve_download_paths(&req.base_dir, &req.relative_path, task_id, false)?
                .part_path
                .as_path()
                .to_path_buf();

        let mut checkpoint = 0;
        for stop_at in [9 * CHUNK as u64, 18 * CHUNK as u64, 27 * CHUNK as u64] {
            cluster
                .faults
                .update(|f| f.chunk_delay = Some(Duration::from_millis(10)))
                .await;
            let (engine, backend) = open_mtproto_engine_in(
                &cluster,
                &state_dir,
                AppConfig {
                    threads: 1,
                    pool_size: 2,
                    ..AppConfig::default()
                },
                ProxyConfig::Direct,
                Some(Duration::ZERO),
            )
            .await?;
            let report = engine.reconcile_on_startup().await?;
            if checkpoint > 0 {
                assert!(report.preserved_for_resume.contains(&task_id));
            }
            let previous = checkpoint;
            let cancel = engine.cancel_token();
            let mut rx = engine.subscribe();
            let res = {
                let mut dl = std::pin::pin!(engine.run_download(req.clone(), cancel.clone()));
                loop {
                    tokio::select! {
                        r = &mut dl => break r,
                        ev = rx.recv() => match ev {
                            Ok(tdl_engine::EngineEvent::TransferProgress(snap))
                                if snap.bytes_done >= stop_at =>
                            {
                                cancel.cancel();
                                break dl.await;
                            }
                            Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break dl.await,
                        }
                    }
                }
            };
            assert!(matches!(res, Err(tdl_engine::EngineError::Canceled)));
            let row = engine
                .get_task(task_id)
                .await?
                .ok_or("missing resume checkpoint")?;
            checkpoint = row.bitmap.completed_bytes();
            assert!((stop_at..SIZE).contains(&checkpoint));
            assert!(row.bitmap.contains_range(0, checkpoint));
            engine.shutdown().await?;
            backend.shutdown().await;
            // A restarted fresh download could also reach every interruption threshold.
            // Require the first actual request to start at the previous persisted prefix.
            let (_, requests) = cluster.finish_get_file_phase().await;
            assert_eq!(
                requests.iter().map(|r| r.offset).min(),
                Some(previous as i64)
            );
        }

        cluster.faults.update(|f| f.chunk_delay = None).await;
        let (engine, backend) = open_mtproto_engine_in(
            &cluster,
            &state_dir,
            AppConfig {
                threads: 4,
                pool_size: 4,
                ..AppConfig::default()
            },
            ProxyConfig::Direct,
            None,
        )
        .await?;
        let report = engine.reconcile_on_startup().await?;
        assert!(report.preserved_for_resume.contains(&task_id));
        let res = engine.run_download(req, engine.cancel_token()).await?;
        assert_eq!(res.resumed_bytes, checkpoint);
        let row = engine
            .get_task(task_id)
            .await?
            .ok_or("missing repeated recovery task")?;
        engine.shutdown().await?;
        backend.shutdown().await;
        let (served, _) = cluster.finish_get_file_phase().await;
        assert_eq!(served, SIZE - checkpoint);

        assert_eq!(row.state, TransferState::Completed);
        assert!(
            !repeated_part.exists(),
            ".part must be removed after repeated recovery"
        );
        assert_eq!(sha256_file_stream(&res.destination)?, expected_hash);
    }

    Ok(())
}
