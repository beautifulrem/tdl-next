use super::*;
use tdl_protocol::MediaPool;

#[tokio::test]
async fn seeded_messages_use_the_peer_kind_and_id() {
    let mut backend = InMemBackend::new(1024);
    let user = PeerRefData {
        id: 42,
        kind: PeerIdKind::User,
        access_hash: Some(10),
    };
    let channel = PeerRefData {
        kind: PeerIdKind::Channel,
        access_hash: Some(20),
        ..user.clone()
    };
    backend.seed_message(user.clone(), 7, 101, 1024, "user.bin");
    assert!(
        backend
            .get_messages(&channel, &[7])
            .await
            .expect("unseeded channel")
            .is_empty()
    );
    backend.seed_message(channel.clone(), 7, 102, 1024, "channel.bin");
    for (peer, expected) in [(user, 101), (channel, 102)] {
        let messages = backend.get_messages(&peer, &[7]).await.expect("messages");
        assert_eq!(messages[0].peer, peer);
        assert!(
            matches!(messages[0].media.as_ref().expect("media").location, FileLocation::Document { id, .. } if id == expected)
        );
    }
}

#[tokio::test]
async fn resolve_numeric_ids_before_looking_up_seeded_messages() {
    let mut backend = InMemBackend::new(1024);
    let group = PeerRefData {
        kind: PeerIdKind::Chat,
        id: 42,
        access_hash: None,
    };
    let channel = PeerRefData {
        kind: PeerIdKind::Channel,
        id: 42,
        access_hash: Some(500),
    };
    backend.seed_message(group.clone(), 7, 101, 1024, "group.bin");
    let unambiguous = backend
        .resolve_peer(&LinkTarget::NumericId(42))
        .await
        .expect("group");
    assert_eq!(unambiguous, group);
    backend.seed_message(channel.clone(), 7, 102, 1024, "channel.bin");
    for (id, expected) in [(-42, group), (-1_000_000_000_042, channel)] {
        let peer = backend
            .resolve_peer(&LinkTarget::NumericId(id))
            .await
            .expect("peer");
        assert_eq!(peer, expected);
        let messages = backend.get_messages(&peer, &[7]).await.expect("messages");
        assert_eq!(messages[0].peer, expected);
    }
    assert!(matches!(
        backend.resolve_peer(&LinkTarget::NumericId(42)).await,
        Err(ProtocolError::InvalidInput(_))
    ));
    for id in [0, i64::MIN] {
        assert!(matches!(
            backend.resolve_peer(&LinkTarget::NumericId(id)).await,
            Err(ProtocolError::NotFound(_))
        ));
    }
}

#[tokio::test]
async fn synthetic_dates_stay_valid_for_large_message_ids() {
    let mut backend = InMemBackend::new(1024);
    let peer = PeerRefData {
        id: 42,
        kind: PeerIdKind::Channel,
        access_hash: Some(20),
    };
    backend.seed_message(peer.clone(), i32::MAX, 103, 1024, "last.bin");
    let messages = backend
        .get_messages(&peer, &[i32::MAX])
        .await
        .expect("messages");
    assert_eq!(messages[0].id, i32::MAX);
    assert_eq!(messages[0].date, i32::MAX);
}

#[tokio::test]
async fn get_file_chunk_rejects_chunk_specs_the_real_backend_rejects() {
    let backend = InMemBackend::new(4 * 1024 * 1024);
    let lease = backend.acquire_lane(2).await.expect("lane");
    let loc = FileLocation::Document {
        id: 1,
        access_hash: 0,
        file_reference: Vec::new(),
        dc_id: 2,
        thumb_size: None,
    };
    for (offset, limit, precise) in [
        (0, 1_048_576, false),
        (0, 0, false),
        (100, 4096, false),
        (1_044_480, 8192, false),
        (1_047_552, 2048, true),
    ] {
        let res = backend
            .get_file_chunk(&lease, &loc, offset, limit, precise, false, None)
            .await;
        assert!(
            matches!(res, Err(ProtocolError::InvalidChunkSpec(_))),
            "({offset}, {limit}, precise={precise}) must be rejected, got {:?}",
            res.map(|chunk| chunk.bytes.len())
        );
    }

    let chunk = backend
        .get_file_chunk(&lease, &loc, 524_288, 524_288, false, false, None)
        .await
        .expect("a valid 512 KiB chunk is served");
    assert_eq!(chunk.bytes.len(), 524_288);
}

#[tokio::test]
async fn get_file_chunk_returns_empty_beyond_short_shared_payload() {
    let backend = InMemBackend::new(65_536).with_shared_payload(Arc::new(vec![0xAB; 4096]));
    let lease = backend.acquire_lane(2).await.expect("lane");
    let loc = FileLocation::Document {
        id: 1,
        access_hash: 0,
        file_reference: Vec::new(),
        dc_id: 2,
        thumb_size: None,
    };
    let chunk = backend
        .get_file_chunk(&lease, &loc, 8192, 4096, false, false, None)
        .await
        .expect("offset past short shared payload must not panic");
    assert!(chunk.bytes.is_empty());
}
