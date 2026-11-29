use std::fs::File;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest as _, Sha256};
use tdl_core::{
    AppConfig, ExportStreamParser, FileTemplateContext, MediaDescriptor, OriginRef,
    TemplateRenderer,
};
use tdl_engine::{ServeAllowlist, ServeMediaEntry};
use tdl_protocol::ProxyConfig;
use tdl_serve::{ServeAuthMode, ServeConfig, start_serve};
use tdl_storage::StorageHandle;
use tdl_testkit::MockTelegramCluster;
use tempfile::tempdir;

use crate::bench_backend::{
    BenchInMemBackend, bench_download_request, deterministic_byte, open_bench_engine,
    sha256_deterministic_stream, sha256_file_stream, write_synthetic_desktop_export,
};
use crate::r5_transfer::open_mtproto_engine_in;

pub async fn run_sanity() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempdir()?;

    // 1. Byte-identical SHA-256 checks across <1 MiB, 1 MiB, and 5 MiB+tail via EngineHandle
    for (idx, size) in [64 * 1024usize, 1 << 20, 5 * 1024 * 1024 + 12345]
        .into_iter()
        .enumerate()
    {
        let dir = tmp.path().join(format!("dl_sanity_{idx}"));
        let state_dir = dir.join("state");
        let out_dir = dir.join("out");
        std::fs::create_dir_all(&out_dir)?;

        let backend = Arc::new(BenchInMemBackend::new(size as u64));
        let app = AppConfig {
            threads: 4,
            limit: 2,
            ..AppConfig::default()
        };
        let engine = open_bench_engine(&state_dir, app, Arc::clone(&backend)).await?;
        let loc = backend.doc_location((idx + 1) as i64);

        let res = engine
            .run_download(
                bench_download_request(
                    out_dir.clone(),
                    format!("sanity_{size}.bin"),
                    size as u64,
                    loc,
                ),
                engine.cancel_token(),
            )
            .await?;

        assert_eq!(res.total_bytes, size as u64);
        let got_hash = sha256_file_stream(&res.destination)?;
        let expected_hash = sha256_deterministic_stream(size as u64);
        assert_eq!(got_hash, expected_hash, "SHA-256 mismatch for size={size}");
        engine.shutdown().await?;
    }

    // 2. Deterministic 4 GiB boundary continuity check (offset across u32::MAX)
    {
        let boundary = u64::from(u32::MAX);
        assert_eq!(
            deterministic_byte(boundary),
            ((boundary.wrapping_mul(31).wrapping_add(7)) & 0xff) as u8
        );
        assert_eq!(
            deterministic_byte(boundary + 1),
            (((boundary + 1).wrapping_mul(31).wrapping_add(7)) & 0xff) as u8
        );
    }

    // 3. tdl-serve full + tail 206 Range + mid-file closed-end 206 Range (SHA-256 verified)
    {
        let serve_size = 2 * 1024 * 1024u64;
        let dir = tmp.path().join("serve_sanity");
        let backend = Arc::new(BenchInMemBackend::new(serve_size));
        let loc = backend.doc_location(77);
        let engine = open_bench_engine(&dir, AppConfig::default(), backend).await?;
        let entry = ServeMediaEntry {
            dialog_id: 100,
            message_id: 1,
            file_name: "serve_test.bin".to_string(),
            mime_type: "application/octet-stream".to_string(),
            total_size: serve_size,
            mtime: Some(1_700_000_000),
            media: MediaDescriptor {
                file_name: Some("serve_test.bin".to_string()),
                mime_type: Some("application/octet-stream".to_string()),
                size: Some(serve_size),
                location: loc,
                origin: OriginRef::Unknown,
                message_date: Some(1_700_000_000),
                grouped_id: None,
                caption: None,
            },
        };
        let allowlist = ServeAllowlist::new([entry]);
        let srv = start_serve(
            engine.clone(),
            allowlist,
            ServeConfig {
                bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                allow_non_loopback: false,
                auth_mode: ServeAuthMode::GenerateEphemeral,
                ..ServeConfig::default()
            },
        )
        .await?;
        let url = format!("{}/100/1", srv.base_url());
        let token = srv.token().as_str().to_string();
        let client = reqwest::Client::new();

        // Full GET
        let full_resp = client.get(&url).bearer_auth(&token).send().await?;
        assert_eq!(full_resp.status(), reqwest::StatusCode::OK);
        let full_bytes = full_resp.bytes().await?;
        assert_eq!(full_bytes.len(), serve_size as usize);
        let full_hash: [u8; 32] = Sha256::digest(&full_bytes).into();
        assert_eq!(full_hash, sha256_deterministic_stream(serve_size));

        // Tail-aligned Range (bytes=1835008-2097151)
        let tail_resp = client
            .get(&url)
            .bearer_auth(&token)
            .header(reqwest::header::RANGE, "bytes=1835008-2097151")
            .send()
            .await?;
        assert_eq!(tail_resp.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        let tail_bytes = tail_resp.bytes().await?;
        assert_eq!(tail_bytes.len(), 262_144);
        assert_eq!(&tail_bytes[..], &full_bytes[1_835_008..2_097_152]);

        // Mid-file closed-end Range (bytes=262144-524287) — fixed vs Go http_io bug
        let mid_resp = client
            .get(&url)
            .bearer_auth(&token)
            .header(reqwest::header::RANGE, "bytes=262144-524287")
            .send()
            .await?;
        assert_eq!(mid_resp.status(), reqwest::StatusCode::PARTIAL_CONTENT);
        let mid_bytes = mid_resp.bytes().await?;
        assert_eq!(mid_bytes.len(), 262_144);
        assert_eq!(&mid_bytes[..], &full_bytes[262_144..524_288]);

        srv.shutdown().await?;
        engine.shutdown().await?;
    }

    // 4. StorageHandle SQLite WAL S9 roundtrip
    {
        let dir = tmp.path().join("sqlite_sanity");
        let st = StorageHandle::open_in_dir(&dir).await?;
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
            assert_eq!(got.len(), 512);
        }
        st.shutdown().await?;
    }

    // 5. ExportStreamParser S10 sanity
    {
        let json_path = tmp.path().join("result_sanity.json");
        write_synthetic_desktop_export(&json_path, 12345, 200)?;
        let file = File::open(&json_path)?;
        let (chat_id, ids) = ExportStreamParser::collect_message_ids(file, true)?;
        assert_eq!(chat_id, 12345);
        assert_eq!(ids.len(), 200);
    }

    // 6. TemplateRenderer S12 sanity
    {
        let tpl = TemplateRenderer::compile(
            "{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}",
        )?;
        let ctx = FileTemplateContext::from_raw(
            10000,
            1,
            1_704_110_400,
            "测试中文文件名：报告(2026)/v1?.pdf",
            "",
            1024,
            1_704_110_400,
        );
        let rendered = tpl.render(&ctx)?;
        assert!(
            !rendered.contains('/'),
            "filenamify must strip slash: {rendered}"
        );
    }

    // 7. Encrypted MTProto 2.0 loopback (MockTelegramCluster) 1 MiB sanity
    {
        let cluster = MockTelegramCluster::start().await;
        let payload = MockTelegramCluster::deterministic_bytes(1 << 20, 0x3a);
        let expected_hash: [u8; 32] = Sha256::digest(&payload).into();
        let loc = cluster.seed_file(88_001, payload).await;

        let dir = tmp.path().join("mtproto_sanity");
        let state_dir = dir.join("state");
        let out_dir = dir.join("out");
        std::fs::create_dir_all(&out_dir)?;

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

        let res = engine
            .run_download(
                bench_download_request(out_dir, "mtproto_sanity.bin", 1 << 20, loc),
                engine.cancel_token(),
            )
            .await?;

        let got_hash = sha256_file_stream(&res.destination)?;
        assert_eq!(got_hash, expected_hash);
        engine.shutdown().await?;
        backend.shutdown().await;
    }

    println!(
        "SANITY OK: all SHA-256, HTTP 206 mid-range, SQLite WAL, export, template, and MTProto checks passed"
    );
    Ok(())
}
