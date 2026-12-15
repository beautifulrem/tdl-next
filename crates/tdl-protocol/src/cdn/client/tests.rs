use super::*;

async fn dummy_sender(addr: SocketAddr, key_byte: u8) -> CdnSender {
    connect_with_auth(
        transport::Full::new(),
        ServerAddr::Tcp { address: addr },
        [key_byte; 256],
    )
    .await
    .expect("connect dummy sender to local listener")
}

#[tokio::test]
async fn invalidate_cdn_auth_key_preserves_newer_generation() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local addr");
    let accept_task = tokio::spawn(async move {
        let mut conns = Vec::new();
        for _ in 0..4 {
            if let Ok((stream, _)) = listener.accept().await {
                conns.push(stream);
            }
        }
        conns
    });

    let client = CdnClient::new(12345, None, Some(Duration::from_secs(5)), None);
    let dc_id = 203;
    let pool_key: CdnSenderPoolKey = (dc_id, addr);
    let epoch0 = client.lock_senders().epoch;

    let gen1 = client
        .store_auth_key(dc_id, Zeroizing::new([1u8; 256]))
        .await;
    let sender_gen1_a = dummy_sender(addr, 1).await;
    let sender_gen1_b = dummy_sender(addr, 1).await;
    client.return_cdn_sender_sync(pool_key, gen1.generation, epoch0, sender_gen1_a);

    // A concurrent worker refreshes the DC auth key to gen2 and pools a gen2 sender.
    let gen2 = client
        .store_auth_key(dc_id, Zeroizing::new([2u8; 256]))
        .await;
    assert_ne!(gen1.generation, gen2.generation);
    let sender_gen2 = dummy_sender(addr, 2).await;
    client.return_cdn_sender_sync(pool_key, gen2.generation, epoch0, sender_gen2);

    // Late -404 from an in-flight gen1 request must NOT wipe gen2's key or sender.
    client.invalidate_cdn_auth_key(dc_id, gen1.generation).await;

    {
        let keys = client.cdn_auth_keys.read().await;
        let cached = keys.get(&dc_id).expect("gen2 key must survive gen1 -404");
        assert_eq!(cached.generation, gen2.generation);
        assert_eq!(cached.key[0], 2);
    }
    {
        let pool = client.lock_senders();
        let senders = pool
            .senders
            .get(&pool_key)
            .expect("gen2 sender must survive gen1 -404");
        assert_eq!(senders.len(), 1);
        assert_eq!(senders[0].generation, gen2.generation);
    }

    // Returning another in-flight gen1 sender after rotation must be ignored.
    client.return_cdn_sender_sync(pool_key, gen1.generation, epoch0, sender_gen1_b);
    assert_eq!(
        client.lock_senders().senders.get(&pool_key).map(Vec::len),
        Some(1)
    );

    // set_proxy_url atomically updates proxy_url, clears senders, and bumps epoch so
    // in-flight senders from an older epoch are dropped.
    let next_proxy = Some(Zeroizing::new("socks5://127.0.0.1:1080".to_string()));
    client.set_proxy_url(next_proxy.clone());
    {
        let pool = client.lock_senders();
        assert!(!pool.senders.contains_key(&pool_key));
        assert_eq!(pool.proxy_url, next_proxy);
        assert_eq!(pool.epoch, epoch0 + 1);
    }
    let stale_epoch_sender = dummy_sender(addr, 2).await;
    client.return_cdn_sender_sync(pool_key, gen2.generation, epoch0, stale_epoch_sender);
    assert!(
        !client.lock_senders().senders.contains_key(&pool_key),
        "stale-epoch sender must not be re-pooled after set_proxy_url"
    );

    // Invalidating the current generation removes both the key and its pooled sender.
    client.invalidate_cdn_auth_key(dc_id, gen2.generation).await;
    assert!(!client.cdn_auth_keys.read().await.contains_key(&dc_id));
    assert!(!client.lock_senders().senders.contains_key(&pool_key));

    // Shutdown rejects subsequent CDN fetches without dialing.
    client.shutdown();
    assert!(client.ensure_open().is_err());

    let _conns = accept_task.await.expect("accept task");
}

#[tokio::test]
async fn checked_out_sender_drop_recycles_only_after_success() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback listener");
    let addr = listener.local_addr().expect("local addr");
    let accept_task = tokio::spawn(async move {
        let mut conns = Vec::new();
        for _ in 0..2 {
            if let Ok((stream, _)) = listener.accept().await {
                conns.push(stream);
            }
        }
        conns
    });

    let client = CdnClient::new(12345, None, Some(Duration::from_secs(5)), None);
    let dc_id = 204;
    let pool_key: CdnSenderPoolKey = (dc_id, addr);
    let epoch = client.lock_senders().epoch;
    let auth = client
        .store_auth_key(dc_id, Zeroizing::new([7u8; 256]))
        .await;

    let recycled = dummy_sender(addr, 7).await;
    drop(CheckedOutSender {
        client: &client,
        pool_key,
        sender: Some(recycled),
        key_gen: auth.generation,
        pool_epoch: epoch,
        initialized: true,
        recycle: true,
    });
    assert_eq!(
        client.lock_senders().senders.get(&pool_key).map(Vec::len),
        Some(1)
    );

    let discarded = dummy_sender(addr, 7).await;
    drop(CheckedOutSender {
        client: &client,
        pool_key,
        sender: Some(discarded),
        key_gen: auth.generation,
        pool_epoch: epoch,
        initialized: true,
        recycle: false,
    });
    assert_eq!(
        client.lock_senders().senders.get(&pool_key).map(Vec::len),
        Some(1)
    );

    let _conns = accept_task.await.expect("accept task");
}

#[test]
fn verify_and_slice_chunk_rejects_missing_hash_coverage() {
    let prefix = vec![0xABu8; 1024];
    let prefix_hash: [u8; 32] = Sha256::digest(&prefix).into();

    // Scenario A: precise=true at non-4KiB offset 1024 aligns fetch_start down to 0.
    // A rogue CDN returning only [0..1024) matches the earlier hash and must NOT be
    // accepted as an unverified empty EOF.
    let hashes_a = vec![FileHashEntry {
        offset: 0,
        limit: 1024,
        hash: prefix_hash,
    }];
    let err_a = verify_and_slice_chunk(
        prefix,
        HashCoverage::Missing,
        (0, 2048),
        (1024, 2048),
        1024,
        &hashes_a,
    )
    .expect_err("Missing coverage must fail closed instead of returning empty EOF");
    assert!(matches!(
        err_a,
        ProtocolError::CdnHashMismatch {
            offset: 1024,
            limit: 1024
        }
    ));

    // Scenario B: gapped hashes where CDN returns only the covered prefix must fail closed.
    let block = vec![0xCDu8; 131_072];
    let block_hash: [u8; 32] = Sha256::digest(&block).into();
    let hashes_b = vec![
        FileHashEntry {
            offset: 0,
            limit: 131_072,
            hash: block_hash,
        },
        FileHashEntry {
            offset: 262_144,
            limit: 131_072,
            hash: block_hash,
        },
    ];
    let err_b = verify_and_slice_chunk(
        block.clone(),
        HashCoverage::Missing,
        (0, 524_288),
        (0, 524_288),
        524_288,
        &hashes_b,
    )
    .expect_err("Missing coverage across hash gap must fail closed on short read");
    assert!(matches!(
        err_b,
        ProtocolError::CdnHashMismatch {
            offset: 0,
            limit: 524_288
        }
    ));
    assert!(matches!(
        err_b,
        ProtocolError::CdnHashMismatch {
            offset: 0,
            limit: 524_288
        }
    ));
}

#[test]
fn verify_and_slice_chunk_accepts_verified_partial_eof() {
    let block = vec![0xCDu8; 131_072];
    let block_hash: [u8; 32] = Sha256::digest(&block).into();
    let hashes = vec![FileHashEntry {
        offset: 0,
        limit: 131_072,
        hash: block_hash,
    }];
    let chunk = verify_and_slice_chunk(
        block.clone(),
        HashCoverage::Partial {
            fetch_start: 0,
            covered_until: 131_072,
        },
        (0, 131_072),
        (0, 524_288),
        524_288,
        &hashes,
    )
    .expect("authoritative final hash block is a legitimate short EOF chunk");
    assert_eq!(chunk.offset, 0);
    assert_eq!(chunk.bytes, block);
}
