use std::borrow::Cow;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use grammers_crypto::AuthKey;
use grammers_tl_types::{self as tl, Cursor, Deserializable, Identifiable, Serializable};
use tokio::io::AsyncWriteExt;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::crypto_server::{
    FullServerTransport, PlainDhState, decode_plain_packet, encode_plain_packet, encode_rpc_error,
    encode_rpc_result, next_server_msg_id, server_decrypt_v2, server_encrypt_v2,
};

use super::faults::{GenericFaultAction, GenericFaultRule};
use super::rpc_auth::try_dispatch_auth;
use super::rpc_dialogs::{participant_bucket_for_filter, try_dispatch_dialogs};
use super::rpc_media::try_dispatch_media;
use super::rpc_send::try_dispatch_send;
use super::state::{
    DcMetricsInner, MockAuditEntry, MockClusterShared, MockRequestRecord, TcpMetricsSnapshot,
};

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

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
async fn dispatch_rpc(
    dc_id: i32,
    port: u16,
    is_media_only: bool,
    auth_key_id: i64,
    session_id: i64,
    req_msg_id: i64,
    raw_body: &[u8],
    conn_layer: &AtomicI32,
    shared: &Arc<MockClusterShared>,
    metrics: &Arc<DcMetricsInner>,
) -> RpcDispatchOutcome {
    let unwrapped = unwrap_wrappers(raw_body);
    if let Some(layer) = unwrapped.layer {
        conn_layer.store(layer, Ordering::Relaxed);
    }
    let effective_layer = unwrapped
        .layer
        .unwrap_or_else(|| conn_layer.load(Ordering::Relaxed));
    let mut cur = Cursor::from_slice(&unwrapped.body);
    let Ok(cid) = u32::deserialize(&mut cur) else {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "BAD_REQUEST"));
    };

    let rpc_name = rpc_name_for_constructor(cid);
    let takeout_id = unwrapped.takeout_id;

    {
        let mut audit = shared.audit_log.lock().await;
        let seq = shared.audit_seq.fetch_add(1, Ordering::Relaxed);
        audit.push(MockAuditEntry {
            seq,
            dc_id,
            port,
            is_media_only,
            auth_key_id,
            session_id,
            rpc_name: rpc_name.to_string(),
            takeout_id,
            layer: effective_layer,
            without_updates: unwrapped.without_updates,
        });
    }

    metrics.request_log.lock().await.push(MockRequestRecord {
        constructor_id: cid,
        takeout_id,
    });

    if let Some(tid) = takeout_id
        && !shared.active_takeouts.read().await.contains_key(&tid)
    {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "TAKEOUT_INVALID"));
    }

    let participant_bucket: Option<&'static str> =
        if cid == tl::functions::channels::GetParticipants::CONSTRUCTOR_ID {
            let mut peek_cur = Cursor::from_slice(&unwrapped.body[4..]);
            tl::functions::channels::GetParticipants::deserialize(&mut peek_cur)
                .ok()
                .map(|req| participant_bucket_for_filter(&req.filter))
        } else {
            None
        };

    let req_file_id: Option<i64> = if cid == tl::functions::upload::GetFile::CONSTRUCTOR_ID {
        let mut peek_cur = Cursor::from_slice(&unwrapped.body[4..]);
        tl::functions::upload::GetFile::deserialize(&mut peek_cur)
            .ok()
            .and_then(|req| match req.location {
                tl::enums::InputFileLocation::InputDocumentFileLocation(d) => Some(d.id),
                tl::enums::InputFileLocation::InputPhotoFileLocation(p) => Some(p.id),
                tl::enums::InputFileLocation::InputPeerPhotoFileLocation(pp) => Some(pp.photo_id),
                _ => None,
            })
    } else {
        None
    };

    if let Some(rule) = shared
        .faults
        .match_generic(rpc_name.as_ref(), dc_id, req_file_id, participant_bucket)
        .await
        && let Some(outcome) =
            apply_generic_fault_rule(rule, cid, req_msg_id, req_file_id, shared).await
    {
        return outcome;
    }

    if let Some(msg) = shared.faults.pop_constructor_flood_wait(cid).await {
        return RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 420, &msg));
    }

    if let Some(out) = try_dispatch_auth(
        cid,
        &mut cur,
        dc_id,
        auth_key_id,
        req_msg_id,
        takeout_id,
        shared,
    )
    .await
    {
        return out;
    }
    if let Some(out) = try_dispatch_dialogs(cid, &mut cur, auth_key_id, req_msg_id, shared).await {
        return out;
    }
    if let Some(out) = try_dispatch_send(cid, &mut cur, req_msg_id, shared).await {
        return out;
    }
    if let Some(out) = try_dispatch_media(cid, &mut cur, dc_id, req_msg_id, shared, metrics).await {
        return out;
    }

    RpcDispatchOutcome::Reply(encode_rpc_error(req_msg_id, 400, "UNSUPPORTED_MOCK_RPC"))
}

async fn apply_generic_fault_rule(
    rule: GenericFaultRule,
    cid: u32,
    req_msg_id: i64,
    req_file_id: Option<i64>,
    shared: &Arc<MockClusterShared>,
) -> Option<RpcDispatchOutcome> {
    match rule.action {
        GenericFaultAction::Pass => None,
        GenericFaultAction::TcpReset => Some(RpcDispatchOutcome::DropTcp),
        GenericFaultAction::Stall => {
            if rule.stall_ms > 0 {
                tokio::time::sleep(Duration::from_millis(rule.stall_ms)).await;
            }
            None
        }
        GenericFaultAction::RpcError => {
            if rule.message == "FILE_REFERENCE_EXPIRED" {
                let mut meta_map = shared.per_file_meta.write().await;
                if let Some(fid) = rule.file_id.or(req_file_id) {
                    if let Some(meta) = meta_map.get_mut(&fid) {
                        meta.ref_expired = true;
                        meta.rejected_expired_once = true;
                    }
                } else {
                    for meta in meta_map.values_mut() {
                        meta.ref_expired = true;
                        meta.rejected_expired_once = true;
                    }
                }
            } else if let Some(target_dc) = rule
                .message
                .strip_prefix("FILE_MIGRATE_")
                .and_then(|s| s.parse::<i32>().ok())
                && let Some(fid) = rule.file_id.or(req_file_id)
            {
                if let Some(meta) = shared.per_file_meta.write().await.get_mut(&fid) {
                    meta.dc_id = Some(target_dc);
                }
                let mut faults = shared.faults.inner.lock().await;
                if faults.migrate_file_to_dc.contains_key(&fid) {
                    faults.migrate_file_to_dc.insert(fid, target_dc);
                }
            }
            Some(RpcDispatchOutcome::Reply(encode_rpc_error(
                req_msg_id,
                rule.code,
                &rule.message,
            )))
        }
        GenericFaultAction::CdnReuploadNeeded => {
            if cid == tl::functions::upload::GetCdnFile::CONSTRUCTOR_ID {
                let res = tl::enums::upload::CdnFile::ReuploadNeeded(
                    tl::types::upload::CdnFileReuploadNeeded {
                        request_token: b"reup_req_tok".to_vec(),
                    },
                );
                Some(RpcDispatchOutcome::Reply(encode_rpc_result(
                    req_msg_id,
                    &res.to_bytes(),
                )))
            } else {
                None
            }
        }
    }
}

struct UnwrappedRpc {
    body: Vec<u8>,
    takeout_id: Option<i64>,
    layer: Option<i32>,
    without_updates: bool,
}

fn unwrap_wrappers(body: &[u8]) -> UnwrappedRpc {
    const MAX_WRAPPER_DEPTH: usize = 32;
    const MAX_UNPACKED_SIZE: u64 = 32 * 1024 * 1024;
    let mut current = body.to_vec();
    let mut takeout_id = None;
    let mut layer = None;
    let mut without_updates = false;

    for _ in 0..MAX_WRAPPER_DEPTH {
        if current.len() < 4 {
            break;
        }
        let cid = u32::from_le_bytes([current[0], current[1], current[2], current[3]]);
        let mut cur = Cursor::from_slice(&current[4..]);
        match cid {
            tl::functions::InvokeWithLayer::<Vec<u8>>::CONSTRUCTOR_ID => {
                if let Ok(l) = i32::deserialize(&mut cur) {
                    layer = Some(l);
                    current = current[4 + cur.pos()..].to_vec();
                    continue;
                }
                break;
            }
            tl::functions::InitConnection::<Vec<u8>>::CONSTRUCTOR_ID => {
                if let Some(rest) = skip_init_connection_fields(&current[4..]) {
                    current = rest;
                    continue;
                }
                break;
            }
            tl::functions::InvokeWithTakeout::<Vec<u8>>::CONSTRUCTOR_ID => {
                if let Ok(tid) = i64::deserialize(&mut cur) {
                    takeout_id = Some(tid);
                    current = current[4 + cur.pos()..].to_vec();
                    continue;
                }
                break;
            }
            tl::functions::InvokeWithoutUpdates::<Vec<u8>>::CONSTRUCTOR_ID => {
                without_updates = true;
                current = current[4..].to_vec();
                continue;
            }
            tl::functions::InvokeAfterMsg::<Vec<u8>>::CONSTRUCTOR_ID => {
                if i64::deserialize(&mut cur).is_ok() {
                    current = current[4 + cur.pos()..].to_vec();
                    continue;
                }
                break;
            }
            tl::functions::InvokeAfterMsgs::<Vec<u8>>::CONSTRUCTOR_ID => {
                if Vec::<i64>::deserialize(&mut cur).is_ok() {
                    current = current[4 + cur.pos()..].to_vec();
                    continue;
                }
                break;
            }
            0x3072_cfa1 => {
                if let Ok(packed) = Vec::<u8>::deserialize(&mut cur) {
                    let dec = GzDecoder::new(packed.as_slice());
                    let mut unpacked = Vec::new();
                    if dec
                        .take(MAX_UNPACKED_SIZE + 1)
                        .read_to_end(&mut unpacked)
                        .is_ok()
                        && (unpacked.len() as u64) <= MAX_UNPACKED_SIZE
                    {
                        current = unpacked;
                        continue;
                    }
                }
                break;
            }
            _ => break,
        }
    }

    UnwrappedRpc {
        body: current,
        takeout_id,
        layer,
        without_updates,
    }
}

fn skip_init_connection_fields(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut cur = Cursor::from_slice(bytes);
    let flags = u32::deserialize(&mut cur).ok()?;
    let _api_id = i32::deserialize(&mut cur).ok()?;
    let _device_model = String::deserialize(&mut cur).ok()?;
    let _system_version = String::deserialize(&mut cur).ok()?;
    let _app_version = String::deserialize(&mut cur).ok()?;
    let _system_lang_code = String::deserialize(&mut cur).ok()?;
    let _lang_pack = String::deserialize(&mut cur).ok()?;
    let _lang_code = String::deserialize(&mut cur).ok()?;
    if flags & 1 != 0 {
        let _proxy = tl::enums::InputClientProxy::deserialize(&mut cur).ok()?;
    }
    if flags & 2 != 0 {
        let _params = tl::enums::Jsonvalue::deserialize(&mut cur).ok()?;
    }
    Some(bytes[cur.pos()..].to_vec())
}

fn rpc_name_for_constructor(cid: u32) -> Cow<'static, str> {
    match cid {
        tl::functions::help::GetConfig::CONSTRUCTOR_ID => Cow::Borrowed("help.getConfig"),
        tl::functions::help::GetCdnConfig::CONSTRUCTOR_ID => Cow::Borrowed("help.getCdnConfig"),
        tl::functions::help::GetAppConfig::CONSTRUCTOR_ID => Cow::Borrowed("help.getAppConfig"),
        tl::functions::auth::LogOut::CONSTRUCTOR_ID => Cow::Borrowed("auth.logOut"),
        tl::functions::auth::SendCode::CONSTRUCTOR_ID => Cow::Borrowed("auth.sendCode"),
        tl::functions::auth::SignIn::CONSTRUCTOR_ID => Cow::Borrowed("auth.signIn"),
        tl::functions::account::GetPassword::CONSTRUCTOR_ID => Cow::Borrowed("account.getPassword"),
        tl::functions::auth::CheckPassword::CONSTRUCTOR_ID => Cow::Borrowed("auth.checkPassword"),
        tl::functions::auth::ExportLoginToken::CONSTRUCTOR_ID => {
            Cow::Borrowed("auth.exportLoginToken")
        }
        tl::functions::auth::ImportLoginToken::CONSTRUCTOR_ID => {
            Cow::Borrowed("auth.importLoginToken")
        }
        tl::functions::auth::ExportAuthorization::CONSTRUCTOR_ID => {
            Cow::Borrowed("auth.exportAuthorization")
        }
        tl::functions::auth::ImportAuthorization::CONSTRUCTOR_ID => {
            Cow::Borrowed("auth.importAuthorization")
        }
        tl::functions::account::InitTakeoutSession::CONSTRUCTOR_ID => {
            Cow::Borrowed("account.initTakeoutSession")
        }
        tl::functions::account::FinishTakeoutSession::CONSTRUCTOR_ID => {
            Cow::Borrowed("account.finishTakeoutSession")
        }
        tl::functions::contacts::ResolveUsername::CONSTRUCTOR_ID => {
            Cow::Borrowed("contacts.resolveUsername")
        }
        tl::functions::contacts::GetBlocked::CONSTRUCTOR_ID => Cow::Borrowed("contacts.getBlocked"),
        tl::functions::messages::GetDialogs::CONSTRUCTOR_ID => Cow::Borrowed("messages.getDialogs"),
        tl::functions::messages::GetForumTopics::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.getForumTopics")
        }
        tl::functions::messages::GetForumTopicsById::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.getForumTopicsByID")
        }
        tl::functions::channels::GetFullChannel::CONSTRUCTOR_ID => {
            Cow::Borrowed("channels.getFullChannel")
        }
        tl::functions::messages::GetFullChat::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.getFullChat")
        }
        tl::functions::channels::GetParticipants::CONSTRUCTOR_ID => {
            Cow::Borrowed("channels.getParticipants")
        }
        tl::functions::users::GetUsers::CONSTRUCTOR_ID => Cow::Borrowed("users.getUsers"),
        tl::functions::messages::GetChats::CONSTRUCTOR_ID => Cow::Borrowed("messages.getChats"),
        tl::functions::channels::GetChannels::CONSTRUCTOR_ID => {
            Cow::Borrowed("channels.getChannels")
        }
        tl::functions::messages::GetMessages::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.getMessages")
        }
        tl::functions::channels::GetMessages::CONSTRUCTOR_ID => {
            Cow::Borrowed("channels.getMessages")
        }
        tl::functions::messages::GetHistory::CONSTRUCTOR_ID => Cow::Borrowed("messages.getHistory"),
        tl::functions::messages::GetReplies::CONSTRUCTOR_ID => Cow::Borrowed("messages.getReplies"),
        tl::functions::messages::SendMessage::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.sendMessage")
        }
        tl::functions::messages::SendMedia::CONSTRUCTOR_ID => Cow::Borrowed("messages.sendMedia"),
        tl::functions::messages::UploadMedia::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.uploadMedia")
        }
        tl::functions::messages::SendMultiMedia::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.sendMultiMedia")
        }
        tl::functions::messages::ForwardMessages::CONSTRUCTOR_ID => {
            Cow::Borrowed("messages.forwardMessages")
        }
        tl::functions::upload::GetFile::CONSTRUCTOR_ID => Cow::Borrowed("upload.getFile"),
        tl::functions::upload::GetCdnFile::CONSTRUCTOR_ID => Cow::Borrowed("upload.getCdnFile"),
        tl::functions::upload::ReuploadCdnFile::CONSTRUCTOR_ID => {
            Cow::Borrowed("upload.reuploadCdnFile")
        }
        tl::functions::upload::GetCdnFileHashes::CONSTRUCTOR_ID => {
            Cow::Borrowed("upload.getCdnFileHashes")
        }
        tl::functions::upload::SaveFilePart::CONSTRUCTOR_ID => Cow::Borrowed("upload.saveFilePart"),
        tl::functions::upload::SaveBigFilePart::CONSTRUCTOR_ID => {
            Cow::Borrowed("upload.saveBigFilePart")
        }
        _ => Cow::Owned(format!("unknown_0x{cid:08x}")),
    }
}
