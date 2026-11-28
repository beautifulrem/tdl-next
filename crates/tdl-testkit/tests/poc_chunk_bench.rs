use std::sync::Arc;
use std::time::Instant;

use grammers_mtproto::MAX_REQUEST_SIZE;
use grammers_tl_types::{self as tl, Serializable};
use sha2::{Digest as _, Sha256};
use tdl_protocol::{
    BackendConfig, GrammersBackend, MAX_DOWNLOAD_CHUNK_SIZE, MediaLanePurpose, MediaPool,
};
use tdl_testkit::MockTelegramCluster;
use tokio::task::JoinSet;

/// Measures `grammers-mtproto 0.12.0` 1 MiB framing overflow (`MAX_REQUEST_SIZE` vs
/// serialized `upload.File` + `rpc_result`) and multi-lane pipelined `512 KiB` throughput
/// over real loopback TCP sockets.
#[tokio::test]
async fn poc_chunk_512kib_vs_1mib_framing_and_throughput() {
    // 1. Measure exact serialized size of a 1 MiB `upload.getFile` response vs unpatched MAX_REQUEST_SIZE.
    let one_mib = 1_048_576usize;
    let file_tl = tl::enums::upload::File::File(tl::types::upload::File {
        r#type: tl::enums::storage::FileType::FilePartial,
        mtime: 1_700_000_000,
        bytes: vec![0u8; one_mib],
    })
    .to_bytes();
    // rpc_result#f35c6d01 (4B) + req_msg_id (8B) + result
    let rpc_result_len = 12 + file_tl.len();
    let overflow = rpc_result_len as isize - MAX_REQUEST_SIZE as isize;
    println!(
        "1 MiB framing check: MAX_REQUEST_SIZE={MAX_REQUEST_SIZE} B, upload.file={file_tl_len} B, rpc_result={rpc_result_len} B, overflow=+{overflow} B",
        file_tl_len = file_tl.len()
    );
    assert!(
        rpc_result_len > MAX_REQUEST_SIZE,
        "1 MiB response must exceed grammers-mtproto MAX_REQUEST_SIZE"
    );

    // 2. Measure 512 KiB multi-lane loopback TCP download throughput across 1, 2, 4, and 8 lanes.
    let file_size = 16 * 1024 * 1024usize; // 16 MiB = 32 x 512 KiB chunks
    let cluster = MockTelegramCluster::start().await;
    let payload = MockTelegramCluster::deterministic_bytes(file_size, 0x5c);
    let expected_hash = Sha256::digest(&payload);
    let loc = cluster.seed_file(99_001, payload).await;

    for lanes in [1usize, 2, 4, 8] {
        let session = cluster.build_client_session();
        let backend = Arc::new(
            GrammersBackend::connect(
                session,
                BackendConfig {
                    max_lanes_per_dc: lanes,
                    ..BackendConfig::default()
                },
            )
            .await
            .expect("connect"),
        );

        let chunk_count = file_size / (MAX_DOWNLOAD_CHUNK_SIZE as usize);
        let start = Instant::now();
        let mut set = JoinSet::new();
        for idx in 0..chunk_count {
            let b = Arc::clone(&backend);
            let l = loc.clone();
            set.spawn(async move {
                let lease = b
                    .acquire_lane(1, MediaLanePurpose::Download)
                    .await
                    .expect("acquire lane");
                let offset = (idx * MAX_DOWNLOAD_CHUNK_SIZE as usize) as u64;
                let chunk = b
                    .get_file_chunk(
                        &lease,
                        &l,
                        offset,
                        MAX_DOWNLOAD_CHUNK_SIZE,
                        false,
                        false,
                        None,
                    )
                    .await
                    .expect("chunk");
                (offset as usize, chunk.bytes)
            });
        }

        let mut assembled = vec![0u8; file_size];
        while let Some(res) = set.join_next().await {
            let (off, bytes) = res.expect("join");
            assembled[off..off + bytes.len()].copy_from_slice(&bytes);
        }
        let elapsed = start.elapsed();
        assert_eq!(Sha256::digest(&assembled), expected_hash);

        let mib_per_sec = (file_size as f64 / 1_048_576.0) / elapsed.as_secs_f64();
        let metrics = backend.pool_metrics().await;
        println!(
            "512 KiB x {chunk_count} chunks | lanes={lanes} (active={}) | elapsed={:.2} ms | throughput={mib_per_sec:.2} MiB/s",
            metrics.total_lanes,
            elapsed.as_secs_f64() * 1000.0
        );
        backend.shutdown().await;
    }
}
