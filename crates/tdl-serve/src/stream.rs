use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use hyper::body::{Body, Frame, SizeHint};
use tdl_engine::{CancelToken, EngineError, ServeMediaRangeReader};
use tdl_protocol::MAX_DOWNLOAD_CHUNK_SIZE;
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio::time::Instant;

use crate::cache::{BlockFetchOutcome, BlockFetchSlot, BlockKey, ServerChunkCache};
use crate::error::ServeError;
use crate::idle_io::ActiveRequestGuard;
use crate::range::ByteRange;
use crate::server::ServerState;

/// Cache blocks are the chunks `ServeMediaRangeReader` fetches: the largest Telegram serves.
const BLOCK_SIZE: u64 = MAX_DOWNLOAD_CHUNK_SIZE as u64;

/// Zero-allocation HTTP response body enum implementing `hyper::body::Body` directly.
pub(crate) enum ServeBody {
    Empty,
    Full(Option<Bytes>),
    Stream(ChannelBodyStream),
}

impl ServeBody {
    pub(crate) fn full(bytes: Bytes) -> Self {
        if bytes.is_empty() {
            Self::Empty
        } else {
            Self::Full(Some(bytes))
        }
    }
}

impl Body for ServeBody {
    type Data = Bytes;
    type Error = ServeError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            Self::Empty => Poll::Ready(None),
            Self::Full(slot) => Poll::Ready(slot.take().map(|b| Ok(Frame::data(b)))),
            Self::Stream(stream) => stream.rx.poll_recv(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Full(slot) => slot.is_none(),
            Self::Stream(_) => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Empty => SizeHint::with_exact(0),
            Self::Full(slot) => SizeHint::with_exact(slot.as_ref().map_or(0, Bytes::len) as u64),
            Self::Stream(_) => SizeHint::default(),
        }
    }
}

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

pub(crate) struct ChannelBodyStream {
    rx: mpsc::Receiver<Result<Frame<Bytes>, ServeError>>,
    stream_cancel: CancelToken,
    _activity: Arc<ActiveRequestGuard>,
}

impl Drop for ChannelBodyStream {
    fn drop(&mut self) {
        self.stream_cancel.cancel();
    }
}

fn spawn_stream_body<F, Fut>(state: &ServerState, hold: StreamHold, producer: F) -> ServeBody
where
    F: FnOnce(mpsc::Sender<Result<Frame<Bytes>, ServeError>>, CancelToken) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let activity = Arc::clone(&hold.activity);
    let (tx, rx) = mpsc::channel(state.config.limits.stream_channel_chunks);
    let stream_cancel = state.request_cancel.child_token();
    let body_cancel = stream_cancel.clone();

    tokio::spawn(async move {
        let _hold = hold;
        producer(tx, stream_cancel).await;
    });

    ServeBody::Stream(ChannelBodyStream {
        rx,
        stream_cancel: body_cancel,
        _activity: activity,
    })
}

/// Streams `parts` of the file behind `reader`: each part is a multipart header (empty for a
/// plain range response, and then not sent) followed by its byte range, then `epilogue`
/// (likewise skipped when empty).
pub(crate) fn spawn_range_stream(
    parts: Vec<(Bytes, ByteRange)>,
    epilogue: Bytes,
    reader: Arc<ServeMediaRangeReader>,
    state: &Arc<ServerState>,
    hold: StreamHold,
) -> ServeBody {
    let state_for_spawn = Arc::clone(state);
    spawn_stream_body(state, hold, move |tx, stream_cancel| async move {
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

async fn with_block_deadline<T>(
    deadline: Option<Instant>,
    timeout: Duration,
    fut: impl Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    match deadline {
        Some(at) => tokio::time::timeout_at(at, fut).await,
        None => tokio::time::timeout(timeout, fut).await,
    }
}

async fn fetch_or_coalesce_block(
    key @ (_, _, block_start): BlockKey,
    expected_block_len: usize,
    cache: &ServerChunkCache,
    fetch_timeout: Duration,
    tx: &mpsc::Sender<Result<Frame<Bytes>, ServeError>>,
    stream_cancel: &CancelToken,
    read: impl Future<Output = Result<Bytes, EngineError>>,
) -> Result<Option<Bytes>, ServeError> {
    let deadline = Instant::now().checked_add(fetch_timeout);
    let timed_out = |_| {
        ServeError::Http(format!(
            "chunk fetch timed out after {fetch_timeout:?} at offset {block_start}"
        ))
    };
    let fetch = async {
        let leader = loop {
            match cache.acquire_block_slot(key, expected_block_len) {
                BlockFetchSlot::Cached(bytes) => return Ok(Some(bytes)),
                BlockFetchSlot::Leader(leader) => break leader,
                BlockFetchSlot::Waiter(mut rx) => {
                    let outcome =
                        with_block_deadline(deadline, fetch_timeout, rx.wait_for(Option::is_some))
                            .await
                            .map_err(timed_out)?
                            .ok()
                            .and_then(|result| result.clone());
                    match outcome {
                        Some(BlockFetchOutcome::Ready(bytes))
                            if bytes.len() == expected_block_len =>
                        {
                            return Ok(Some(bytes));
                        }
                        Some(BlockFetchOutcome::Failed(err)) => return Err(err),
                        // A disconnected reader must not cancel another client's request.
                        Some(BlockFetchOutcome::Canceled | BlockFetchOutcome::Ready(_)) | None => {
                            continue;
                        }
                    }
                }
            }
        };
        let error = match with_block_deadline(deadline, fetch_timeout, read).await {
            Ok(Ok(bytes)) if bytes.len() == expected_block_len => {
                leader.complete(bytes.clone());
                return Ok(Some(bytes));
            }
            Ok(Ok(bytes)) => ServeError::Engine(EngineError::Integrity(format!(
                "short upstream read at offset {block_start}: expected {expected_block_len} bytes, got {}",
                bytes.len()
            ))),
            Ok(Err(EngineError::Canceled)) if stream_cancel.is_cancelled() => return Ok(None),
            Ok(Err(err)) => ServeError::Engine(err),
            Err(err) => timed_out(err),
        };
        leader.fail(error.clone());
        Err(error)
    };

    tokio::select! {
        biased;
        () = stream_cancel.cancelled() => Ok(None),
        () = tx.closed() => {
            stream_cancel.cancel();
            Ok(None)
        }
        result = fetch => result,
    }
}

async fn stream_range_slice(
    range: ByteRange,
    reader: &ServeMediaRangeReader,
    state: &ServerState,
    tx: &mpsc::Sender<Result<Frame<Bytes>, ServeError>>,
    stream_cancel: &CancelToken,
) -> Result<(), ServeError> {
    let total_size = reader.total_size();
    let target_end = range.end_inclusive + 1;
    let mut cursor = range.start;
    let chunk_limit = state.config.limits.stream_chunk_bytes.max(1024);

    while cursor < target_end {
        if stream_cancel.is_cancelled() || tx.is_closed() {
            stream_cancel.cancel();
            return Ok(());
        }

        let block_start = (cursor / BLOCK_SIZE) * BLOCK_SIZE;
        let block_end = block_start.saturating_add(BLOCK_SIZE).min(total_size);
        let expected_block_len = (block_end - block_start) as usize;

        let Some(block_bytes) = fetch_or_coalesce_block(
            (
                reader.entry().dialog_id,
                reader.entry().message_id,
                block_start,
            ),
            expected_block_len,
            &state.cache,
            state.config.timeouts.chunk_fetch_timeout,
            tx,
            stream_cancel,
            reader.read_range(block_start, expected_block_len, stream_cancel),
        )
        .await?
        else {
            return Ok(());
        };

        let rel_start = (cursor - block_start) as usize;
        let remain_in_block = block_bytes.len().saturating_sub(rel_start);
        let slice_len = (target_end - cursor).min(remain_in_block as u64) as usize;
        if slice_len == 0 {
            return Err(ServeError::Engine(EngineError::Integrity(format!(
                "zero-progress stream slice at offset {cursor}"
            ))));
        }

        let mut local_off = rel_start;
        let local_end = rel_start + slice_len;
        while local_off < local_end {
            let piece_end = local_off.saturating_add(chunk_limit).min(local_end);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn concurrent_readers_share_errors_and_retry_without_caching_a_short_block() {
        let cache = ServerChunkCache::new(2);
        let (tx, _body) = mpsc::channel(1);
        let cancel = CancelToken::new();
        let key = (1, 2, 0);
        let fetch = |read| {
            fetch_or_coalesce_block(key, 2, &cache, Duration::from_secs(1), &tx, &cancel, read)
        };
        let read = async |data: &'static [u8]| {
            tokio::task::yield_now().await;
            Ok(Bytes::from_static(data))
        };
        let (a, b) = tokio::join!(biased; fetch(read(b"x")), fetch(read(b"ok")));
        for result in [a, b] {
            assert!(
                matches!(result, Err(ServeError::Engine(EngineError::Integrity(message)))
                if message.contains("expected 2 bytes, got 1"))
            );
        }
        assert!(matches!(
            cache.acquire_block_slot(key, 1),
            BlockFetchSlot::Leader(_)
        ));
        let (a, b) = tokio::join!(biased; fetch(read(b"ok")), fetch(read(b"xx")));
        for result in [a, b, fetch(read(b"xx")).await] {
            assert_eq!(result.expect("complete").as_deref(), Some(&b"ok"[..]));
        }
    }

    #[tokio::test]
    async fn cancellation_releases_waiters_even_if_the_started_read_stalls() {
        check_client_cancellation(true).await;
    }

    #[tokio::test]
    async fn canceled_block_reader_does_not_abort_another_client() {
        check_client_cancellation(false).await;
    }

    async fn check_client_cancellation(stalled: bool) {
        let cache = ServerChunkCache::new(0);
        let (tx, _body) = mpsc::channel(1);
        let (tx2, _body2) = mpsc::channel(1);
        let first = CancelToken::new();
        let second = CancelToken::new();
        let timeout = Duration::from_secs(5);
        let leader = fetch_or_coalesce_block((1, 2, 0), 2, &cache, timeout, &tx, &first, async {
            tokio::task::yield_now().await;
            first.cancel();
            if stalled {
                std::future::pending::<()>().await;
            }
            Err(EngineError::Canceled)
        });
        let waiter = fetch_or_coalesce_block((1, 2, 0), 2, &cache, timeout, &tx2, &second, async {
            assert!(first.is_cancelled());
            Ok(Bytes::from_static(b"ok"))
        });
        let (abandoned, retried) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(biased; leader, waiter)
        })
        .await
        .expect("cancel should unblock the waiter before the fetch deadline");
        assert!(abandoned.expect("first").is_none());
        assert_eq!(retried.expect("second").as_deref(), Some(&b"ok"[..]));
    }
}
