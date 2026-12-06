use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::Stream;
use http_body::Frame;
use http_body_util::{BodyExt as _, StreamBody};
use tdl_engine::{CancelToken, EngineError, ServeMediaRangeReader};
use tdl_protocol::MAX_DOWNLOAD_CHUNK_SIZE;
use tokio::sync::{OwnedSemaphorePermit, mpsc};

use crate::cache::BlockFetchSlot;
use crate::error::ServeError;
use crate::idle_io::ActiveRequestGuard;
use crate::range::ByteRange;
use crate::server::{ServeBody, ServerState};

/// Cache blocks are the chunks `ServeMediaRangeReader` fetches: the largest Telegram serves.
const BLOCK_SIZE: u64 = MAX_DOWNLOAD_CHUNK_SIZE as u64;

/// RAII guard holding concurrency permit and active-request lifetime for an HTTP stream.
///
/// Rust drops struct fields in declaration order: `_in_flight` releases the semaphore permit
/// before `activity` decrements active-request tracking.
#[must_use = "holds in-flight semaphore permit and active-request guard until dropped"]
pub(crate) struct StreamHold {
    _in_flight: OwnedSemaphorePermit,
    activity: Arc<ActiveRequestGuard>,
}

impl StreamHold {
    pub(crate) fn new(in_flight: OwnedSemaphorePermit, activity: Arc<ActiveRequestGuard>) -> Self {
        Self {
            _in_flight: in_flight,
            activity,
        }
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

fn spawn_stream_body<F, Fut>(state: &ServerState, hold: StreamHold, producer: F) -> ServeBody
where
    F: FnOnce(mpsc::Sender<Result<Frame<Bytes>, ServeError>>, CancelToken) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let activity = Arc::clone(&hold.activity);
    let (tx, rx) = mpsc::channel(state.config.limits.stream_channel_chunks);
    let stream_cancel = state.request_cancel.child_token();
    let body_cancel = stream_cancel.clone();

    tokio::spawn(async move {
        let _hold = hold;
        producer(tx, stream_cancel).await;
    });

    StreamBody::new(ChannelBodyStream {
        rx,
        stream_cancel: body_cancel,
        _activity: activity,
    })
    .boxed()
}

/// Streams `parts` of the file behind `reader`: each part is a multipart header (empty for a
/// plain range response, and then not sent) followed by its byte range, then `epilogue`
/// (likewise skipped when empty).
pub(crate) fn spawn_range_stream(
    parts: Vec<(Bytes, ByteRange)>,
    epilogue: Bytes,
    reader: Arc<ServeMediaRangeReader>,
    state: Arc<ServerState>,
    hold: StreamHold,
) -> ServeBody {
    let state_for_spawn = Arc::clone(&state);
    spawn_stream_body(&state, hold, move |tx, stream_cancel| async move {
        for (header, range) in parts {
            if !header.is_empty() && !send_frame(&tx, header, &stream_cancel).await {
                return;
            }
            if let Err(err) =
                stream_range_slice(range, &reader, &state_for_spawn, &tx, &stream_cancel).await
            {
                tokio::select! {
                    () = stream_cancel.cancelled() => {}
                    () = tx.closed() => {}
                    _ = tx.send(Err(err)) => {}
                }
                return;
            }
        }
        if !epilogue.is_empty() {
            let _ = send_frame(&tx, epilogue, &stream_cancel).await;
        }
    })
}

async fn stream_range_slice(
    range: ByteRange,
    reader: &ServeMediaRangeReader,
    state: &ServerState,
    tx: &mpsc::Sender<Result<Frame<Bytes>, ServeError>>,
    stream_cancel: &CancelToken,
) -> Result<(), ServeError> {
    let (dialog_id, message_id) = (reader.entry().dialog_id, reader.entry().message_id);
    let total_size = reader.total_size();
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

        let block_deadline = tokio::time::Instant::now().checked_add(fetch_timeout);
        let block_bytes = loop {
            match state.cache.acquire_block_slot(
                dialog_id,
                message_id,
                block_start,
                expected_block_len,
            ) {
                BlockFetchSlot::Cached(cached) => break cached,
                BlockFetchSlot::Waiter(mut rx) => {
                    let wait_inner = async {
                        rx.wait_for(Option::is_some)
                            .await
                            .ok()
                            .and_then(|bytes| bytes.clone())
                    };
                    let wait_fut = async {
                        match block_deadline {
                            Some(deadline) => tokio::time::timeout_at(deadline, wait_inner).await,
                            None => tokio::time::timeout(fetch_timeout, wait_inner).await,
                        }
                    };
                    let maybe_bytes = tokio::select! {
                        () = tx.closed() => {
                            stream_cancel.cancel();
                            return Ok(());
                        }
                        () = stream_cancel.cancelled() => {
                            return Ok(());
                        }
                        res = wait_fut => match res {
                            Ok(Some(bytes)) if bytes.len() == expected_block_len => Some(bytes),
                            Ok(_) => None,
                            Err(_) => return Err(ServeError::Http(format!(
                                "chunk fetch timed out after {fetch_timeout:?} at offset {block_start}"
                            ))),
                        }
                    };
                    if let Some(bytes) = maybe_bytes {
                        break bytes;
                    }
                }
                BlockFetchSlot::Leader(leader) => {
                    let read_inner =
                        reader.read_range(block_start, expected_block_len, stream_cancel);
                    let fetch_fut = async {
                        match block_deadline {
                            Some(deadline) => tokio::time::timeout_at(deadline, read_inner).await,
                            None => tokio::time::timeout(fetch_timeout, read_inner).await,
                        }
                    };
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
                    leader.complete(fetched.clone());
                    break fetched;
                }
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
        () = stream_cancel.cancelled() => false,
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
