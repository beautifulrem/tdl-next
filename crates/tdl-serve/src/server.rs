use std::convert::Infallible;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use http::{HeaderMap, Method, Request, Response, StatusCode, header};
use hyper::body::{Body as _, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use sha2::{Digest as _, Sha256};
use tdl_engine::{
    CancelToken, EngineHandle, ServeAllowlist, ServeMediaEntry, ServeSession, TakeoutLease,
};
use tdl_protocol::{FileLocation, PeerIdKind, TakeoutSessionId, encode_hex_lower};
use tdl_storage::ServeAuthToken;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::auth::{authorize_request, resolve_serve_token, token_digest};
use crate::cache::{ReaderRegistry, ServerChunkCache};
use crate::config::{ServeAuthMode, ServeConfig};
use crate::error::ServeError;
use crate::headers::{content_disposition_attachment, escape_html, sanitize_content_type};
use crate::idle_io::{ActiveRequestGuard, ConnActivity, IdleTimeoutStream};
use crate::range::{ByteRange, RangeOutcome, parse_range_header};
use crate::stream::{ServeBody, StreamHold, spawn_range_stream};

mod responses;

use responses::{
    apply_common_media_headers, format_last_modified, if_range_matches, insert_base_headers,
    parse_media_route, plain_error_response, precondition_response, unauthorized_response,
    unsatisfiable_response,
};

/// Running HTTP range server handle returned by [`start_serve`] / [`start_serve_session`].
///
/// Dropping it without [`ServeHandle::shutdown`] closes the stop channel, so the server
/// stops accepting, and leaves any takeout lease to its own drop-time cleanup.
pub struct ServeHandle {
    local_addr: SocketAddr,
    token: ServeAuthToken,
    session: Arc<ServeSession>,
    stop_tx: watch::Sender<bool>,
    accept_task: JoinHandle<()>,
    request_cancel: CancelToken,
    in_flight_sem: Arc<Semaphore>,
    max_in_flight: usize,
    shutdown_grace_timeout: std::time::Duration,
    takeout_lease: Option<TakeoutLease>,
}

impl std::fmt::Debug for ServeHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeHandle")
            .field("local_addr", &self.local_addr)
            .field("token", &self.token)
            .finish()
    }
}

impl ServeHandle {
    /// Returns the actual bound socket address (with resolved ephemeral port if `port == 0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Returns the `http://<ip>:<port>` base URL of the bound server.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.local_addr)
    }

    /// Returns the mandatory bearer authentication token.
    pub fn token(&self) -> &ServeAuthToken {
        &self.token
    }

    /// Returns the strict `(dialog_id, message_id)` allowlist enforced by this server.
    pub fn allowlist(&self) -> &ServeAllowlist {
        &self.session.allowlist
    }

    /// Gracefully stops accepting connections, drains in-flight requests up to
    /// `shutdown_grace_timeout`, cancels any remaining work, and finishes any active `TakeoutLease`.
    pub async fn shutdown(self) -> Result<(), ServeError> {
        let _ = self.stop_tx.send(true);
        let _ = self.accept_task.await;
        self.request_cancel.cancel();

        // Wait briefly for detached range-stream producer tasks holding `in_flight_sem`
        // permits to exit before finishing any active takeout session.
        if let Ok(all_permits) = u32::try_from(self.max_in_flight) {
            let _ = tokio::time::timeout(
                self.shutdown_grace_timeout,
                self.in_flight_sem.acquire_many(all_permits),
            )
            .await;
        }

        if let Some(lease) = self.takeout_lease {
            lease.finish(true).await?;
        }
        Ok(())
    }
}

/// Starts the authenticated HTTP byte-range server for `allowlist`.
pub async fn start_serve(
    engine: EngineHandle,
    allowlist: ServeAllowlist,
    config: ServeConfig,
) -> Result<ServeHandle, ServeError> {
    let session = ServeSession::from_allowlist(&engine, allowlist).await?;
    start_serve_session(engine, session, config).await
}

/// Starts the authenticated HTTP byte-range server for a [`ServeSession`], retaining any active
/// [`TakeoutLease`] for `upload.getFile` calls and finishing it cleanly on [`ServeHandle::shutdown`].
/// Pass the engine that prepared the session or a clone of that handle.
pub async fn start_serve_session(
    engine: EngineHandle,
    mut session: ServeSession,
    config: ServeConfig,
) -> Result<ServeHandle, ServeError> {
    if !session.belongs_to(&engine) {
        return Err(ServeError::InvalidConfig(
            "serve session belongs to a different engine".into(),
        ));
    }
    if matches!(config.auth_mode, ServeAuthMode::StoreOrGenerate)
        && config.namespace != engine.config().app.namespace
    {
        return Err(ServeError::InvalidConfig(
            "stored token namespace must match the serving account".into(),
        ));
    }
    let takeout_lease = session.takeout_lease.take();
    let shutdown = engine.cancel_token();
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Err(tdl_engine::EngineError::Canceled.into()),
        result = start_serve_internal(engine, Arc::new(session), takeout_lease, config, shutdown.clone()) => result,
    }
}

pub(crate) struct ServerState {
    pub(crate) engine: EngineHandle,
    session: Arc<ServeSession>,
    pub(crate) token_digest: [u8; 32],
    pub(crate) boundary_key: [u8; 32],
    pub(crate) boundary_seq: AtomicU64,
    pub(crate) config: ServeConfig,
    pub(crate) cache: ServerChunkCache,
    pub(crate) readers: ReaderRegistry,
    pub(crate) in_flight_sem: Arc<Semaphore>,
    pub(crate) request_cancel: CancelToken,
    pub(crate) takeout_id: Option<TakeoutSessionId>,
}

impl ServerState {
    fn next_multipart_boundary(&self) -> String {
        let seq = self.boundary_seq.fetch_add(1, Ordering::Relaxed);
        let mut hasher = Sha256::new();
        hasher.update(self.boundary_key);
        hasher.update(seq.to_le_bytes());
        let digest = hasher.finalize();
        encode_hex_lower(&digest[..16])
    }
}

async fn start_serve_internal(
    engine: EngineHandle,
    session: Arc<ServeSession>,
    takeout_lease: Option<TakeoutLease>,
    config: ServeConfig,
    request_cancel: CancelToken,
) -> Result<ServeHandle, ServeError> {
    config.validate()?;
    let (secrets, _cancel_wait) = engine.secrets().scoped_lock_wait();
    let ns = config.namespace.clone();
    let auth_mode = config.auth_mode;
    let token = tokio::task::spawn_blocking(move || resolve_serve_token(&secrets, &ns, &auth_mode))
        .await
        .map_err(|e| {
            ServeError::from(std::io::Error::other(format!(
                "serve token task panicked: {e}"
            )))
        })??;

    let listener = TcpListener::bind(config.bind_addr)
        .await
        .map_err(|source| ServeError::Bind {
            addr: config.bind_addr,
            source,
        })?;
    let local_addr = listener.local_addr()?;

    let takeout_id = takeout_lease.as_ref().map(TakeoutLease::id);
    if request_cancel.is_cancelled() {
        return Err(tdl_engine::EngineError::Canceled.into());
    }
    let expected_token_digest = token_digest(&token);
    let boundary_key: [u8; 32] = {
        let mut hasher = Sha256::new();
        hasher.update(expected_token_digest);
        if let Ok(salt) = ServeAuthToken::generate() {
            hasher.update(salt.as_str().as_bytes());
        }
        hasher.finalize().into()
    };
    let in_flight_sem = Arc::new(Semaphore::new(config.limits.max_in_flight_requests));
    let state = Arc::new(ServerState {
        engine,
        session: Arc::clone(&session),
        token_digest: expected_token_digest,
        boundary_key,
        boundary_seq: AtomicU64::new(1),
        cache: ServerChunkCache::new(config.limits.max_cache_bytes),
        readers: ReaderRegistry::default(),
        in_flight_sem: Arc::clone(&in_flight_sem),
        config: config.clone(),
        request_cancel: request_cancel.clone(),
        takeout_id,
    });

    let (stop_tx, stop_rx) = watch::channel(false);
    let accept_task = tokio::spawn(accept_loop(
        listener,
        Arc::clone(&state),
        stop_rx,
        request_cancel.clone(),
    ));

    Ok(ServeHandle {
        local_addr,
        token,
        session,
        stop_tx,
        accept_task,
        request_cancel,
        in_flight_sem,
        max_in_flight: config.limits.max_in_flight_requests,
        shutdown_grace_timeout: config.timeouts.shutdown_grace_timeout,
        takeout_lease,
    })
}

async fn accept_loop(
    listener: TcpListener,
    state: Arc<ServerState>,
    mut stop_rx: watch::Receiver<bool>,
    request_cancel: CancelToken,
) {
    let conn_sem = Arc::new(Semaphore::new(
        state.config.limits.max_concurrent_connections,
    ));
    let mut conn_tasks: JoinSet<()> = JoinSet::new();

    loop {
        while conn_tasks.try_join_next().is_some() {}
        if *stop_rx.borrow() || request_cancel.is_cancelled() {
            break;
        }

        let permit = tokio::select! {
            _ = stop_rx.wait_for(|&stopped| stopped) => break,
            () = request_cancel.cancelled() => break,
            res = Arc::clone(&conn_sem).acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => break,
            }
        };

        let accept_res = tokio::select! {
            _ = stop_rx.wait_for(|&stopped| stopped) => break,
            () = request_cancel.cancelled() => break,
            res = listener.accept() => res,
        };

        let (stream, _peer_addr) = match accept_res {
            Ok(pair) => pair,
            Err(err) => {
                tracing::debug!(error = %err, "tdl-serve accept error");
                drop(permit);
                if !matches!(
                    err.kind(),
                    std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::Interrupted
                ) {
                    tokio::select! {
                        _ = stop_rx.wait_for(|&stopped| stopped) => break,
                        () = request_cancel.cancelled() => break,
                        () = tokio::time::sleep(std::time::Duration::from_millis(50)) => {}
                    }
                }
                continue;
            }
        };

        spawn_connection(
            &mut conn_tasks,
            stream,
            permit,
            &state,
            stop_rx.clone(),
            request_cancel.clone(),
        );
    }

    drop(listener);
    let drain = async { while conn_tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(state.config.timeouts.shutdown_grace_timeout, drain)
        .await
        .is_err()
    {
        tracing::debug!("tdl-serve shutdown grace timeout elapsed; canceling remaining streams");
        request_cancel.cancel();
        conn_tasks.abort_all();
        while conn_tasks.join_next().await.is_some() {}
    }
}

fn spawn_connection(
    conn_tasks: &mut JoinSet<()>,
    stream: TcpStream,
    permit: OwnedSemaphorePermit,
    state: &Arc<ServerState>,
    mut conn_stop: watch::Receiver<bool>,
    conn_cancel: CancelToken,
) {
    let activity = ConnActivity::new();
    let idle_stream = IdleTimeoutStream::new(
        stream,
        state.config.timeouts.header_read_timeout,
        state.config.timeouts.idle_connection_timeout,
        Arc::clone(&activity),
    );
    let io = TokioIo::new(idle_stream);
    let svc_state = Arc::clone(state);
    let svc_activity = Arc::clone(&activity);
    let service = service_fn(move |req: Request<Incoming>| {
        let st = Arc::clone(&svc_state);
        // Mark the request active synchronously as soon as hyper parses the head so any
        // immediate mid-message `poll_read` sees `active_requests > 0`.
        let request_guard = svc_activity.begin_request();
        async move { Ok::<_, Infallible>(handle_request(req, st, request_guard).await) }
    });

    // Disable hyper's built-in header_read_timeout because hyper arms it on keep-alive
    // `State::idle()` before the next request starts, which would kill idle sockets before
    // `idle_connection_timeout`. `IdleTimeoutStream` enforces both timeouts separately.
    let conn = http1::Builder::new()
        .header_read_timeout(None)
        .max_header_size(state.config.limits.max_header_bytes)
        .max_buf_size(state.config.limits.max_header_bytes.max(8192))
        .serve_connection(io, service);

    conn_tasks.spawn(async move {
        let _permit = permit;
        tokio::pin!(conn);
        tokio::select! {
            res = &mut conn => {
                if let Err(err) = res {
                    tracing::debug!(error = %err, "tdl-serve connection closed");
                }
            }
            _ = async {
                tokio::select! {
                    _ = conn_stop.wait_for(|&stopped| stopped) => {}
                    () = conn_cancel.cancelled() => {}
                }
            } => {
                conn.as_mut().graceful_shutdown();
                if let Err(err) = conn.await {
                    tracing::debug!(error = %err, "tdl-serve connection closed during shutdown");
                }
            }
        }
    });
}

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<ServerState>,
    request_guard: ActiveRequestGuard,
) -> Response<ServeBody> {
    // `tdl-serve` only serves GET/HEAD and never consumes request bodies; close connections
    // carrying unconsumed body bytes (RFC 9112 §9.6) so they never re-enter keep-alive idle.
    let close_connection = !req.body().is_end_stream();
    let mut resp = handle_request_inner(req, state, request_guard).await;
    if close_connection {
        resp.headers_mut()
            .insert(header::CONNECTION, http::HeaderValue::from_static("close"));
    }
    resp
}

async fn handle_request_inner(
    req: Request<Incoming>,
    state: Arc<ServerState>,
    request_guard: ActiveRequestGuard,
) -> Response<ServeBody> {
    // Mandatory bearer auth BEFORE method/route/allowlist evaluation.
    if !authorize_request(req.headers(), &state.token_digest) {
        return unauthorized_response();
    }

    let method = req.method().clone();
    if method != Method::GET && method != Method::HEAD {
        let mut resp = plain_error_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n");
        resp.headers_mut()
            .insert(header::ALLOW, http::HeaderValue::from_static("GET, HEAD"));
        return resp;
    }

    let in_flight = tokio::select! {
        res = Arc::clone(&state.in_flight_sem).acquire_owned() => match res {
            Ok(p) => p,
            Err(_) => return plain_error_response(StatusCode::SERVICE_UNAVAILABLE, "server shutting down\n"),
        },
        () = state.request_cancel.cancelled() => {
            return plain_error_response(StatusCode::SERVICE_UNAVAILABLE, "server shutting down\n");
        }
    };

    let is_head = method == Method::HEAD;
    let path = req.uri().path();
    if path == "/" {
        return precondition_response(req.headers(), None, None)
            .unwrap_or_else(|| handle_index(&state.session.allowlist, is_head));
    }

    let Some((dialog_id, message_id)) = parse_media_route(path) else {
        return plain_error_response(StatusCode::NOT_FOUND, "not found\n");
    };

    let Some(entry) = state.session.allowlist.get(dialog_id, message_id) else {
        return plain_error_response(StatusCode::FORBIDDEN, "forbidden\n");
    };

    handle_media_request(
        req.headers(),
        entry,
        is_head,
        &state,
        in_flight,
        request_guard,
    )
}

fn handle_index(allowlist: &ServeAllowlist, is_head: bool) -> Response<ServeBody> {
    let entries = allowlist.list();
    let mut html = String::from(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>TDLN Serve</title></head><body><h1>Allowed Media</h1><ul>",
    );
    for entry in entries {
        let escaped_name = escape_html(&entry.file_name);
        let _ = write!(
            html,
            "<li><a href=\"/{}/{}\">{}/{}</a> &mdash; {} ({} bytes)</li>",
            entry.dialog_id,
            entry.message_id,
            entry.dialog_id,
            entry.message_id,
            escaped_name,
            entry.total_size
        );
    }
    html.push_str("</ul></body></html>");

    let bytes = Bytes::from(html);
    let len = bytes.len();
    let body = if is_head {
        ServeBody::Empty
    } else {
        ServeBody::full(bytes)
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    insert_base_headers(resp.headers_mut());
    resp.headers_mut()
        .insert(header::CONTENT_LENGTH, http::HeaderValue::from(len));
    resp
}

struct MediaResponsePlan {
    status: StatusCode,
    content_type: http::HeaderValue,
    content_length: u64,
    content_range: Option<http::HeaderValue>,
    stream_spec: Option<(MultipartParts, Bytes)>,
}

fn plan_media_response(
    state: &ServerState,
    effective_range: Option<&str>,
    content_type: http::HeaderValue,
    total_size: u64,
) -> Option<MediaResponsePlan> {
    Some(
        match parse_range_header(
            effective_range,
            total_size,
            state.config.limits.max_ranges_per_request,
        ) {
            RangeOutcome::Unsatisfiable => return None,
            // The whole file is the range 0..=total-1; an empty file has none to stream.
            RangeOutcome::Full => MediaResponsePlan {
                status: StatusCode::OK,
                content_type,
                content_length: total_size,
                content_range: None,
                stream_spec: total_size.checked_sub(1).map(|end_inclusive| {
                    (
                        vec![(
                            Bytes::new(),
                            ByteRange {
                                start: 0,
                                end_inclusive,
                            },
                        )],
                        Bytes::new(),
                    )
                }),
            },
            RangeOutcome::Single(range) => MediaResponsePlan {
                status: StatusCode::PARTIAL_CONTENT,
                content_type,
                content_length: range.len(),
                content_range: http::HeaderValue::from_str(&format!(
                    "bytes {}-{}/{total_size}",
                    range.start, range.end_inclusive
                ))
                .ok(),
                stream_spec: Some((vec![(Bytes::new(), range)], Bytes::new())),
            },
            RangeOutcome::Multiple(ranges) => {
                let (multipart_ct, total_body_len, parts, epilogue) =
                    build_multipart_spec(state, &content_type, total_size, ranges)?;
                MediaResponsePlan {
                    status: StatusCode::PARTIAL_CONTENT,
                    content_type: multipart_ct,
                    content_length: total_body_len,
                    content_range: None,
                    stream_spec: Some((parts, epilogue)),
                }
            }
        },
    )
}

fn media_etag(entry: &ServeMediaEntry) -> String {
    let mut h = Sha256::new();
    h.update(entry.dialog_id.to_le_bytes());
    h.update(entry.message_id.to_le_bytes());
    h.update(entry.total_size.to_le_bytes());
    // Identify the payload, not a temporary file reference or its hosting DC.
    match &entry.media.location {
        FileLocation::Document { id, thumb_size, .. } => {
            h.update([0]);
            h.update(id.to_le_bytes());
            h.update(thumb_size.as_deref().unwrap_or_default().as_bytes());
        }
        FileLocation::Photo { id, thumb_size, .. } => {
            h.update([1]);
            h.update(id.to_le_bytes());
            h.update(thumb_size.as_bytes());
        }
        FileLocation::PeerPhoto {
            peer,
            photo_id,
            big,
            ..
        } => {
            let kind = match peer.kind {
                PeerIdKind::User => 0,
                PeerIdKind::Chat => 1,
                PeerIdKind::Channel => 2,
            };
            h.update([2, kind, u8::from(*big)]);
            h.update(peer.id.to_le_bytes());
            h.update(photo_id.to_le_bytes());
        }
    }
    format!("\"tdln-{}\"", encode_hex_lower(&h.finalize()))
}

fn handle_media_request(
    headers: &HeaderMap,
    entry: ServeMediaEntry,
    is_head: bool,
    state: &Arc<ServerState>,
    in_flight: OwnedSemaphorePermit,
    request_guard: ActiveRequestGuard,
) -> Response<ServeBody> {
    let total_size = entry.total_size;
    let etag = media_etag(&entry);
    let last_modified = entry.mtime.and_then(format_last_modified);
    if let Some(resp) = precondition_response(headers, Some(&etag), last_modified.as_deref()) {
        return resp;
    }
    let content_type = sanitize_content_type(&entry.mime_type);
    let content_disposition = content_disposition_attachment(&entry.file_name);

    // RFC 9110 section 14.2 defines Range for GET only.
    let effective_range = if is_head {
        None
    } else {
        match select_effective_range(headers, &etag) {
            Ok(range) => range,
            Err(()) => return unsatisfiable_response(total_size),
        }
    };
    let Some(plan) = plan_media_response(state, effective_range, content_type, total_size) else {
        return unsatisfiable_response(total_size);
    };

    let mut resp = match plan.stream_spec {
        Some((parts, epilogue)) if !is_head => {
            let reader = state
                .readers
                .get_or_open(&entry, &state.engine, state.takeout_id);
            let hold = StreamHold::new(in_flight, Arc::new(request_guard));
            Response::new(spawn_range_stream(parts, epilogue, reader, state, hold))
        }
        _ => Response::new(ServeBody::Empty),
    };
    *resp.status_mut() = plan.status;
    apply_common_media_headers(
        resp.headers_mut(),
        &plan.content_type,
        &content_disposition,
        &etag,
        last_modified.as_deref(),
        plan.content_length,
    );
    if let Some(cr) = plan.content_range {
        resp.headers_mut().insert(header::CONTENT_RANGE, cr);
    }
    resp
}

fn select_effective_range<'a>(headers: &'a HeaderMap, etag: &str) -> Result<Option<&'a str>, ()> {
    let mut conditions = headers.get_all(header::IF_RANGE).iter();
    if let Some(condition) = conditions.next()
        && (conditions.next().is_some() || !if_range_matches(condition, etag))
    {
        return Ok(None);
    }
    let mut range_headers = headers.get_all(header::RANGE).iter();
    match (range_headers.next(), range_headers.next()) {
        (None, _) => Ok(None),
        (Some(_), Some(_)) => Err(()),
        (Some(v), None) => v.to_str().map(Some).map_err(|_| ()),
    }
}

type MultipartParts = Vec<(Bytes, ByteRange)>;

fn build_multipart_spec(
    state: &ServerState,
    content_type: &http::HeaderValue,
    total_size: u64,
    ranges: Vec<ByteRange>,
) -> Option<(http::HeaderValue, u64, MultipartParts, Bytes)> {
    let boundary = state.next_multipart_boundary();
    let part_ct = content_type.to_str().unwrap_or("application/octet-stream");
    let mut parts = Vec::with_capacity(ranges.len());
    let mut total_body_len = 0u64;
    for (idx, range) in ranges.into_iter().enumerate() {
        let lead = if idx == 0 { "" } else { "\r\n" };
        let prefix = format!(
            "{lead}--{boundary}\r\nContent-Type: {part_ct}\r\nContent-Range: bytes {}-{}/{total_size}\r\n\r\n",
            range.start, range.end_inclusive
        );
        total_body_len = total_body_len
            .checked_add(prefix.len() as u64)?
            .checked_add(range.len())?;
        parts.push((Bytes::from(prefix), range));
    }
    let epilogue = Bytes::from(format!("\r\n--{boundary}--\r\n"));
    total_body_len = total_body_len.checked_add(epilogue.len() as u64)?;
    let multipart_ct =
        http::HeaderValue::from_str(&format!("multipart/byteranges; boundary={boundary}"))
            .unwrap_or_else(|_| http::HeaderValue::from_static("multipart/byteranges"));
    Some((multipart_ct, total_body_len, parts, epilogue))
}
