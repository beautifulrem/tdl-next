use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, ExportStreamParser, FileTemplateContext, TemplateRenderer};
use tdl_core::{Namespace, TransferKind, TransferTask};
use tdl_engine::{EngineHandle, KernelDownloadRequest};
use tdl_protocol::ProxyConfig;
use tdl_storage::StorageHandle;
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

    println!(
        "SANITY OK: all SHA-256, HTTP 206 mid-range, SQLite WAL, export, template, and MTProto checks passed"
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
