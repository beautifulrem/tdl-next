mod fault_sqlite;

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;
use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, ExportStreamParser, FileTemplateContext, TemplateRenderer};
use tempfile::tempdir;

use crate::bench_backend::{
    BenchInMemBackend, bench_download_options, bench_download_request, fill_deterministic,
    make_synthetic_messages, open_bench_engine, seed_bench_messages, sha256_file_stream,
    start_bench_serve, transfer_dirs, write_synthetic_desktop_export,
};

use fault_sqlite::{
    run_f1_error_propagation, run_f2_stalled, run_sqlite_bitmap_200, run_sqlite_concurrent8,
    run_sqlite_kv_200, run_sqlite_overwrite_at_keys,
};

#[derive(Debug, Serialize)]
pub struct BenchOutput {
    pub scenario: String,
    pub iters: usize,
    pub ns_per_op: f64,
    pub bytes_per_op: u64,
    pub ops_per_iter: u64,
    pub extra: serde_json::Value,
}

impl BenchOutput {
    pub(crate) fn measured(scenario: &str, iters: usize, elapsed_ns: u128) -> Self {
        Self {
            scenario: scenario.to_owned(),
            iters,
            ns_per_op: elapsed_ns as f64 / iters as f64,
            bytes_per_op: 0,
            ops_per_iter: 1,
            extra: serde_json::json!({}),
        }
    }
}

pub async fn run_parity_scenario(
    scenario: &str,
    iters: usize,
) -> Result<Option<BenchOutput>, Box<dyn std::error::Error>> {
    let out = match scenario {
        "S4_dl_1mib" => run_single_dl(scenario, 1 << 20, 4, 2, iters).await?,
        "S5_dl_50x64kib" => run_batch_dl(scenario, 50, 64 * 1024, 4, 2, iters, false).await?,
        "S6_dl_64mib" => run_single_dl(scenario, 64 << 20, 4, 2, iters).await?,
        "S7_dl_100mib_plus_tail" => {
            run_single_dl(scenario, (100 << 20) + (512 << 10), 8, 2, iters).await?
        }
        "S8a_serve_http_full_16mib" => run_serve_full(scenario, 16 << 20, iters).await?,
        "S8b_serve_http_range_16x256kib" => {
            run_serve_ranges(scenario, 16 << 20, 256 << 10, 16, iters, false).await?
        }
        "S9_sqlite_wal_200ops" => run_sqlite_kv_200(scenario, iters).await?,
        "S9_sqlite_bitmap_200ops" => run_sqlite_bitmap_200(scenario, iters).await?,
        "S10a_tmessage_parse_2000" => run_export_parse(scenario, 2000, iters)?,
        "S10b_tmessage_parse_10000" => run_export_parse(scenario, 10_000, iters)?,
        "S12_tplfunc_render_1000" => run_template_render_1000(scenario, iters)?,
        "S13_chat_export_encode_5000" => run_chat_export_encode_5000(scenario, iters)?,
        "F1_downloader_error_swallow" => run_f1_error_propagation(scenario, iters).await?,
        "F2a_slow_stalled_chunks_threads1" => run_f2_stalled(scenario, 1, iters).await?,
        "F2b_slow_stalled_chunks_threads4" => run_f2_stalled(scenario, 4, iters).await?,
        "F3a_small_file_200ms_stall_limit1" => {
            run_batch_dl(scenario, 20, 64 * 1024, 4, 1, iters, false).await?
        }
        "F3b_small_file_200ms_stall_limit2" => {
            run_batch_dl(scenario, 20, 64 * 1024, 4, 2, iters, false).await?
        }
        "F3c_small_file_200ms_stall_limit8" => {
            run_batch_dl(scenario, 20, 64 * 1024, 4, 8, iters, false).await?
        }
        "F4a_kv_file_rewrite_50keys" => run_sqlite_overwrite_at_keys(scenario, 50, iters).await?,
        "F4b_kv_file_rewrite_250keys" => run_sqlite_overwrite_at_keys(scenario, 250, iters).await?,
        "F4c_kv_file_rewrite_500keys" => run_sqlite_overwrite_at_keys(scenario, 500, iters).await?,
        "F4d_kv_concurrent8" => run_sqlite_concurrent8(scenario, iters).await?,
        _ => return Ok(None),
    };
    Ok(Some(out))
}

fn deterministic_backend(size: u64) -> BenchInMemBackend {
    let mut payload = vec![0u8; size as usize];
    fill_deterministic(&mut payload, 0);
    BenchInMemBackend::new(size).with_shared_payload(Arc::new(payload))
}

async fn run_single_dl(
    scenario: &str,
    file_size: u64,
    threads: usize,
    limit: usize,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let (state_dir, out_dir) = transfer_dirs(tmp.path())?;
    let backend = Arc::new(deterministic_backend(file_size));
    let engine = open_bench_engine(
        &state_dir,
        AppConfig {
            threads,
            limit,
            ..AppConfig::default()
        },
        Arc::clone(&backend),
    )
    .await?;

    let mut total_ns = 0u128;
    for i in 0..iters {
        let iter_start = Instant::now();
        let res = engine
            .run_download(
                bench_download_request(
                    out_dir.clone(),
                    format!("f_{i}.bin"),
                    file_size,
                    backend.doc_location((i + 1) as i64),
                ),
                engine.cancel_token(),
            )
            .await?;
        total_ns += iter_start.elapsed().as_nanos();
        assert_eq!(res.total_bytes, file_size);
        std::fs::remove_file(&res.destination)?;
    }
    engine.shutdown().await?;

    Ok(BenchOutput {
        bytes_per_op: file_size,
        extra: serde_json::json!({ "threads": threads, "limit": limit }),
        ..BenchOutput::measured(scenario, iters, total_ns)
    })
}

/// Time only the download, leaving setup, optional digest checks and cleanup outside.
pub(crate) async fn measure_batch_downloads(
    mut backend: BenchInMemBackend,
    specs: &[(u64, String)],
    app: AppConfig,
    expected_hash: Option<[u8; 32]>,
    iters: usize,
) -> Result<u128, Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let (state_dir, out_dir) = transfer_dirs(tmp.path())?;

    let sources = seed_bench_messages(&mut backend, specs);
    let engine = open_bench_engine(&state_dir, app, Arc::new(backend)).await?;
    let mut total_ns = 0u128;
    for i in 0..iters {
        let iter_dir = out_dir.join(format!("iter_{i}"));
        std::fs::create_dir_all(&iter_dir)?;
        let iter_start = Instant::now();
        let summary = engine
            .submit_download(
                bench_download_options(iter_dir.clone(), sources.clone()),
                engine.cancel_token(),
            )
            .await?;
        total_ns += iter_start.elapsed().as_nanos();
        assert_eq!(summary.completed.len(), sources.len());
        if let Some(expected) = expected_hash {
            for item in &summary.completed {
                assert_eq!(sha256_file_stream(&item.destination)?, expected);
            }
        }
        std::fs::remove_dir_all(&iter_dir)?;
    }

    engine.shutdown().await?;
    Ok(total_ns)
}

pub async fn run_batch_dl(
    scenario: &str,
    num_files: usize,
    file_size: u64,
    threads: usize,
    limit: usize,
    iters: usize,
    verify_sha256: bool,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let mut payload = vec![0u8; file_size as usize];
    fill_deterministic(&mut payload, 0);
    let expected_hash: Option<[u8; 32]> = verify_sha256.then(|| Sha256::digest(&payload).into());
    let backend = BenchInMemBackend::new(file_size).with_shared_payload(Arc::new(payload));
    let specs: Vec<(u64, String)> = (0..num_files)
        .map(|j| (file_size, format!("small_{j:03}.bin")))
        .collect();
    let total_ns = measure_batch_downloads(
        backend,
        &specs,
        AppConfig {
            threads,
            limit,
            ..AppConfig::default()
        },
        expected_hash,
        iters,
    )
    .await?;

    Ok(BenchOutput {
        bytes_per_op: num_files as u64 * file_size,
        ops_per_iter: num_files as u64,
        extra: serde_json::json!({ "num_files": num_files, "threads": threads, "limit": limit }),
        ..BenchOutput::measured(scenario, iters, total_ns)
    })
}

async fn run_serve_full(
    scenario: &str,
    size: u64,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let backend = Arc::new(deterministic_backend(size));
    let (engine, srv, url, token, client) =
        start_bench_serve(tmp.path(), backend, 1, 1, "bench_16m.bin", 1, size).await?;

    let start = Instant::now();
    for _ in 0..iters {
        let resp = client.get(&url).bearer_auth(&token).send().await?;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        let body = resp.bytes().await?;
        assert_eq!(body.len(), size as usize);
    }
    let elapsed = start.elapsed();

    srv.shutdown().await?;
    engine.shutdown().await?;

    Ok(BenchOutput {
        bytes_per_op: size,
        ..BenchOutput::measured(scenario, iters, elapsed.as_nanos())
    })
}

pub async fn run_serve_ranges(
    scenario: &str,
    total_size: u64,
    range_size: u64,
    num_ranges: usize,
    iters: usize,
    mid_file_closed_ranges: bool,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let backend = Arc::new(deterministic_backend(total_size));
    let (engine, srv, url, token, client) =
        start_bench_serve(tmp.path(), backend, 1, 1, "bench_range.bin", 1, total_size).await?;

    let headers: Vec<String> = (0..num_ranges)
        .map(|i| {
            let off = if mid_file_closed_ranges {
                ((i as u64) * 768 * 1024 + 128 * 1024) % (total_size - range_size)
            } else {
                total_size - range_size
            };
            format!("bytes={off}-{}", off + range_size - 1)
        })
        .collect();

    let start = Instant::now();
    for _ in 0..iters {
        for hdr in &headers {
            let resp = client
                .get(&url)
                .bearer_auth(&token)
                .header(reqwest::header::RANGE, hdr)
                .send()
                .await?;
            assert_eq!(resp.status(), reqwest::StatusCode::PARTIAL_CONTENT);
            let body = resp.bytes().await?;
            assert_eq!(body.len(), range_size as usize);
        }
    }
    let elapsed = start.elapsed();

    srv.shutdown().await?;
    engine.shutdown().await?;

    Ok(BenchOutput {
        bytes_per_op: num_ranges as u64 * range_size,
        ops_per_iter: num_ranges as u64,
        extra: serde_json::json!({ "mid_file_closed_ranges": mid_file_closed_ranges }),
        ..BenchOutput::measured(scenario, iters, elapsed.as_nanos())
    })
}

fn run_export_parse(
    scenario: &str,
    count: usize,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let dir = tempdir()?;
    let path = dir.path().join("result.json");
    let file_bytes = write_synthetic_desktop_export(&path, 12345, count)?;

    let start = Instant::now();
    for _ in 0..iters {
        let f = File::open(&path)?;
        let (chat_id, ids) = ExportStreamParser::collect_message_ids(f, true)?;
        assert_eq!(chat_id, 12345);
        assert_eq!(ids.len(), count);
    }
    let elapsed = start.elapsed();

    Ok(BenchOutput {
        bytes_per_op: file_bytes,
        ops_per_iter: count as u64,
        extra: serde_json::json!({ "file_bytes": file_bytes }),
        ..BenchOutput::measured(scenario, iters, elapsed.as_nanos())
    })
}

fn run_template_render_1000(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let tpl =
        TemplateRenderer::compile("{{ .DialogID }}_{{ .MessageID }}_{{ filenamify .FileName }}")?;
    let names = [
        "video_clip.mp4",
        "测试中文文件名：报告(2026)/v1?.pdf",
        "report:final*draft|2026<1>.tar.gz",
        "日本語テストファイル名_01.mkv",
    ];
    let items: Vec<FileTemplateContext> = (0..1000)
        .map(|i| FileTemplateContext {
            dialog_id: 10_000 + (i % 5) as i64,
            dialog_title: String::new(),
            message_id: (i + 1) as i32,
            message_date: 1_704_110_400,
            file_name: names[i % names.len()].to_string(),
            file_caption: String::new(),
            file_size: "1.00 MB".to_string(),
            download_date: 1_704_110_400,
        })
        .collect();

    let start = Instant::now();
    let mut last_len = 0usize;
    for _ in 0..iters {
        for item in &items {
            let rendered = tpl.render(item);
            last_len = rendered.len();
        }
    }
    let elapsed = start.elapsed();
    assert!(last_len > 0);

    Ok(BenchOutput {
        bytes_per_op: 0,
        ops_per_iter: 1000,
        ..BenchOutput::measured(scenario, iters, elapsed.as_nanos())
    })
}

#[derive(Serialize)]
struct ExportMsgItem<'a> {
    id: i32,
    #[serde(rename = "type")]
    msg_type: &'static str,
    file: &'a str,
    date: i32,
    text: &'a str,
}

fn run_chat_export_encode_5000(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let msgs = make_synthetic_messages(5000);
    let dir = tempdir()?;

    let start = Instant::now();
    for i in 0..iters {
        let out_path = dir.path().join(format!("export_{i}.json"));
        let file = File::create(&out_path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        writer.write_all(br#"{"id":12345,"messages":["#)?;
        let mut first = true;
        for m in &msgs {
            let media = m.media.as_ref().ok_or("expected media")?;
            if !first {
                writer.write_all(b",")?;
            }
            first = false;
            let item = ExportMsgItem {
                id: m.id,
                msg_type: "message",
                file: media.file_name.as_deref().unwrap_or(""),
                date: m.date,
                text: &m.text,
            };
            serde_json::to_writer(&mut writer, &item)?;
        }
        writer.write_all(b"]}")?;
        writer.flush()?;
        drop(writer);
        std::fs::remove_file(&out_path)?;
    }
    let elapsed = start.elapsed();

    Ok(BenchOutput {
        bytes_per_op: 0,
        ops_per_iter: 5000,
        ..BenchOutput::measured(scenario, iters, elapsed.as_nanos())
    })
}
