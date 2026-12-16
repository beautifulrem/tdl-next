mod dispatch;
use dispatch::dispatch_rpc;

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::time::{SystemTime, UNIX_EPOCH};

use grammers_crypto::AuthKey;
use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::crypto_server::{
    FullServerTransport, PlainDhState, decode_plain_packet, encode_plain_packet,
    next_server_msg_id, server_decrypt_v2, server_encrypt_v2,
};

use super::state::{DcMetricsInner, MockClusterShared, TcpMetricsSnapshot};

/// Handle to one mock DC listener inside [`super::MockTelegramCluster`].
#[derive(Debug)]
pub struct MockDcHandle {
    pub dc_id: i32,
    pub is_media_only: bool,
    pub is_cdn: bool,
    pub addr: SocketAddr,
    pub(super) metrics: Arc<DcMetricsInner>,
    reset_tx: mpsc::UnboundedSender<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl MockDcHandle {
    pub async fn metrics(&self) -> TcpMetricsSnapshot {
        self.metrics.snapshot().await
    }

    /// Aborts all active connections (and their in-flight RPC tasks) on this DC and waits for
    /// them to unwind before cluster state/metrics are reset.
    pub(super) async fn reset_connections(&self) {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.reset_tx.send(ack_tx).is_ok() {
            let _ = ack_rx.await;
        }
    }
}

impl Drop for MockDcHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct ActiveConnGuard(Arc<DcMetricsInner>);

impl ActiveConnGuard {
    fn new(metrics: Arc<DcMetricsInner>) -> Self {
        metrics.on_connect();
        Self(metrics)
    }
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.on_disconnect();
    }
}

pub(super) enum RpcDispatchOutcome {
    Reply(Vec<u8>),
    DropTcp,
}

type ConnectionWriterState = (FullServerTransport, OwnedWriteHalf, i64);

pub(super) fn spawn_dc(
    listener: TcpListener,
    dc_id: i32,
    is_media_only: bool,
    is_cdn: bool,
    shared: Arc<MockClusterShared>,
) -> MockDcHandle {
    let addr = listener.local_addr().expect("listener addr");
    let metrics = Arc::new(DcMetricsInner::new(is_media_only));
    let m_clone = Arc::clone(&metrics);
    let (reset_tx, mut reset_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
    let task = tokio::spawn(async move {
        let mut conns: JoinSet<()> = JoinSet::new();
        let (mut cancel_tx, mut cancel_rx) = watch::channel(false);
        loop {
            tokio::select! {
                biased;
                Some(ack) = reset_rx.recv() => {
                    let _ = cancel_tx.send(true);
                    while conns.join_next().await.is_some() {}
                    let (next_tx, next_rx) = watch::channel(false);
                    cancel_tx = next_tx;
                    cancel_rx = next_rx;
                    let _ = ack.send(());
                }
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
                accept_res = listener.accept() => {
                    let Ok((stream, _peer)) = accept_res else {
                        break;
                    };
                    while conns.try_join_next().is_some() {}
                    let s = Arc::clone(&shared);
                    let m = Arc::clone(&m_clone);
                    let mut conn_cancel = cancel_rx.clone();
                    conns.spawn(async move {
                        let _conn_guard = ActiveConnGuard::new(Arc::clone(&m));
                        let mut rpc_tasks: JoinSet<()> = JoinSet::new();
                        let res = tokio::select! {
                            biased;
                            _ = conn_cancel.wait_for(|&canceled| canceled) => Ok(()),
                            res = handle_dc_connection(
                                stream,
                                dc_id,
                                addr.port(),
                                is_media_only,
                                is_cdn,
                                s,
                                m,
                                &mut rpc_tasks,
                            ) => res,
                        };
                        rpc_tasks.shutdown().await;
                        if let Err(err) = res {
                            eprintln!(
                                "mock DC {dc_id} (media={is_media_only}, cdn={is_cdn}) error: {err}"
                            );
                        }
                    });
                }
            }
        }
    });

    MockDcHandle {
        dc_id,
        is_media_only,
        is_cdn,
        addr,
        metrics,
        reset_tx,
        task,
    }
}

async fn write_encrypted_frame(
    writer_state: &Mutex<ConnectionWriterState>,
    auth_key: &AuthKey,
    salt: i64,
    session_id: i64,
    payload: &[u8],
) -> Result<(), String> {
    let mut w = writer_state.lock().await;
    let (ref mut send_t, ref mut wr, ref mut last_msg_id) = *w;
    let srv_id = next_server_msg_id(last_msg_id);
    let pkt = server_encrypt_v2(auth_key, salt, session_id, srv_id, 0, payload);
    send_t.write_frame(wr, &pkt).await
}

async fn handle_plain_dh(
    frame: &[u8],
    dc_id: i32,
    is_cdn: bool,
    dh_state: &mut PlainDhState,
    writer_state: &Mutex<ConnectionWriterState>,
    shared: &MockClusterShared,
) -> Result<(), String> {
    let (_msg_id, body) = decode_plain_packet(frame)?;
    let rsa_key = if is_cdn {
        &shared.cdn_rsa_key
    } else {
        &shared.dc_rsa_key
    };
    let (resp, maybe_key) = dh_state.handle_plain_rpc(&body, rsa_key)?;
    if let Some(auth_key) = maybe_key {
        let kid_val = i64::from_le_bytes(auth_key.key_id());
        if is_cdn {
            shared
                .cdn_session_keys
                .write()
                .await
                .insert(kid_val, auth_key);
        } else {
            shared
                .dynamic_dc_auth_keys
                .write()
                .await
                .insert((dc_id, kid_val), auth_key);
        }
    }
    let mut w = writer_state.lock().await;
    let (ref mut send_t, ref mut wr, ref mut last_msg_id) = *w;
    let srv_id = next_server_msg_id(last_msg_id);
    let out = encode_plain_packet(srv_id, &resp);
    send_t.write_frame(wr, &out).await
}

async fn resolve_auth_key(
    dc_id: i32,
    is_cdn: bool,
    key_id_i64: i64,
    shared: &MockClusterShared,
) -> Option<AuthKey> {
    if is_cdn {
        let evict_404 = {
            let mut faults = shared.faults.inner.lock().await;
            std::mem::replace(&mut faults.evict_cdn_auth_key_once, false)
        };
        if evict_404 {
            shared.cdn_session_keys.write().await.clear();
            return None;
        }
        return shared
            .cdn_session_keys
            .read()
            .await
            .get(&key_id_i64)
            .cloned();
    }
    if let Some(k) = shared
        .dynamic_dc_auth_keys
        .read()
        .await
        .get(&(dc_id, key_id_i64))
        .cloned()
    {
        return Some(k);
    }
    if let Some(k) = shared
        .global_auth_keys
        .read()
        .await
        .get(&key_id_i64)
        .cloned()
    {
        return Some(k);
    }
    shared
        .dc_auth_keys
        .get(&dc_id)
        .filter(|ak| i64::from_le_bytes(ak.key_id()) == key_id_i64)
        .cloned()
}

#[expect(
    clippy::too_many_arguments,
    reason = "connection handler borrows per-connection rpc_tasks JoinSet so reset/disconnect awaits inner RPC shutdown"
)]
async fn handle_dc_connection(
    stream: TcpStream,
    dc_id: i32,
    port: u16,
    is_media_only: bool,
    is_cdn: bool,
    shared: Arc<MockClusterShared>,
    metrics: Arc<DcMetricsInner>,
    rpc_tasks: &mut JoinSet<()>,
) -> Result<(), String> {
    let (mut reader, writer) = stream.into_split();
    let mut recv_transport = FullServerTransport::default();
    let writer_state: Arc<Mutex<ConnectionWriterState>> =
        Arc::new(Mutex::new((FullServerTransport::default(), writer, 0i64)));
    let mut dh_state = PlainDhState::default();
    let conn_layer = Arc::new(AtomicI32::new(0));

    loop {
        let Some(frame) = recv_transport.read_frame(&mut reader).await? else {
            break;
        };
        if frame.len() < 8 {
            return Err("frame too short".into());
        }
        let key_id_i64 = i64::from_le_bytes(frame[0..8].try_into().map_err(|_| "key_id")?);

        if key_id_i64 == 0 {
            handle_plain_dh(&frame, dc_id, is_cdn, &mut dh_state, &writer_state, &shared).await?;
            continue;
        }

        let Some(auth_key) = resolve_auth_key(dc_id, is_cdn, key_id_i64, &shared).await else {
            let mut w = writer_state.lock().await;
            w.1.write_all(&(-404i32).to_le_bytes())
                .await
                .map_err(|e| format!("write -404 status failed: {e}"))?;
            w.1.flush()
                .await
                .map_err(|e| format!("flush -404 status failed: {e}"))?;
            continue;
        };

        let msgs = server_decrypt_v2(&frame, &auth_key)?;
        for msg in msgs {
            metrics
                .distinct_session_ids
                .lock()
                .await
                .insert(msg.session_id);

            let mut cur = Cursor::from_slice(&msg.body);
            let Ok(cid) = u32::deserialize(&mut cur) else {
                continue;
            };

            match cid {
                tl::types::MsgsAck::CONSTRUCTOR_ID => continue,
                tl::functions::GetFutureSalts::CONSTRUCTOR_ID => {
                    let req = tl::functions::GetFutureSalts::deserialize(&mut cur)
                        .map_err(|e| e.to_string())?;
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs() as i32;
                    let salts = tl::enums::FutureSalts::Salts(tl::types::FutureSalts {
                        req_msg_id: msg.msg_id,
                        now,
                        salts: tl::RawVec(
                            (0..req.num.clamp(1, 4))
                                .map(|_| tl::types::FutureSalt {
                                    valid_since: now - 60,
                                    valid_until: now + 3600,
                                    salt: msg.salt,
                                })
                                .collect(),
                        ),
                    })
                    .to_bytes();
                    write_encrypted_frame(
                        &writer_state,
                        &auth_key,
                        msg.salt,
                        msg.session_id,
                        &salts,
                    )
                    .await?;
                    continue;
                }
                tl::functions::Ping::CONSTRUCTOR_ID
                | tl::functions::PingDelayDisconnect::CONSTRUCTOR_ID => {
                    let ping_id = if cid == tl::functions::Ping::CONSTRUCTOR_ID {
                        tl::functions::Ping::deserialize(&mut cur)
                            .map_err(|e| e.to_string())?
                            .ping_id
                    } else {
                        tl::functions::PingDelayDisconnect::deserialize(&mut cur)
                            .map_err(|e| e.to_string())?
                            .ping_id
                    };
                    let pong = tl::enums::Pong::Pong(tl::types::Pong {
                        msg_id: msg.msg_id,
                        ping_id,
                    })
                    .to_bytes();
                    write_encrypted_frame(
                        &writer_state,
                        &auth_key,
                        msg.salt,
                        msg.session_id,
                        &pong,
                    )
                    .await?;
                    continue;
                }
                _ => {}
            }

            while rpc_tasks.try_join_next().is_some() {}
            let s = Arc::clone(&shared);
            let m = Arc::clone(&metrics);
            let ws = Arc::clone(&writer_state);
            let ak = auth_key.clone();
            let cl = Arc::clone(&conn_layer);
            rpc_tasks.spawn(async move {
                match dispatch_rpc(
                    dc_id,
                    port,
                    is_media_only,
                    key_id_i64,
                    msg.session_id,
                    msg.msg_id,
                    &msg.body,
                    &cl,
                    &s,
                    &m,
                )
                .await
                {
                    RpcDispatchOutcome::Reply(rpc_bytes) => {
                        let _ =
                            write_encrypted_frame(&ws, &ak, msg.salt, msg.session_id, &rpc_bytes)
                                .await;
                    }
                    RpcDispatchOutcome::DropTcp => {
                        let mut w = ws.lock().await;
                        let _ = w.1.shutdown().await;
                    }
                }
            });
        }
    }
    Ok(())
}
