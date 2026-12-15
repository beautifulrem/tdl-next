use super::rate_and_eta;

#[tokio::test]
async fn cdn_subrequests_respect_the_master_dc_cooldown() {
    use super::{ChunkFetchParams, DcPoolCoordinator, fetch_pool_chunk};
    use crate::events::{EngineEvent, EngineEventBus};
    use crate::{CancelToken, EngineConfig};
    use std::sync::Arc;
    use std::time::Duration;
    use tdl_protocol::{BackendConfig, GrammersBackend, MediaPool, ProtocolError};
    use tdl_testkit::MockTelegramCluster;

    for scenario in ["hashes", "reupload", "fallback"] {
        let cluster = MockTelegramCluster::start().await;
        let loc = cluster
            .seed_file_on_dc(2260, vec![0x45; 131_072], 2, None)
            .await;
        cluster
            .faults
            .update(|f| {
                f.cdn_redirect_files.insert(2260);
                f.omit_cdn_hashes = scenario == "hashes";
                f.require_reupload_once = scenario == "reupload";
                if scenario == "fallback" {
                    f.tamper_cdn_offsets.insert(0);
                }
            })
            .await;
        let backend = Arc::new(
            GrammersBackend::connect(
                cluster.build_client_session(),
                cluster.backend_config(BackendConfig::default()),
            )
            .await
            .expect("mock backend"),
        );
        let lane = backend.acquire_lane(2).await.expect("master lane");
        let err = backend
            .get_file_chunk(&lane, &loc, 0, 131_072, false, true, None)
            .await
            .expect_err("CDN redirect");
        let ProtocolError::CdnRedirect(redirect) = err else {
            panic!("expected redirect, got {err:?}");
        };
        let bus = EngineEventBus::new(16, Duration::ZERO);
        let mut events = bus.subscribe();
        let pool = DcPoolCoordinator::new(
            &EngineConfig::default(),
            backend.clone(),
            backend.clone(),
            bus,
        );
        cluster.clear_audit_log().await;
        pool.cooldowns().record_dc_flood(2, 60, false);
        let cancel = CancelToken::new();
        let fetch = fetch_pool_chunk(
            &pool,
            ChunkFetchParams {
                task_id: None,
                location: &loc,
                cdn_redirect: Some(&redirect),
                offset: 0,
                limit: 131_072,
                precise: false,
                force_master: false,
                takeout_id: None,
            },
            &cancel,
        );
        tokio::pin!(fetch);
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                ev = events.recv() => assert!(matches!(ev.expect("wait"), EngineEvent::RateLimitWait { dc_id: Some(2), .. })),
                _ = &mut fetch => panic!("{scenario} did not wait for the master"),
            }
            cancel.cancel();
            assert!(fetch.await.expect_err("interrupted").is_canceled());
        }).await.expect("cancellable wait");
        let log = cluster.audit_log().await;
        assert!(!log.iter().any(|e| e.dc_id == 2), "{scenario}: {log:?}");
        if scenario != "hashes" {
            assert!(log.iter().any(|e| e.dc_id == 203), "{scenario}: {log:?}");
        }
        backend.shutdown().await;
    }
}

#[test]
fn resumed_bytes_are_excluded_from_the_rate() {
    let (bps, eta) = rate_and_eta(1000, 600, 2000, 2.0);
    assert_eq!(bps, 200);
    assert_eq!(eta, Some(5));
}

#[test]
fn zero_elapsed_is_guarded() {
    let (bps, _) = rate_and_eta(100, 0, 200, 0.0);
    assert_eq!(bps, 100_000);
}

#[test]
fn eta_is_none_when_done_or_rate_is_zero() {
    let (_, eta_done) = rate_and_eta(2000, 0, 2000, 2.0);
    assert_eq!(eta_done, None);
    let (bps, eta_zero) = rate_and_eta(0, 0, 2000, 2.0);
    assert_eq!(bps, 0);
    assert_eq!(eta_zero, None);
}

#[test]
fn fully_resumed_transfer_does_not_inflate_rate() {
    let (bps, eta) = rate_and_eta(900, 900, 1000, 3.0);
    assert_eq!(bps, 0);
    assert_eq!(eta, None);
}
