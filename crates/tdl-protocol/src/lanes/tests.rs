use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use grammers_mtsender::{ConnectionParams, SenderPool};
use tokio::sync::Barrier;

use super::*;

fn test_pool(home_dc: i32, target_dc: i32, max_lanes_per_dc: usize) -> MediaLanePool {
    let session = Arc::new(TdlSession::new(home_dc));
    let dummy_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9);
    session.set_dc_endpoint(home_dc, dummy_addr, None, false, false);
    session.set_dc_endpoint(target_dc, dummy_addr, None, true, false);
    session.set_dc_endpoint(target_dc, dummy_addr, None, false, false);

    let main_sender = SenderPool::with_configuration(
        Arc::new(session.adapter()),
        2040,
        ConnectionParams::default(),
    );
    let main_handle = main_sender.handle.thin.clone();
    drop(main_sender.runner);
    drop(main_sender.updates);

    let backend_cfg = BackendConfig {
        max_lanes_per_dc,
        ..BackendConfig::default()
    };
    let main = MainHandle::for_test(main_handle, Arc::clone(&session), backend_cfg.clone());
    MediaLanePool::new(backend_cfg, None, session, main, None)
}

#[tokio::test]
async fn acquire_lane_expands_while_busy_then_reuses_the_least_loaded_lane() {
    let pool = test_pool(1, 2, 2);

    let first = pool.acquire_lane(1).await.expect("first");
    let second = pool.acquire_lane(1).await.expect("second");
    assert_eq!((first.lane_index, second.lane_index), (0, 1));

    // At the cap every lane is busy: the first least-loaded lane is shared.
    let third = pool.acquire_lane(1).await.expect("third");
    assert_eq!(third.lane_index, 0);
    assert_eq!(third.in_flight(), 2);

    // An idle lane is reused before anything else.
    drop(second);
    let fourth = pool.acquire_lane(1).await.expect("fourth");
    assert_eq!(fourth.lane_index, 1);
    assert_eq!(fourth.in_flight(), 1);

    drop((first, third, fourth));
    let idle = pool.acquire_lane(1).await.expect("idle");
    assert_eq!(idle.lane_index, 0);
    let metrics = pool.metrics();
    assert_eq!(metrics.total_lanes, 2);
    assert_eq!(metrics.total_in_flight, 1);

    drop(idle);
    pool.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_acquire_lane_on_idle_pool_assigns_distinct_lanes() {
    for _ in 0..10 {
        let pool = Arc::new(test_pool(1, 2, 4));
        write_lock(&pool.auth_exported).insert(2);

        // Seed idle lane 0 (`in_flight == 0`) just like after the initial probe chunk.
        let warmup_lease = pool.acquire_lane(2).await.expect("warmup acquire");
        assert_eq!(warmup_lease.lane_index, 0);
        drop(warmup_lease);

        let before = pool.metrics();
        assert_eq!(before.total_lanes, 1);
        assert_eq!(before.total_in_flight, 0);

        let barrier = Arc::new(Barrier::new(2));
        let p1 = Arc::clone(&pool);
        let b1 = Arc::clone(&barrier);
        let t1 = tokio::spawn(async move {
            b1.wait().await;
            p1.acquire_lane(2).await
        });

        let p2 = Arc::clone(&pool);
        let b2 = Arc::clone(&barrier);
        let t2 = tokio::spawn(async move {
            b2.wait().await;
            p2.acquire_lane(2).await
        });

        let (lease_a, lease_b) = tokio::join!(
            async { t1.await.expect("task 1").expect("acquire 1") },
            async { t2.await.expect("task 2").expect("acquire 2") },
        );

        assert_ne!(
            lease_a.lane_index, lease_b.lane_index,
            "concurrent callers must not race onto the same idle lane"
        );
        assert_ne!(lease_a.session_id_tag, lease_b.session_id_tag);
        assert_eq!(lease_a.in_flight(), 1);
        assert_eq!(lease_b.in_flight(), 1);

        let during = pool.metrics();
        assert_eq!(during.total_lanes, 2);
        assert_eq!(during.total_in_flight, 2);

        drop(lease_a);
        drop(lease_b);
        let after = pool.metrics();
        assert_eq!(after.total_in_flight, 0);

        pool.shutdown();
    }
}

#[tokio::test]
async fn mode_transition_isolates_media_only_lanes_from_primary_lanes_and_tracks_proxy_epoch() {
    let pool = test_pool(1, 4, 2);
    let primary_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(149, 154, 167, 91)), 443);
    let media_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(149, 154, 167, 92)), 443);
    let epoch0 = pool.proxy_epoch.load(Ordering::Acquire);
    let auth_epoch0 = pool.auth_epoch.load(Ordering::Acquire);

    // Start with an active primary lane on DC 4.
    let primary_lease = pool
        .select_or_spawn_lane(4, primary_addr, false, 2, epoch0, auth_epoch0)
        .expect("open")
        .expect("primary lease");
    assert!(!primary_lease.is_media_only);

    // Once media_only is discovered, first_lane & select_or_spawn_lane must NOT return
    // the existing primary lane, while keeping the active primary lease intact.
    let (media_first, media_first_lease) = pool.first_lane(4, media_addr, true).expect("open");
    assert!(media_first.is_media_only);
    assert_eq!(media_first.pinned_addr, media_addr);
    assert_ne!(media_first.session_id_tag, primary_lease.session_id_tag);
    assert_eq!(media_first_lease.in_flight(), 1);

    // While the bootstrapping media_first_lease is active, a concurrent primary selection
    // must NOT prune `media_first`.
    let extra_primary = pool
        .select_or_spawn_lane(4, primary_addr, false, 2, epoch0, auth_epoch0)
        .expect("open")
        .expect("extra primary lease");
    assert!(
        read_lock(&pool.lanes)[&4]
            .iter()
            .any(|l| l.session_id_tag == media_first.session_id_tag),
        "in-flight bootstrapping lane from first_lane must not be pruned"
    );
    drop(extra_primary);
    drop(media_first_lease);

    let media_lease = pool
        .select_or_spawn_lane(4, media_addr, true, 2, epoch0, auth_epoch0)
        .expect("open")
        .expect("media lease");
    assert!(media_lease.is_media_only);
    assert_eq!(media_lease.session_id_tag, media_first.session_id_tag);
    assert_eq!(pool.metrics().total_lanes, 2);

    // Once the primary lease drops, the next media_only selection prunes the idle primary lane.
    drop(primary_lease);
    let media_lease_2 = pool
        .select_or_spawn_lane(4, media_addr, true, 2, epoch0, auth_epoch0)
        .expect("open")
        .expect("second media lease");
    assert!(media_lease_2.is_media_only);
    assert_eq!(pool.metrics().total_lanes, 2); // 2 media_only lanes, 0 primary lanes
    assert!(
        read_lock(&pool.lanes)[&4]
            .iter()
            .all(|l| l.is_media_only && l.pinned_addr == media_addr)
    );
    drop((media_lease, media_lease_2));

    // primary_lane must replace a cached foreign primary lane when the DC IP changes.
    let new_primary_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(149, 154, 167, 93)), 443);
    let p_old = pool
        .primary_lane(4, primary_addr, None)
        .expect("open")
        .expect("primary lane");
    let p_same = pool
        .primary_lane(4, primary_addr, None)
        .expect("open")
        .expect("same primary lane");
    assert_eq!(p_old.session_id_tag, p_same.session_id_tag);
    let p_new = pool
        .primary_lane(4, new_primary_addr, None)
        .expect("open")
        .expect("new primary lane");
    assert_ne!(p_old.session_id_tag, p_new.session_id_tag);
    assert_eq!(p_new.pinned_addr, new_primary_addr);
    drop((p_old, p_same, p_new));

    // Bumping proxy_epoch rejects stale-epoch lane insertions.
    pool.set_proxy_url(None);
    assert!(
        pool.select_or_spawn_lane(4, media_addr, true, 2, epoch0, auth_epoch0)
            .expect("open")
            .is_none()
    );
    assert_eq!(pool.metrics().total_lanes, 0);

    pool.shutdown();
    assert!(
        pool.acquire_lane(4).await.is_err(),
        "shutdown pool must reject new lane acquires instead of spawning tasks"
    );
    assert!(
        pool.ensure_test_dc_auth_key(4).await.is_err(),
        "shutdown pool must reject test DC pre-auth"
    );
    assert_eq!(pool.metrics().total_lanes, 0);
}

#[tokio::test]
async fn invalidation_bumps_auth_epoch_and_rejects_stale_acquires() {
    let pool = test_pool(1, 4, 2);
    let primary_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(149, 154, 167, 91)), 443);
    let key_v1 = [0x11u8; 256];
    let key_v2 = [0x22u8; 256];
    pool.session.set_auth_key(4, key_v1);
    write_lock(&pool.auth_exported).insert(4);

    let proxy_ep = pool.proxy_epoch.load(Ordering::Acquire);
    let auth_ep0 = pool.auth_epoch.load(Ordering::Acquire);

    let primary = pool
        .primary_lane(4, primary_addr, Some((proxy_ep, auth_ep0)))
        .expect("open")
        .expect("primary lane");
    let lease = pool
        .select_or_spawn_lane(4, primary_addr, false, 2, proxy_ep, auth_ep0)
        .expect("open")
        .expect("media lane");
    assert_eq!(pool.metrics().total_lanes, 1);

    // Matching key invalidation clears key + auth_exported, bumps auth_epoch, and drains lanes.
    pool.invalidate_rejected_key(4, false, Some(&key_v1), &primary)
        .await;
    let auth_ep1 = pool.auth_epoch.load(Ordering::Acquire);
    assert_eq!(auth_ep1, auth_ep0 + 1);
    assert!(!pool.session.has_auth_key(4));
    assert!(!read_lock(&pool.auth_exported).contains(&4));
    assert_eq!(pool.metrics().total_lanes, 0);
    assert!(read_lock(&pool.primary_lanes).is_empty());
    drop(lease);

    // Stale auth_epoch callers cannot insert lanes with pre-invalidation auth state.
    assert!(
        pool.select_or_spawn_lane(4, primary_addr, false, 2, proxy_ep, auth_ep0)
            .expect("open")
            .is_none()
    );
    assert!(
        pool.primary_lane(4, primary_addr, Some((proxy_ep, auth_ep0)))
            .expect("open")
            .is_none()
    );
    assert_eq!(pool.metrics().total_lanes, 0);
    assert!(read_lock(&pool.primary_lanes).is_empty());

    // Mismatched key invalidation preserves the replacement key, auth_epoch, and healthy lanes.
    pool.session.set_auth_key(4, key_v2);
    write_lock(&pool.auth_exported).insert(4);
    let healthy = pool
        .primary_lane(4, primary_addr, Some((proxy_ep, auth_ep1)))
        .expect("open")
        .expect("healthy primary");
    pool.invalidate_rejected_key(4, false, Some(&key_v1), &primary)
        .await;
    assert_eq!(pool.auth_epoch.load(Ordering::Acquire), auth_ep1);
    assert_eq!(
        pool.session.auth_key_snapshot(4).as_deref().map(|k| **k),
        Some(key_v2)
    );
    assert!(read_lock(&pool.auth_exported).contains(&4));
    assert!(
        read_lock(&pool.primary_lanes)
            .get(&4)
            .is_some_and(|cur| Arc::ptr_eq(cur, &healthy))
    );

    pool.shutdown();
}
