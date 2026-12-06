mod resume_tui;

use std::time::Instant;

use sha2::{Digest as _, Sha256};
use tdl_core::{AppConfig, OriginRef, PeerIdKind, PeerRefData};
use tdl_protocol::ProxyConfig;
use tdl_testkit::{
    FaultRule, MockChannelSpec, MockHttpProxy, MockHttpsProxy, MockMessageSpec, MockSocks5Proxy,
    MockTelegramCluster,
};

use crate::bench_backend::{bench_download_request, sha256_file_stream};
use crate::parity_scenarios::BenchOutput;
use crate::r5_transfer::setup_mtproto_engine;

use resume_tui::{run_fault_crash_resume, run_tui_burst};

pub async fn run_r5_resilience_tui_scenario(
    scenario: &str,
    iters: usize,
) -> Result<Option<BenchOutput>, Box<dyn std::error::Error>> {
    let out = match scenario {
        "R5_5a_proxy_socks5" => run_proxy_dl(scenario, ProxyKind::Socks5, iters).await?,
        "R5_5b_proxy_http_connect" => run_proxy_dl(scenario, ProxyKind::Http, iters).await?,
        "R5_5c_proxy_https_connect" => run_proxy_dl(scenario, ProxyKind::Https, iters).await?,
        "R5_6a_fault_tcp_drop" => {
            run_fault_download_bench(scenario, iters, 0x74, 53_001, "drop", |f| {
                f.drop_tcp_after_get_file_requests = Some(8);
            })
            .await?
        }
        "R5_6b_fault_flood_wait" => {
            run_fault_download_bench(scenario, iters, 0x75, 53_002, "flood", |f| {
                f.next_flood_wait = Some((1, false));
            })
            .await?
        }
        "R5_6c_fault_file_ref_expired" => run_fault_file_ref(scenario, iters).await?,
        "R5_6d_fault_cdn_filehash" => {
            run_fault_download_bench(scenario, iters, 0x77, 53_004, "cdn", |f| {
                f.cdn_redirect_files.insert(53_004);
                f.require_reupload_once = true;
            })
            .await?
        }
        "R5_6e_fault_crash_resume" => run_fault_crash_resume(scenario, iters).await?,
        "R5_7_tui_render_burst" => run_tui_burst(scenario, iters).await?,
        _ => return Ok(None),
    };
    Ok(Some(out))
}

#[derive(Clone, Copy)]
enum ProxyKind {
    Socks5,
    Http,
    Https,
}

async fn run_proxy_dl(
    scenario: &str,
    kind: ProxyKind,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const SIZE: u64 = 16 << 20;
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(SIZE as usize, 0x73);
    let expected_hash: [u8; 32] = Sha256::digest(&payload).into();
    let loc = cluster.seed_file(52_001, payload).await;

    let socks = match kind {
        ProxyKind::Socks5 => Some(MockSocks5Proxy::start(None).await),
        _ => None,
    };
    let http_proxy = match kind {
        ProxyKind::Http => Some(MockHttpProxy::start().await),
        _ => None,
    };
    let https_proxy = match kind {
        ProxyKind::Https => Some(MockHttpsProxy::start().await),
        _ => None,
    };

    let proxy_cfg = match kind {
        ProxyKind::Socks5 => {
            let s = socks.as_ref().ok_or("missing socks")?;
            ProxyConfig::Socks5 {
                host: s.addr().ip().to_string(),
                port: s.addr().port(),
                username: None,
                password: None,
                remote_dns: true,
            }
        }
        ProxyKind::Http => {
            let h = http_proxy.as_ref().ok_or("missing http")?;
            ProxyConfig::HttpConnect {
                host: h.addr().ip().to_string(),
                port: h.addr().port(),
                username: None,
                password: None,
                tls: false,
                tls_verify: false,
                custom_ca_pem: None,
            }
        }
        ProxyKind::Https => {
            let h = https_proxy.as_ref().ok_or("missing https")?;
            ProxyConfig::HttpConnect {
                host: h.addr().ip().to_string(),
                port: h.addr().port(),
                username: None,
                password: None,
                tls: true,
                tls_verify: true,
                custom_ca_pem: Some(h.ca_cert_pem().to_vec()),
            }
        }
    };

    let (tmp, engine, backend) = setup_mtproto_engine(
        &cluster,
        AppConfig {
            threads: 4,
            pool_size: 4,
            limit: 2,
            ..AppConfig::default()
        },
        proxy_cfg,
    )
    .await?;
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir)?;

    let mut total_ns = 0u128;
    for i in 0..iters {
        let iter_start = Instant::now();
        let res = engine
            .run_download(
                bench_download_request(
                    out_dir.clone(),
                    format!("proxy_{i}.bin"),
                    SIZE,
                    loc.clone(),
                ),
                engine.cancel_token(),
            )
            .await?;
        total_ns += iter_start.elapsed().as_nanos();
        assert_eq!(sha256_file_stream(&res.destination)?, expected_hash);
        std::fs::remove_file(&res.destination)?;
    }

    let tunneled = socks
        .as_ref()
        .map(|s| s.tunneled_connections())
        .or_else(|| http_proxy.as_ref().map(|h| h.tunneled_connections()))
        .or_else(|| https_proxy.as_ref().map(|h| h.tunneled_connections()))
        .unwrap_or(0);

    engine.shutdown().await?;
    backend.shutdown().await;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: total_ns as f64 / iters as f64,
        bytes_per_op: SIZE,
        ops_per_iter: 1,
        extra: serde_json::json!({ "tunneled_connections": tunneled }),
    })
}

async fn run_fault_download_bench<F>(
    scenario: &str,
    iters: usize,
    seed: u8,
    file_id: i64,
    file_prefix: &str,
    mut per_iter_fault: F,
) -> Result<BenchOutput, Box<dyn std::error::Error>>
where
    F: FnMut(&mut FaultRule),
{
    const SIZE: u64 = 16 << 20;
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(SIZE as usize, seed);
    let expected_hash: [u8; 32] = Sha256::digest(&payload).into();
    let loc = cluster.seed_file(file_id, payload).await;
    let (tmp, engine, backend) = setup_mtproto_engine(
        &cluster,
        AppConfig {
            threads: 4,
            pool_size: 4,
            ..AppConfig::default()
        },
        ProxyConfig::Direct,
    )
    .await?;
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir)?;

    let mut total_ns = 0u128;
    for i in 0..iters {
        cluster.faults.update(&mut per_iter_fault).await;
        let mut req = bench_download_request(
            out_dir.clone(),
            format!("{file_prefix}_{i}.bin"),
            SIZE,
            loc.clone(),
        );
        req.media.mime_type = None;
        let iter_start = Instant::now();
        let res = engine.run_download(req, engine.cancel_token()).await?;
        total_ns += iter_start.elapsed().as_nanos();
        assert_eq!(sha256_file_stream(&res.destination)?, expected_hash);
        std::fs::remove_file(&res.destination)?;
    }
    engine.shutdown().await?;
    backend.shutdown().await;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: total_ns as f64 / iters as f64,
        bytes_per_op: SIZE,
        ops_per_iter: 1,
        extra: serde_json::json!({}),
    })
}

async fn run_fault_file_ref(
    scenario: &str,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    const SIZE: u64 = 16 << 20;
    let cluster = MockTelegramCluster::start().await;
    cluster
        .seed_channel(MockChannelSpec {
            id: 701,
            access_hash: 701_111,
            title: "Bench Chan".into(),
            username: None,
            broadcast: true,
            megagroup: false,
            forum: false,
            noforwards: false,
            photo_id: None,
        })
        .await;
    let payload = MockTelegramCluster::deterministic_bytes(SIZE as usize, 0x76);
    let expected_hash: [u8; 32] = Sha256::digest(&payload).into();
    let loc = cluster.seed_file(53_003, payload).await;
    let stale_loc = loc.with_file_reference(b"stale_ref".to_vec());
    let peer = PeerRefData {
        id: 701,
        kind: PeerIdKind::Channel,
        access_hash: Some(701_111),
    };
    cluster
        .seed_message(MockMessageSpec {
            id: 1,
            peer_id: 701,
            grouped_id: None,
            text: "ref".into(),
            file_id: 53_003,
            file_name: "ref.bin".into(),
            dc_id: 1,
            file_ref: b"fresh_ref".to_vec(),
        })
        .await;
    cluster
        .faults
        .update(|f| {
            f.expired_file_refs.insert(b"stale_ref".to_vec());
        })
        .await;

    let (tmp, engine, backend) = setup_mtproto_engine(
        &cluster,
        AppConfig {
            threads: 4,
            pool_size: 4,
            ..AppConfig::default()
        },
        ProxyConfig::Direct,
    )
    .await?;
    let out_dir = tmp.path().join("out");
    std::fs::create_dir_all(&out_dir)?;

    let mut total_ns = 0u128;
    for i in 0..iters {
        let mut req = bench_download_request(
            out_dir.clone(),
            format!("fref_{i}.bin"),
            SIZE,
            stale_loc.clone(),
        );
        req.media.mime_type = None;
        req.media.origin = OriginRef::Message {
            peer: peer.clone(),
            message_id: 1,
        };
        let iter_start = Instant::now();
        let res = engine.run_download(req, engine.cancel_token()).await?;
        total_ns += iter_start.elapsed().as_nanos();
        assert_eq!(sha256_file_stream(&res.destination)?, expected_hash);
        std::fs::remove_file(&res.destination)?;
    }
    engine.shutdown().await?;
    backend.shutdown().await;

    Ok(BenchOutput {
        scenario: scenario.to_string(),
        iters,
        ns_per_op: total_ns as f64 / iters as f64,
        bytes_per_op: SIZE,
        ops_per_iter: 1,
        extra: serde_json::json!({}),
    })
}
