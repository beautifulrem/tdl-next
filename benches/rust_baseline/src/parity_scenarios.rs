use std::fs::File;
use std::io::{BufWriter, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;
use tdl_core::{
    AppConfig, ExportStreamParser, ExprEvaluator, FileTemplateContext, MediaDescriptor, OriginRef,
    PeerIdKind, PeerRefData, TemplateRenderer, TransferId,
};
use tdl_engine::{DownloadOptions, KernelDownloadRequest, ServeAllowlist, ServeMediaEntry};
use tdl_serve::{ServeAuthMode, ServeConfig, start_serve};
use tdl_storage::StorageHandle;
use tempfile::tempdir;
use tokio::task::JoinSet;

use crate::bench_backend::{
    BenchFaultConfig, BenchInMemBackend, default_ns, fill_deterministic, make_synthetic_messages,
    open_bench_engine, write_synthetic_desktop_export,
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

pub async fn run_parity_scenario(
    scenario: &str,
    iters: usize,
) -> Result<Option<BenchOutput>, Box<dyn std::error::Error>> {
    let out = match scenario {
        "S4_dl_1mib" => run_single_dl(scenario, 1 << 20, 4, 2, iters).await?,
        "S5_dl_50x64kib" => run_batch_dl(scenario, 50, 64 * 1024, 4, 2, iters).await?,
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
        "S11_texpr_eval_10000" => run_expr_eval_10000(scenario, iters, true)?,
        "S11b_texpr_eval_env_10000" => run_expr_eval_10000(scenario, iters, false)?,
        "S12_tplfunc_render_1000" => run_template_render_1000(scenario, iters)?,
        "S13_chat_export_encode_5000" => run_chat_export_encode_5000(scenario, iters)?,
        "F1_downloader_error_swallow" => run_f1_error_propagation(scenario, iters).await?,
        "F2a_slow_stalled_chunks_threads1" => run_f2_stalled(scenario, 1, iters).await?,
        "F2b_slow_stalled_chunks_threads4" => run_f2_stalled(scenario, 4, iters).await?,
        "F3a_small_file_200ms_stall_limit1" => {
            run_batch_dl(scenario, 20, 64 * 1024, 4, 1, iters).await?
        }
        "F3b_small_file_200ms_stall_limit2" => {
            run_batch_dl(scenario, 20, 64 * 1024, 4, 2, iters).await?
        }
        "F3c_small_file_200ms_stall_limit8" => {
            run_batch_dl(scenario, 20, 64 * 1024, 4, 8, iters).await?
        }
        "F4a_kv_file_rewrite_50keys" => run_sqlite_overwrite_at_keys(scenario, 50, iters).await?,
        "F4b_kv_file_rewrite_250keys" => run_sqlite_overwrite_at_keys(scenario, 250, iters).await?,
        "F4c_kv_file_rewrite_500keys" => run_sqlite_overwrite_at_keys(scenario, 500, iters).await?,
        "F4d_kv_concurrent8" => run_sqlite_concurrent8(scenario, iters).await?,
        _ => return Ok(None),
    };
    Ok(Some(out))
}

async fn run_single_dl(
    scenario: &str,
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
    let backend =
        Arc::new(BenchInMemBackend::new(file_size).with_shared_payload(Arc::new(payload)));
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

    let start = Instant::now();
    for i in 0..iters {
        let name = format!("f_{i}.bin");
        let res = engine
            .run_download(
                KernelDownloadRequest {
                    task_id: None,
                    namespace: default_ns(),
                    media: MediaDescriptor {
                        file_name: Some(name.clone()),
                        mime_type: Some("application/octet-stream".into()),
                        size: Some(file_size),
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
        assert_eq!(res.total_bytes, file_size);
        std::fs::remove_file(&res.destination)?;
    }
    let elapsed = start.elapsed();
    engine.shutdown().await?;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: file_size,
        ops_per_iter: 1,
        extra: serde_json::json!({ "threads": threads, "limit": limit }),
    })
}

async fn run_batch_dl(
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

async fn run_serve_full(
    scenario: &str,
    size: u64,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let mut payload = vec![0u8; size as usize];
    fill_deterministic(&mut payload, 0);
    let backend = Arc::new(BenchInMemBackend::new(size).with_shared_payload(Arc::new(payload)));
    let loc = backend.doc_location(1);
    let engine = open_bench_engine(tmp.path(), AppConfig::default(), backend).await?;
    let allowlist = ServeAllowlist::new([ServeMediaEntry {
        dialog_id: 1,
        message_id: 1,
        file_name: "bench_16m.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        total_size: size,
        mtime: Some(1_700_000_000),
        media: MediaDescriptor {
            file_name: Some("bench_16m.bin".to_string()),
            mime_type: Some("application/octet-stream".to_string()),
            size: Some(size),
            location: loc,
            origin: OriginRef::Unknown,
            message_date: Some(1_700_000_000),
            grouped_id: None,
            caption: None,
        },
    }]);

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

    let url = format!("{}/1/1", srv.base_url());
    let token = srv.token().as_str().to_string();
    let client = reqwest::Client::new();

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
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: size,
        ops_per_iter: 1,
        extra: serde_json::json!({}),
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
    let mut payload = vec![0u8; total_size as usize];
    fill_deterministic(&mut payload, 0);
    let backend =
        Arc::new(BenchInMemBackend::new(total_size).with_shared_payload(Arc::new(payload)));
    let loc = backend.doc_location(1);
    let engine = open_bench_engine(tmp.path(), AppConfig::default(), backend).await?;
    let allowlist = ServeAllowlist::new([ServeMediaEntry {
        dialog_id: 1,
        message_id: 1,
        file_name: "bench_range.bin".to_string(),
        mime_type: "application/octet-stream".to_string(),
        total_size,
        mtime: Some(1_700_000_000),
        media: MediaDescriptor {
            file_name: Some("bench_range.bin".to_string()),
            mime_type: Some("application/octet-stream".to_string()),
            size: Some(total_size),
            location: loc,
            origin: OriginRef::Unknown,
            message_date: Some(1_700_000_000),
            grouped_id: None,
            caption: None,
        },
    }]);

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

    let url = format!("{}/1/1", srv.base_url());
    let token = srv.token().as_str().to_string();
    let client = reqwest::Client::new();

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
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: num_ranges as u64 * range_size,
        ops_per_iter: num_ranges as u64,
        extra: serde_json::json!({ "mid_file_closed_ranges": mid_file_closed_ranges }),
    })
}

async fn run_sqlite_kv_200(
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

async fn run_sqlite_bitmap_200(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    use tdl_core::{TransferKind, TransferState, TransferTask};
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
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: file_bytes,
        ops_per_iter: count as u64,
        extra: serde_json::json!({ "file_bytes": file_bytes }),
    })
}

fn run_expr_eval_10000(
    scenario: &str,
    iters: usize,
    preconverted: bool,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let compiled = ExprEvaluator::compile(
        r#"Media.Name matches ".*\\.mp4" && Media.Size > 1048576 && !Silent"#,
    )?;
    let msgs = make_synthetic_messages(10_000);
    let env_structs: Vec<tdl_core::EnvMessage> = msgs
        .iter()
        .map(|m| {
            let media = m.media.as_ref().expect("media");
            tdl_core::EnvMessage {
                mentioned: m.mentioned,
                silent: m.silent,
                from_scheduled: m.from_scheduled,
                pinned: m.pinned,
                id: m.id,
                from_id: m.from_id.unwrap_or(0),
                date: m.date,
                message: m.text.clone(),
                media: tdl_core::EnvMessageMedia {
                    name: media.file_name.clone().unwrap_or_default(),
                    size: media.size.unwrap_or(0) as i64,
                    dc: 2,
                },
                views: m.views.unwrap_or(0),
                forwards: m.forwards.unwrap_or(0),
            }
        })
        .collect();
    let pre_vals: Vec<tdl_core::ExprValue> = if preconverted {
        env_structs
            .iter()
            .map(tdl_core::EnvMessage::to_expr_value)
            .collect()
    } else {
        Vec::new()
    };

    let start = Instant::now();
    let mut matched = 0usize;
    for _ in 0..iters {
        matched = 0;
        if preconverted {
            for val in &pre_vals {
                if compiled.eval_bool(val)? {
                    matched += 1;
                }
            }
        } else {
            for env in &env_structs {
                if compiled.eval_bool_env(env)? {
                    matched += 1;
                }
            }
        }
    }
    let elapsed = start.elapsed();
    assert!(matched > 0);

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: 0,
        ops_per_iter: 10_000,
        extra: serde_json::json!({ "matched": matched, "preconverted": preconverted }),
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
            message_id: (i + 1) as i32,
            message_date: 1_704_110_400,
            file_name: names[i % names.len()].to_string(),
            file_caption: String::new(),
            file_size: "1.00 MB".to_string(),
            download_date: 1_704_110_400,
        })
        .collect();
    let values: Vec<tdl_core::TemplateValue> =
        items.iter().map(FileTemplateContext::to_value).collect();

    let start = Instant::now();
    let mut last_len = 0usize;
    for _ in 0..iters {
        for v in &values {
            let rendered = tpl.render(v)?;
            last_len = rendered.len();
        }
    }
    let elapsed = start.elapsed();
    assert!(last_len > 0);

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: 0,
        ops_per_iter: 1000,
        extra: serde_json::json!({}),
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
    let filter = ExprEvaluator::compile("true")?;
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
            let env = tdl_core::EnvMessage {
                mentioned: m.mentioned,
                silent: m.silent,
                from_scheduled: m.from_scheduled,
                pinned: m.pinned,
                id: m.id,
                from_id: m.from_id.unwrap_or(0),
                date: m.date,
                message: m.text.clone(),
                media: tdl_core::EnvMessageMedia {
                    name: media.file_name.clone().unwrap_or_default(),
                    size: media.size.unwrap_or(0) as i64,
                    dc: 2,
                },
                views: m.views.unwrap_or(0),
                forwards: m.forwards.unwrap_or(0),
            };
            if !filter.eval_bool_env(&env)? {
                continue;
            }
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
        scenario: scenario.to_string(),
        iters,
        ns_per_op: elapsed.as_nanos() as f64 / iters as f64,
        bytes_per_op: 0,
        ops_per_iter: 5000,
        extra: serde_json::json!({}),
    })
}

async fn run_f1_error_propagation(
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

async fn run_f2_stalled(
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

async fn run_sqlite_overwrite_at_keys(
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

async fn run_sqlite_concurrent8(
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
