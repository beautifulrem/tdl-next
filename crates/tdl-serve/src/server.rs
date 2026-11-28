use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, UNIX_EPOCH};

use bytes::Bytes;
use futures_util::Stream;
use http::{HeaderMap, Method, Request, Response, StatusCode, header};
use http_body::Frame;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt as _, Empty, Full, StreamBody};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use tdl_engine::{
    CancelToken, EngineError, EngineHandle, ServeAllowlist, ServeMediaEntry, ServeSession,
    TakeoutLease,
};
use tdl_protocol::TakeoutSessionId;
use tdl_storage::ServeAuthToken;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, Sleep};

use crate::auth::{authorize_request, resolve_serve_token, unauthorized_response};
use crate::cache::{ReaderRegistry, ServerChunkCache};
use crate::config::ServeConfig;
use crate::error::ServeError;
use crate::headers::{content_disposition_attachment, escape_html, sanitize_content_type};
use crate::range::{ByteRange, RangeOutcome, parse_range_header};

const BLOCK_SIZE: u64 = 524_288; // 512 KiB aligned with ServeMediaRangeReader

pub(crate) type ServeBody = BoxBody<Bytes, ServeError>;

static BOUNDARY_SEQ: AtomicU64 = AtomicU64::new(1);

/// Running HTTP range server handle returned by [`start_serve`] / [`start_serve_session`].
#[derive(Clone)]
pub struct ServeHandle {
    inner: Arc<ServeHandleInner>,
}

struct ServeHandleInner {
    local_addr: SocketAddr,
    token: ServeAuthToken,
    allowlist: ServeAllowlist,
    stop_tx: Mutex<Option<watch::Sender<bool>>>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
    request_cancel: CancelToken,
    takeout_lease: Mutex<Option<TakeoutLease>>,
}

impl std::fmt::Debug for ServeHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeHandle")
            .field("local_addr", &self.inner.local_addr)
            .field("token", &self.inner.token)
            .finish()
    }
}

impl ServeHandle {
    /// Returns the actual bound socket address (with resolved ephemeral port if `port == 0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.inner.local_addr
    }

    /// Returns the `http://<ip>:<port>` base URL of the bound server.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.inner.local_addr)
    }

    /// Returns the mandatory bearer authentication token.
    pub fn token(&self) -> &ServeAuthToken {
        &self.inner.token
    }

    /// Returns the strict `(dialog_id, message_id)` allowlist enforced by this server.
    pub fn allowlist(&self) -> &ServeAllowlist {
        &self.inner.allowlist
    }

    /// Gracefully stops accepting connections, drains in-flight requests up to
    /// `shutdown_grace_timeout`, cancels any remaining work, and finishes any active `TakeoutLease`.
    pub async fn shutdown(self) -> Result<(), ServeError> {
        if let Some(tx) = self.inner.stop_tx.lock().await.take() {
            let _ = tx.send(true);
        }
        if let Some(handle) = self.inner.accept_task.lock().await.take() {
            let _ = handle.await;
        }
        self.inner.request_cancel.cancel();

        if let Some(lease) = self.inner.takeout_lease.lock().await.take() {
            lease.finish(true).await?;
        }
        Ok(())
    }
}

/// Entrypoint builder for the authenticated HTTP byte-range server.
#[derive(Debug, Clone, Copy, Default)]
pub struct ServeServer;

impl ServeServer {
    /// Binds the TCP listener, starts serving `allowlist`, and returns a [`ServeHandle`].
    pub async fn start(
        engine: EngineHandle,
        allowlist: ServeAllowlist,
        config: ServeConfig,
    ) -> Result<ServeHandle, ServeError> {
        start_serve(engine, allowlist, config).await
    }

    /// Binds the TCP listener, starts serving a [`ServeSession`] (retaining its [`TakeoutLease`]),
    /// and returns a [`ServeHandle`].
    pub async fn start_session(
        engine: EngineHandle,
        session: ServeSession,
        config: ServeConfig,
    ) -> Result<ServeHandle, ServeError> {
        start_serve_session(engine, session, config).await
    }
}

/// Starts the authenticated HTTP byte-range server for `allowlist`.
pub async fn start_serve(
    engine: EngineHandle,
    allowlist: ServeAllowlist,
    config: ServeConfig,
) -> Result<ServeHandle, ServeError> {
    start_serve_internal(engine, allowlist, None, config).await
}

/// Starts the authenticated HTTP byte-range server for a [`ServeSession`], retaining any active
/// [`TakeoutLease`] for `upload.getFile` calls and finishing it cleanly on [`ServeHandle::shutdown`].
pub async fn start_serve_session(
    engine: EngineHandle,
    session: ServeSession,
    config: ServeConfig,
) -> Result<ServeHandle, ServeError> {
    start_serve_internal(engine, session.allowlist, session.takeout_lease, config).await
}

struct ServerState {
    engine: EngineHandle,
    allowlist: ServeAllowlist,
    token: ServeAuthToken,
    config: ServeConfig,
    cache: ServerChunkCache,
    readers: ReaderRegistry,
    in_flight_sem: Arc<Semaphore>,
    request_cancel: CancelToken,
    takeout_id: Option<TakeoutSessionId>,
}

async fn start_serve_internal(
    engine: EngineHandle,
    allowlist: ServeAllowlist,
    takeout_lease: Option<TakeoutLease>,
    config: ServeConfig,
) -> Result<ServeHandle, ServeError> {
    config.validate()?;
    let token = resolve_serve_token(engine.secrets(), &config.namespace, &config.auth_mode)?;

    let listener = TcpListener::bind(config.bind_addr)
        .await
        .map_err(|source| ServeError::Bind {
            addr: config.bind_addr,
            source,
        })?;
    let local_addr = listener.local_addr()?;

    let takeout_id = takeout_lease.as_ref().map(TakeoutLease::id);
    let request_cancel = engine.cancel_token();
    let state = Arc::new(ServerState {
        engine,
        allowlist: allowlist.clone(),
        token: token.clone(),
        cache: ServerChunkCache::new(config.limits.max_cache_bytes),
        readers: ReaderRegistry::new(),
        in_flight_sem: Arc::new(Semaphore::new(config.limits.max_in_flight_requests)),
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
        inner: Arc::new(ServeHandleInner {
            local_addr,
            token,
            allowlist,
            stop_tx: Mutex::new(Some(stop_tx)),
            accept_task: Mutex::new(Some(accept_task)),
            request_cancel,
            takeout_lease: Mutex::new(takeout_lease),
        }),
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
            _ = stop_rx.changed() => break,
            () = request_cancel.cancelled() => break,
            res = Arc::clone(&conn_sem).acquire_owned() => match res {
                Ok(p) => p,
                Err(_) => break,
            }
        };

        let accept_res = tokio::select! {
            _ = stop_rx.changed() => break,
            () = request_cancel.cancelled() => break,
            res = listener.accept() => res,
        };

        let (stream, _peer_addr) = match accept_res {
            Ok(pair) => pair,
            Err(err) => {
                tracing::debug!(error = %err, "tdl-serve accept error");
                drop(permit);
                continue;
            }
        };

        let activity = ConnActivity::new();
        let idle_stream = IdleTimeoutStream::new(
            stream,
            state.config.timeouts.idle_connection_timeout,
            Arc::clone(&activity),
        );
        let io = TokioIo::new(idle_stream);
        let svc_state = Arc::clone(&state);
        let svc_activity = Arc::clone(&activity);
        let service = service_fn(move |req: Request<Incoming>| {
            let st = Arc::clone(&svc_state);
            let act = Arc::clone(&svc_activity);
            async move { Ok::<_, Infallible>(handle_request(req, st, act).await) }
        });

        let conn = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(state.config.timeouts.header_read_timeout)
            .max_buf_size(state.config.limits.max_header_bytes.max(8192))
            .serve_connection(io, service);

        let mut conn_stop = stop_rx.clone();
        conn_tasks.spawn(async move {
            let _permit = permit;
            tokio::pin!(conn);
            tokio::select! {
                res = &mut conn => {
                    if let Err(err) = res {
                        tracing::debug!(error = %err, "tdl-serve connection closed");
                    }
                }
                _ = conn_stop.changed() => {
                    conn.as_mut().graceful_shutdown();
                    if let Err(err) = conn.await {
                        tracing::debug!(error = %err, "tdl-serve connection closed during shutdown");
                    }
                }
            }
        });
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

async fn handle_request(
    req: Request<Incoming>,
    state: Arc<ServerState>,
    activity: Arc<ConnActivity>,
) -> Response<ServeBody> {
    let request_guard = activity.begin_request();

    if exceeded_header_budget(&req, state.config.limits.max_header_bytes) {
        return plain_error_response(
            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
            "request headers too large\n",
        );
    }

    // Mandatory bearer auth BEFORE method/route/allowlist evaluation.
    if !authorize_request(req.headers(), &state.token) {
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
        return handle_index(&state.allowlist, is_head).await;
    }

    let Some((dialog_id, message_id)) = parse_media_route(path) else {
        return plain_error_response(StatusCode::NOT_FOUND, "not found\n");
    };

    let Some(entry) = state.allowlist.get(dialog_id, message_id).await else {
        return plain_error_response(StatusCode::FORBIDDEN, "forbidden\n");
    };

    handle_media_request(
        req.headers(),
        entry,
        is_head,
        state,
        in_flight,
        request_guard,
    )
    .await
}

async fn handle_index(allowlist: &ServeAllowlist, is_head: bool) -> Response<ServeBody> {
    let entries = allowlist.list().await;
    let mut html = String::from(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>TDL Serve</title></head><body><h1>Allowed Media</h1><ul>",
    );
    for entry in entries {
        let escaped_name = escape_html(&entry.file_name);
        html.push_str(&format!(
            "<li><a href=\"/{}/{}\">{}/{}</a> &mdash; {} ({} bytes)</li>",
            entry.dialog_id,
            entry.message_id,
            entry.dialog_id,
            entry.message_id,
            escaped_name,
            entry.total_size
        ));
    }
    html.push_str("</ul></body></html>");

    let bytes = Bytes::from(html);
    let len = bytes.len();
    let body = if is_head {
        empty_body()
    } else {
        Full::new(bytes).map_err(|never| match never {}).boxed()
    };
    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/html; charset=utf-8"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        http::HeaderValue::from_static("private, no-store"),
    );
    if let Ok(val) = http::HeaderValue::from_str(&len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, val);
    }
    resp
}

async fn handle_media_request(
    headers: &HeaderMap,
    entry: ServeMediaEntry,
    is_head: bool,
    state: Arc<ServerState>,
    in_flight: OwnedSemaphorePermit,
    request_guard: ActiveRequestGuard,
) -> Response<ServeBody> {
    let total_size = entry.total_size;
    let etag = format!(
        "\"tdl-{}-{}-{}-{}\"",
        entry.dialog_id,
        entry.message_id,
        total_size,
        entry.mtime.unwrap_or(0)
    );
    let last_modified = entry
        .mtime
        .filter(|&m| m >= 0)
        .map(|m| httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(m as u64)));
    let content_type = sanitize_content_type(&entry.mime_type);
    let content_disposition = content_disposition_attachment(&entry.file_name);

    let range_header_val = match headers.get(header::RANGE) {
        Some(v) => match v.to_str() {
            Ok(s) => Some(s),
            Err(_) => {
                return unsatisfiable_response(total_size);
            }
        },
        None => None,
    };

    let effective_range = match (range_header_val, headers.get(header::IF_RANGE)) {
        (Some(r), Some(if_range)) => {
            if if_range_matches(if_range, &etag, last_modified.as_deref()) {
                Some(r)
            } else {
                None
            }
        }
        (other, _) => other,
    };

    match parse_range_header(
        effective_range,
        total_size,
        state.config.limits.max_ranges_per_request,
    ) {
        RangeOutcome::Unsatisfiable { total_size } => unsatisfiable_response(total_size),
        RangeOutcome::Full { total_size } => {
            let mut resp = if is_head || total_size == 0 {
                Response::new(empty_body())
            } else {
                let reader = state
                    .readers
                    .get_or_open(&entry, &state.engine, state.takeout_id)
                    .await;
                let range = ByteRange {
                    start: 0,
                    end_inclusive: total_size - 1,
                };
                let hold = StreamHold {
                    _in_flight: in_flight,
                    activity: Arc::new(request_guard),
                };
                Response::new(spawn_single_range_stream(
                    entry.dialog_id,
                    entry.message_id,
                    total_size,
                    range,
                    reader,
                    Arc::clone(&state),
                    hold,
                ))
            };
            *resp.status_mut() = StatusCode::OK;
            apply_common_media_headers(
                resp.headers_mut(),
                &content_type,
                &content_disposition,
                &etag,
                last_modified.as_deref(),
                total_size,
            );
            resp
        }
        RangeOutcome::Single { range, total_size } => {
            let content_len = range.len();
            let mut resp = if is_head {
                Response::new(empty_body())
            } else {
                let reader = state
                    .readers
                    .get_or_open(&entry, &state.engine, state.takeout_id)
                    .await;
                let hold = StreamHold {
                    _in_flight: in_flight,
                    activity: Arc::new(request_guard),
                };
                Response::new(spawn_single_range_stream(
                    entry.dialog_id,
                    entry.message_id,
                    total_size,
                    range,
                    reader,
                    Arc::clone(&state),
                    hold,
                ))
            };
            *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
            apply_common_media_headers(
                resp.headers_mut(),
                &content_type,
                &content_disposition,
                &etag,
                last_modified.as_deref(),
                content_len,
            );
            if let Ok(cr) = http::HeaderValue::from_str(&format!(
                "bytes {}-{}/{total_size}",
                range.start, range.end_inclusive
            )) {
                resp.headers_mut().insert(header::CONTENT_RANGE, cr);
            }
            resp
        }
        RangeOutcome::Multiple { ranges, total_size } => {
            let seq = BOUNDARY_SEQ.fetch_add(1, Ordering::Relaxed);
            let boundary = format!("tdlserve_boundary_{seq:016x}");
            let part_ct = content_type.to_str().unwrap_or("application/octet-stream");

            let mut part_headers = Vec::with_capacity(ranges.len());
            let mut total_body_len = 0u64;
            for (idx, range) in ranges.iter().enumerate() {
                let prefix = if idx == 0 {
                    format!(
                        "--{boundary}\r\nContent-Type: {part_ct}\r\nContent-Range: bytes {}-{}/{total_size}\r\n\r\n",
                        range.start, range.end_inclusive
                    )
                } else {
                    format!(
                        "\r\n--{boundary}\r\nContent-Type: {part_ct}\r\nContent-Range: bytes {}-{}/{total_size}\r\n\r\n",
                        range.start, range.end_inclusive
                    )
                };
                total_body_len = total_body_len
                    .saturating_add(prefix.len() as u64)
                    .saturating_add(range.len());
                part_headers.push(Bytes::from(prefix));
            }
            let epilogue = Bytes::from(format!("\r\n--{boundary}--\r\n"));
            total_body_len = total_body_len.saturating_add(epilogue.len() as u64);

            let multipart_ct =
                http::HeaderValue::from_str(&format!("multipart/byteranges; boundary={boundary}"))
                    .unwrap_or_else(|_| http::HeaderValue::from_static("multipart/byteranges"));

            let mut resp = if is_head {
                Response::new(empty_body())
            } else {
                let reader = state
                    .readers
                    .get_or_open(&entry, &state.engine, state.takeout_id)
                    .await;
                let hold = StreamHold {
                    _in_flight: in_flight,
                    activity: Arc::new(request_guard),
                };
                Response::new(spawn_multi_range_stream(
                    entry.dialog_id,
                    entry.message_id,
                    total_size,
                    ranges,
                    part_headers,
                    epilogue,
                    reader,
                    Arc::clone(&state),
                    hold,
                ))
            };
            *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
            apply_common_media_headers(
                resp.headers_mut(),
                &multipart_ct,
                &content_disposition,
                &etag,
                last_modified.as_deref(),
                total_body_len,
            );
            resp
        }
    }
}

struct StreamHold {
    _in_flight: OwnedSemaphorePermit,
    activity: Arc<ActiveRequestGuard>,
}

fn spawn_single_range_stream(
    dialog_id: i64,
    message_id: i32,
    total_size: u64,
    range: ByteRange,
    reader: Arc<tdl_engine::ServeMediaRangeReader>,
    state: Arc<ServerState>,
    hold: StreamHold,
) -> ServeBody {
    let activity = Arc::clone(&hold.activity);
    let (tx, rx) = mpsc::channel(state.config.limits.stream_channel_chunks);
    let stream_cancel = state.request_cancel.child_token();
    let body_cancel = stream_cancel.clone();

    tokio::spawn(async move {
        let _hold = hold;
        if let Err(err) = stream_range_slice(
            dialog_id,
            message_id,
            total_size,
            range,
            &reader,
            &state,
            &tx,
            &stream_cancel,
        )
        .await
        {
            let _ = tx.send(Err(err)).await;
        }
    });

    StreamBody::new(ChannelBodyStream {
        rx,
        stream_cancel: body_cancel,
        _activity: activity,
    })
    .boxed()
}

#[allow(clippy::too_many_arguments)]
fn spawn_multi_range_stream(
    dialog_id: i64,
    message_id: i32,
    total_size: u64,
    ranges: Vec<ByteRange>,
    part_headers: Vec<Bytes>,
    epilogue: Bytes,
    reader: Arc<tdl_engine::ServeMediaRangeReader>,
    state: Arc<ServerState>,
    hold: StreamHold,
) -> ServeBody {
    let activity = Arc::clone(&hold.activity);
    let (tx, rx) = mpsc::channel(state.config.limits.stream_channel_chunks);
    let stream_cancel = state.request_cancel.child_token();
    let body_cancel = stream_cancel.clone();

    tokio::spawn(async move {
        let _hold = hold;
        for (hdr, range) in part_headers.into_iter().zip(ranges) {
            if !send_frame(&tx, hdr, &stream_cancel).await {
                return;
            }
            if let Err(err) = stream_range_slice(
                dialog_id,
                message_id,
                total_size,
                range,
                &reader,
                &state,
                &tx,
                &stream_cancel,
            )
            .await
            {
                let _ = tx.send(Err(err)).await;
                return;
            }
        }
        let _ = send_frame(&tx, epilogue, &stream_cancel).await;
    });

    StreamBody::new(ChannelBodyStream {
        rx,
        stream_cancel: body_cancel,
        _activity: activity,
    })
    .boxed()
}

#[allow(clippy::too_many_arguments)]
async fn stream_range_slice(
    dialog_id: i64,
    message_id: i32,
    total_size: u64,
    range: ByteRange,
    reader: &tdl_engine::ServeMediaRangeReader,
    state: &ServerState,
    tx: &mpsc::Sender<Result<Frame<Bytes>, ServeError>>,
    stream_cancel: &CancelToken,
) -> Result<(), ServeError> {
    let target_end = range.end_inclusive + 1;
    let mut cursor = range.start;
    let chunk_limit = state.config.limits.stream_chunk_bytes.max(1024);
    let fetch_timeout = state.config.timeouts.chunk_fetch_timeout;

    while cursor < target_end {
        if stream_cancel.is_cancelled() || tx.is_closed() {
            stream_cancel.cancel();
            return Ok(());
        }

        let block_start = (cursor / BLOCK_SIZE) * BLOCK_SIZE;
        let block_end = block_start.saturating_add(BLOCK_SIZE).min(total_size);
        let expected_block_len = (block_end - block_start) as usize;

        let block_bytes = match state.cache.get(dialog_id, message_id, block_start).await {
            Some(cached) if cached.len() == expected_block_len => cached,
            _ => {
                let fetch_fut = tokio::time::timeout(
                    fetch_timeout,
                    reader.read_range(block_start, expected_block_len, stream_cancel),
                );
                let fetched = tokio::select! {
                    () = tx.closed() => {
                        stream_cancel.cancel();
                        return Ok(());
                    }
                    res = fetch_fut => match res {
                        Ok(Ok(bytes)) => bytes,
                        Ok(Err(err)) => return Err(ServeError::Engine(err)),
                        Err(_) => return Err(ServeError::Http(format!(
                            "chunk fetch timed out after {fetch_timeout:?} at offset {block_start}"
                        ))),
                    }
                };
                if fetched.len() != expected_block_len {
                    return Err(ServeError::Engine(EngineError::Integrity(format!(
                        "short upstream read at offset {block_start}: expected {expected_block_len} bytes, got {}",
                        fetched.len()
                    ))));
                }
                state
                    .cache
                    .insert(dialog_id, message_id, block_start, fetched.clone())
                    .await;
                fetched
            }
        };

        let rel_start = (cursor - block_start) as usize;
        let remain_in_block = block_bytes.len().saturating_sub(rel_start);
        let remain_in_range = (target_end - cursor) as usize;
        let slice_len = remain_in_block.min(remain_in_range);
        if slice_len == 0 {
            return Err(ServeError::Engine(EngineError::Integrity(format!(
                "zero-progress stream slice at offset {cursor}"
            ))));
        }

        let mut local_off = rel_start;
        let local_end = rel_start + slice_len;
        while local_off < local_end {
            let piece_end = (local_off + chunk_limit).min(local_end);
            let piece = block_bytes.slice(local_off..piece_end);
            if !send_frame(tx, piece, stream_cancel).await {
                return Ok(());
            }
            local_off = piece_end;
        }

        cursor += slice_len as u64;
    }

    Ok(())
}

async fn send_frame(
    tx: &mpsc::Sender<Result<Frame<Bytes>, ServeError>>,
    data: Bytes,
    stream_cancel: &CancelToken,
) -> bool {
    tokio::select! {
        () = tx.closed() => {
            stream_cancel.cancel();
            false
        }
        res = tx.send(Ok(Frame::data(data))) => {
            if res.is_err() {
                stream_cancel.cancel();
                false
            } else {
                true
            }
        }
    }
}

fn apply_common_media_headers(
    headers: &mut HeaderMap,
    content_type: &http::HeaderValue,
    content_disposition: &http::HeaderValue,
    etag: &str,
    last_modified: Option<&str>,
    content_length: u64,
) {
    headers.insert(
        header::ACCEPT_RANGES,
        http::HeaderValue::from_static("bytes"),
    );
    headers.insert(header::CONTENT_TYPE, content_type.clone());
    headers.insert(header::CONTENT_DISPOSITION, content_disposition.clone());
    headers.insert(
        header::CACHE_CONTROL,
        http::HeaderValue::from_static("private, no-store"),
    );
    if let Ok(val) = http::HeaderValue::from_str(etag) {
        headers.insert(header::ETAG, val);
    }
    if let Some(lm) = last_modified
        && let Ok(val) = http::HeaderValue::from_str(lm)
    {
        headers.insert(header::LAST_MODIFIED, val);
    }
    if let Ok(val) = http::HeaderValue::from_str(&content_length.to_string()) {
        headers.insert(header::CONTENT_LENGTH, val);
    }
}

fn unsatisfiable_response(total_size: u64) -> Response<ServeBody> {
    let mut resp = Response::new(empty_body());
    *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
    resp.headers_mut().insert(
        header::ACCEPT_RANGES,
        http::HeaderValue::from_static("bytes"),
    );
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        http::HeaderValue::from_static("private, no-store"),
    );
    resp.headers_mut()
        .insert(header::CONTENT_LENGTH, http::HeaderValue::from_static("0"));
    if let Ok(val) = http::HeaderValue::from_str(&format!("bytes */{total_size}")) {
        resp.headers_mut().insert(header::CONTENT_RANGE, val);
    }
    resp
}

fn plain_error_response(status: StatusCode, msg: &'static str) -> Response<ServeBody> {
    let body = Full::new(Bytes::from_static(msg.as_bytes()))
        .map_err(|never| match never {})
        .boxed();
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        http::HeaderValue::from_static("private, no-store"),
    );
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        http::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

fn empty_body() -> ServeBody {
    Empty::<Bytes>::new()
        .map_err(|never| match never {})
        .boxed()
}

/// Parses a canonical `/{dialog_id}/{message_id}` media route, rejecting leading zeros,
/// `-0`, `+`, non-numeric segments, traversal tokens, or non-positive message IDs.
pub fn parse_media_route(path: &str) -> Option<(i64, i32)> {
    let trimmed = path.strip_prefix('/')?;
    if trimmed.contains("..") {
        return None;
    }
    let mut parts = trimmed.split('/');
    let peer_seg = parts.next()?;
    let msg_seg = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !is_canonical_signed_int(peer_seg) || !is_canonical_positive_int(msg_seg) {
        return None;
    }
    let dialog_id = peer_seg.parse::<i64>().ok()?;
    let message_id = msg_seg.parse::<i32>().ok()?;
    if message_id <= 0 {
        return None;
    }
    Some((dialog_id, message_id))
}

fn is_canonical_signed_int(s: &str) -> bool {
    if s == "0" {
        return true;
    }
    let digits = s.strip_prefix('-').unwrap_or(s);
    is_canonical_positive_int(digits)
}

fn is_canonical_positive_int(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && matches!(bytes[0], b'1'..=b'9')
        && bytes[1..].iter().all(u8::is_ascii_digit)
}

fn if_range_matches(if_range: &http::HeaderValue, etag: &str, last_modified: Option<&str>) -> bool {
    let Ok(raw) = if_range.to_str() else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.starts_with('"') {
        return trimmed == etag;
    }
    if trimmed.starts_with("W/") {
        return false;
    }
    if let Some(lm) = last_modified
        && let (Ok(req_dt), Ok(cur_dt)) = (
            httpdate::parse_http_date(trimmed),
            httpdate::parse_http_date(lm),
        )
    {
        return req_dt == cur_dt;
    }
    false
}

fn exceeded_header_budget(req: &Request<Incoming>, max_bytes: usize) -> bool {
    let mut total = req.method().as_str().len()
        + req.uri().path_and_query().map_or(0, |pq| pq.as_str().len())
        + 16;
    for (name, val) in req.headers() {
        total = total.saturating_add(name.as_str().len() + val.as_bytes().len() + 4);
        if total > max_bytes {
            return true;
        }
    }
    false
}

struct ConnActivity {
    active_requests: AtomicUsize,
    idle_epoch: AtomicU64,
    read_waker: std::sync::Mutex<Option<Waker>>,
}

impl ConnActivity {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            active_requests: AtomicUsize::new(0),
            idle_epoch: AtomicU64::new(0),
            read_waker: std::sync::Mutex::new(None),
        })
    }

    fn begin_request(self: &Arc<Self>) -> ActiveRequestGuard {
        self.active_requests.fetch_add(1, Ordering::AcqRel);
        ActiveRequestGuard {
            activity: Arc::clone(self),
        }
    }

    fn end_request(&self) {
        if self.active_requests.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.idle_epoch.fetch_add(1, Ordering::AcqRel);
            if let Ok(mut guard) = self.read_waker.lock()
                && let Some(waker) = guard.take()
            {
                waker.wake();
            }
        }
    }
}

struct ActiveRequestGuard {
    activity: Arc<ConnActivity>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.activity.end_request();
    }
}

struct ChannelBodyStream {
    rx: mpsc::Receiver<Result<Frame<Bytes>, ServeError>>,
    stream_cancel: CancelToken,
    _activity: Arc<ActiveRequestGuard>,
}

impl Drop for ChannelBodyStream {
    fn drop(&mut self) {
        self.stream_cancel.cancel();
    }
}

impl Stream for ChannelBodyStream {
    type Item = Result<Frame<Bytes>, ServeError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

struct IdleTimeoutStream<S> {
    inner: S,
    timeout: Duration,
    sleep: Pin<Box<Sleep>>,
    activity: Arc<ConnActivity>,
    observed_epoch: u64,
    was_active: bool,
}

impl<S> IdleTimeoutStream<S> {
    fn new(inner: S, timeout: Duration, activity: Arc<ConnActivity>) -> Self {
        Self {
            inner,
            timeout,
            sleep: Box::pin(tokio::time::sleep(timeout)),
            activity,
            observed_epoch: 0,
            was_active: false,
        }
    }

    fn reset_timer(&mut self) {
        self.sleep.as_mut().reset(Instant::now() + self.timeout);
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for IdleTimeoutStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.activity.active_requests.load(Ordering::Acquire) > 0 {
            self.was_active = true;
            if let Ok(mut guard) = self.activity.read_waker.lock() {
                *guard = Some(cx.waker().clone());
            }
            if self.activity.active_requests.load(Ordering::Acquire) > 0 {
                let before = buf.filled().len();
                let res = Pin::new(&mut self.inner).poll_read(cx, buf);
                if let Poll::Ready(Ok(())) = &res
                    && buf.filled().len() > before
                {
                    self.reset_timer();
                }
                return res;
            }
        }

        let epoch = self.activity.idle_epoch.load(Ordering::Acquire);
        if self.was_active || epoch != self.observed_epoch {
            self.was_active = false;
            self.observed_epoch = epoch;
            self.reset_timer();
        }

        if self.sleep.as_mut().poll(cx).is_ready()
            && self.activity.active_requests.load(Ordering::Acquire) == 0
        {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "idle connection timeout",
            )));
        }

        let before = buf.filled().len();
        let res = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &res
            && buf.filled().len() > before
        {
            self.reset_timer();
        }
        res
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for IdleTimeoutStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let res = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &res
            && *n > 0
        {
            self.reset_timer();
        }
        res
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}
