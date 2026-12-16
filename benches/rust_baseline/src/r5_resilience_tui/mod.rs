mod resume_tui;

use std::net::SocketAddr;
use std::time::Instant;

use tdl_core::{AppConfig, OriginRef, PeerIdKind, PeerRefData};
use tdl_protocol::ProxyConfig;
use tdl_testkit::{
    MockChannelSpec, MockHttpProxy, MockHttpsProxy, MockMessageSpec, MockSocks5Proxy,
    MockTelegramCluster,
};

use crate::bench_backend::{bench_download_request, seed_checked_file, sha256_file_stream};
use crate::parity_scenarios::BenchOutput;
use crate::r5_transfer::{run_mtproto_dl, setup_mtproto_engine};

use resume_tui::{run_fault_crash_resume, run_tui_burst};

pub async fn run_r5_resilience_tui_scenario(
    scenario: &str,
    iters: usize,
) -> Result<Option<BenchOutput>, Box<dyn std::error::Error>> {
    let out = match scenario {
        "R5_5a_proxy_socks5" => {
            run_proxy_dl(
                scenario,
                Proxy::Socks5(MockSocks5Proxy::start(None).await),
                iters,
            )
            .await
        }
        "R5_5b_proxy_http_connect" => {
            run_proxy_dl(scenario, Proxy::Http(MockHttpProxy::start().await), iters).await
        }
        "R5_5c_proxy_https_connect" => {
            run_proxy_dl(scenario, Proxy::Https(MockHttpsProxy::start().await), iters).await
        }
        "R5_6a_fault_tcp_drop" => {
            run_fault_download(scenario, iters, DownloadFault::Disconnect).await
        }
        "R5_6b_fault_flood_wait" => {
            run_fault_download(scenario, iters, DownloadFault::FloodWait).await
        }
        "R5_6c_fault_file_ref_expired" => {
            run_fault_download(scenario, iters, DownloadFault::ExpiredReference).await
        }
        "R5_6d_fault_cdn_filehash" => run_fault_download(scenario, iters, DownloadFault::Cdn).await,
        "R5_6e_fault_crash_resume" => run_fault_crash_resume(scenario, iters).await,
        "R5_7_tui_render_burst" => run_tui_burst(scenario, iters),
        _ => return Ok(None),
    };
    out.map(Some)
}

enum Proxy {
    Socks5(MockSocks5Proxy),
    Http(MockHttpProxy),
    Https(MockHttpsProxy),
}

async fn run_proxy_dl(
    scenario: &str,
    proxy: Proxy,
    iters: usize,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let connect = |addr: SocketAddr, ca: Option<Vec<u8>>| ProxyConfig::HttpConnect {
        host: addr.ip().to_string(),
        port: addr.port(),
        username: None,
        password: None,
        tls: ca.is_some(),
        tls_verify: ca.is_some(),
        custom_ca_pem: ca,
    };
    let proxy_cfg = match &proxy {
        Proxy::Socks5(p) => ProxyConfig::Socks5 {
            host: p.addr().ip().to_string(),
            port: p.addr().port(),
            username: None,
            password: None,
            remote_dns: true,
        },
        Proxy::Http(p) => connect(p.addr(), None),
        Proxy::Https(p) => connect(p.addr(), Some(p.ca_cert_pem().to_vec())),
    };

    let mut result = run_mtproto_dl(scenario, 16 << 20, proxy_cfg, iters).await?;
    let tunneled = match &proxy {
        Proxy::Socks5(p) => p.tunneled_connections(),
        Proxy::Http(p) => p.tunneled_connections(),
        Proxy::Https(p) => p.tunneled_connections(),
    };
    assert!(
        tunneled > 0,
        "proxy benchmark must use the configured tunnel"
    );

    result.extra = serde_json::json!({ "tunneled_connections": tunneled });
    Ok(result)
}

#[derive(Clone, Copy)]
enum DownloadFault {
    Disconnect,
    FloodWait,
    ExpiredReference,
    Cdn,
}

async fn run_fault_download(
    scenario: &str,
    iters: usize,
    fault: DownloadFault,
) -> Result<BenchOutput, Box<dyn std::error::Error>> {
    let (seed, file_id, file_prefix) = match fault {
        DownloadFault::Disconnect => (0x74, 53_001, "drop"),
        DownloadFault::FloodWait => (0x75, 53_002, "flood"),
        DownloadFault::ExpiredReference => (0x76, 53_003, "fref"),
        DownloadFault::Cdn => (0x77, 53_004, "cdn"),
    };
    const SIZE: u64 = 16 << 20;
    let cluster = MockTelegramCluster::start().await;
    let (mut loc, expected_hash) = seed_checked_file(&cluster, file_id, SIZE, seed).await;
    let mut origin = OriginRef::Unknown;
    if matches!(fault, DownloadFault::ExpiredReference) {
        cluster
            .seed_channel(MockChannelSpec::broadcast(701, 701_111, "Bench Chan", None))
            .await;
        cluster
            .seed_message(MockMessageSpec::new(701, 1, "ref").with_file(file_id, "ref.bin"))
            .await;
        let stale = b"stale_ref".to_vec();
        loc = loc.with_file_reference(stale.clone());
        cluster
            .faults
            .update(|f| {
                f.expired_file_refs.insert(stale);
            })
            .await;
        origin = OriginRef::Message {
            peer: PeerRefData {
                id: 701,
                kind: PeerIdKind::Channel,
                access_hash: Some(701_111),
            },
            message_id: 1,
        };
    }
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
        cluster
            .faults
            .update(|f| match fault {
                DownloadFault::Disconnect => f.drop_tcp_after_get_file_requests = Some(8),
                DownloadFault::FloodWait => f.next_flood_wait = Some((1, false)),
                DownloadFault::ExpiredReference => {}
                DownloadFault::Cdn => {
                    f.cdn_redirect_files.insert(file_id);
                    f.require_reupload_once = true;
                }
            })
            .await;
        let mut req = bench_download_request(
            out_dir.clone(),
            format!("{file_prefix}_{i}.bin"),
            SIZE,
            loc.clone(),
        );
        req.media.mime_type = None;
        req.media.origin = origin.clone();
        let iter_start = Instant::now();
        let res = engine.run_download(req, engine.cancel_token()).await?;
        total_ns += iter_start.elapsed().as_nanos();
        assert_eq!(sha256_file_stream(&res.destination)?, expected_hash);
        std::fs::remove_file(&res.destination)?;
    }
    engine.shutdown().await?;
    backend.shutdown().await;

    Ok(BenchOutput {
        bytes_per_op: SIZE,
        ..BenchOutput::measured(scenario, iters, total_ns)
    })
}
