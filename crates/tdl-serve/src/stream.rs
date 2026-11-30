use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::Stream;
use http_body::Frame;
use http_body_util::{BodyExt as _, StreamBody};
use tdl_engine::{CancelToken, EngineError, ServeMediaRangeReader};
use tokio::sync::{OwnedSemaphorePermit, mpsc};

use crate::cache::BlockFetchSlot;
use crate::error::ServeError;
use crate::idle_io::ActiveRequestGuard;
use crate::range::ByteRange;
use crate::server::{ServeBody, ServerState};

const BLOCK_SIZE: u64 = 524_288; // 512 KiB aligned with ServeMediaRangeReader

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

pub(crate) fn spawn_single_range_stream(
    dialog_id: i64,
    message_id: i32,
    total_size: u64,
    range: ByteRange,
    reader: Arc<ServeMediaRangeReader>,
    state: Arc<ServerState>,
    hold: StreamHold,
) -> ServeBody {
    let state_for_spawn = Arc::clone(&state);
    spawn_stream_body(&state, hold, move |tx, stream_cancel| async move {
        if let Err(err) = stream_range_slice(
            dialog_id,
            message_id,
            total_size,
            range,
            &reader,
            &state_for_spawn,
            &tx,
            &stream_cancel,
        )
        .await
        {
            let _ = tx.send(Err(err)).await;
        }
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
pub(crate) fn spawn_multi_range_stream(
    dialog_id: i64,
    message_id: i32,
    total_size: u64,
    ranges: Vec<ByteRange>,
    part_headers: Vec<Bytes>,
    epilogue: Bytes,
    reader: Arc<ServeMediaRangeReader>,
    state: Arc<ServerState>,
    hold: StreamHold,
) -> ServeBody {
    let state_for_spawn = Arc::clone(&state);
    spawn_stream_body(&state, hold, move |tx, stream_cancel| async move {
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
                &state_for_spawn,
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
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
async fn stream_range_slice(
    dialog_id: i64,
    message_id: i32,
    total_size: u64,
    range: ByteRange,
    reader: &ServeMediaRangeReader,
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

        let block_bytes = loop {
            match state.cache.acquire_block_slot(
                dialog_id,
                message_id,
                block_start,
                expected_block_len,
            ) {
                BlockFetchSlot::Cached(cached) => break cached,
                BlockFetchSlot::Waiter(mut rx) => {
                    let wait_fut = tokio::time::timeout(fetch_timeout, async {
                        loop {
                            if let Some(done) = rx.borrow_and_update().clone() {
                                return Some(done);
                            }
                            if rx.changed().await.is_err() {
                                return rx.borrow().clone();
                            }
                        }
                    });
                    let maybe_bytes = tokio::select! {
                        () = tx.closed() => {
                            stream_cancel.cancel();
                            return Ok(());
                        }
                        () = stream_cancel.cancelled() => {
                            return Ok(());
                        }
                        res = wait_fut => match res {
                            Ok(Some(Some(bytes))) if bytes.len() == expected_block_len => Some(bytes),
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
