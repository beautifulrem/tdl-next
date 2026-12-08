use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep};

pub(crate) struct ConnActivity {
    active_requests: AtomicUsize,
    request_seq: AtomicU64,
    idle_epoch: AtomicU64,
    read_waker: std::sync::Mutex<Option<Waker>>,
}

impl ConnActivity {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            active_requests: AtomicUsize::new(0),
            request_seq: AtomicU64::new(0),
            idle_epoch: AtomicU64::new(0),
            read_waker: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn begin_request(self: &Arc<Self>) -> ActiveRequestGuard {
        self.request_seq.fetch_add(1, Ordering::AcqRel);
        self.active_requests.fetch_add(1, Ordering::AcqRel);
        ActiveRequestGuard {
            activity: Arc::clone(self),
        }
    }

    fn end_request(&self) {
        self.idle_epoch.fetch_add(1, Ordering::Release);
        if self.active_requests.fetch_sub(1, Ordering::AcqRel) == 1
            && let Ok(mut guard) = self.read_waker.lock()
            && let Some(waker) = guard.take()
        {
            waker.wake();
        }
    }
}

pub(crate) struct ActiveRequestGuard {
    activity: Arc<ConnActivity>,
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.activity.end_request();
    }
}

pub(crate) struct IdleTimeoutStream<S> {
    inner: S,
    header_timeout: Duration,
    timeout: Duration,
    sleep: Pin<Box<Sleep>>,
    header_sleep: Option<Pin<Box<Sleep>>>,
    write_sleep: Option<Pin<Box<Sleep>>>,
    activity: Arc<ConnActivity>,
    observed_request_seq: u64,
    observed_epoch: u64,
    was_active: bool,
    /// Lightweight HTTP/1.1 header-boundary tracker over read bytes so pipelined
    /// requests (including leading CRLF/LF lines) buffered inside hyper still arm
    /// `header_sleep` after Request 1 finishes.
    in_header: bool,
    pending_leading_crlf: bool,
    line_end_state: u8,
    completed_heads: u64,
}

impl<S> IdleTimeoutStream<S> {
    pub(crate) fn new(
        inner: S,
        header_timeout: Duration,
        timeout: Duration,
        activity: Arc<ConnActivity>,
    ) -> Self {
        Self {
            inner,
            header_timeout,
            timeout,
            sleep: Box::pin(tokio::time::sleep(timeout)),
            header_sleep: Some(Box::pin(tokio::time::sleep(header_timeout))),
            write_sleep: None,
            activity,
            observed_request_seq: 0,
            observed_epoch: 0,
            was_active: false,
            in_header: false,
            pending_leading_crlf: false,
            line_end_state: 0,
            completed_heads: 0,
        }
    }

    fn reset_timer(&mut self) {
        if let Some(deadline) = Instant::now().checked_add(self.timeout) {
            self.sleep.as_mut().reset(deadline);
        } else {
            // Use the same safe delay as the initial timer for unrepresentable deadlines.
            self.sleep = Box::pin(tokio::time::sleep(self.timeout));
        }
    }

    fn reset_header_timer(&mut self) {
        if let Some(header_sleep) = self.header_sleep.as_mut() {
            if let Some(deadline) = Instant::now().checked_add(self.header_timeout) {
                header_sleep.as_mut().reset(deadline);
            } else {
                *header_sleep = Box::pin(tokio::time::sleep(self.header_timeout));
            }
        }
    }

    fn feed_read_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if !self.in_header {
                if b == b'\r' || b == b'\n' {
                    self.pending_leading_crlf = true;
                    continue;
                }
                self.pending_leading_crlf = false;
                self.in_header = true;
                self.line_end_state = 0;
                continue;
            }
            match (self.line_end_state, b) {
                (0, b'\n') => self.line_end_state = 1,
                (1, b'\r') => self.line_end_state = 2,
                (1, b'\n') | (2, b'\n') => {
                    self.completed_heads = self.completed_heads.saturating_add(1);
                    self.pending_leading_crlf = false;
                    self.in_header = false;
                    self.line_end_state = 0;
                }
                _ => self.line_end_state = 0,
            }
        }
    }

    fn has_pending_pipelined_headers(&self) -> bool {
        self.in_header
            || self.pending_leading_crlf
            || self.completed_heads > self.observed_request_seq
    }

    /// Synchronize observed request/epoch state when transitioning out of a request.
    /// Returns `true` when a transition occurred.
    fn sync_completed_request(&mut self) -> bool {
        let epoch = self.activity.idle_epoch.load(Ordering::Acquire);
        let req_seq = self.activity.request_seq.load(Ordering::Acquire);
        if self.was_active || epoch != self.observed_epoch || req_seq != self.observed_request_seq {
            self.was_active = false;
            self.observed_epoch = epoch;
            self.observed_request_seq = req_seq;
            self.header_sleep = self
                .has_pending_pipelined_headers()
                .then(|| Box::pin(tokio::time::sleep(self.header_timeout)));
            true
        } else {
            false
        }
    }

    fn poll_write_stall(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        let timer = self
            .write_sleep
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(self.timeout)));
        if timer.as_mut().poll(cx).is_ready() {
            self.write_sleep = None;
            return Poll::Ready(io::Error::new(
                io::ErrorKind::TimedOut,
                "write stall timeout",
            ));
        }
        Poll::Pending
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
            self.observed_request_seq = self.activity.request_seq.load(Ordering::Acquire);
            self.header_sleep = None;
            if let Ok(mut guard) = self.activity.read_waker.lock() {
                *guard = Some(cx.waker().clone());
            }
            if self.activity.active_requests.load(Ordering::Acquire) > 0 {
                let before = buf.filled().len();
                let res = Pin::new(&mut self.inner).poll_read(cx, buf);
                if let Poll::Ready(Ok(())) = &res
                    && buf.filled().len() > before
                {
                    self.feed_read_bytes(&buf.filled()[before..]);
                    self.reset_timer();
                }
                return res;
            }
        }

        if self.sync_completed_request() {
            self.reset_timer();
        }

        if let Some(header_sleep) = self.header_sleep.as_mut()
            && header_sleep.as_mut().poll(cx).is_ready()
            && self.activity.active_requests.load(Ordering::Acquire) == 0
        {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "header read timeout",
            )));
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
            self.feed_read_bytes(&buf.filled()[before..]);
            self.reset_timer();
            if self.activity.active_requests.load(Ordering::Acquire) == 0 {
                let header_timeout = self.header_timeout;
                self.header_sleep
                    .get_or_insert_with(|| Box::pin(tokio::time::sleep(header_timeout)));
            }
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
        match &res {
            Poll::Ready(Ok(n)) if *n > 0 => {
                self.write_sleep = None;
                self.reset_timer();
                // Keep timers synchronized and registered when idle so hyper's `is_read_blocked()`
                // fast-path after response flush wakes at 1x timeout rather than re-arming.
                // Start pipelined Request 2's header timeout from the final write of Response 1.
                if self.activity.active_requests.load(Ordering::Acquire) == 0 {
                    if !self.sync_completed_request() && self.header_sleep.is_some() {
                        self.reset_header_timer();
                    }
                    let mut expired = self.sleep.as_mut().poll(cx).is_ready();
                    if let Some(header_sleep) = self.header_sleep.as_mut() {
                        expired |= header_sleep.as_mut().poll(cx).is_ready();
                    }
                    if expired {
                        cx.waker().wake_by_ref();
                    }
                }
            }
            Poll::Ready(Err(_)) => {
                self.write_sleep = None;
            }
            Poll::Pending => {
                if let Poll::Ready(err) = self.poll_write_stall(cx) {
                    return Poll::Ready(Err(err));
                }
            }
            Poll::Ready(Ok(_)) => {}
        }
        res
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let res = Pin::new(&mut self.inner).poll_flush(cx);
        match &res {
            Poll::Ready(_) => self.write_sleep = None,
            Poll::Pending => {
                if let Poll::Ready(err) = self.poll_write_stall(cx) {
                    return Poll::Ready(Err(err));
                }
            }
        }
        res
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn idle_timeout_stream_resets_with_unrepresentable_timeout() {
        let (stream, mut peer) = tokio::io::duplex(8);
        let mut stream =
            IdleTimeoutStream::new(stream, Duration::MAX, Duration::MAX, ConnActivity::new());
        stream.write_all(b"x").await.expect("write and reset");
        assert_eq!(peer.read_u8().await.expect("peer read"), b'x');
        peer.write_all(b"y").await.expect("peer write");
        assert_eq!(stream.read_u8().await.expect("read and reset"), b'y');
    }

    #[tokio::test(start_paused = true)]
    async fn write_stall_times_out_even_while_request_is_active() {
        let (stream, _peer) = tokio::io::duplex(8);
        let activity = ConnActivity::new();
        let _guard = activity.begin_request();
        let mut stream = IdleTimeoutStream::new(
            stream,
            Duration::from_millis(60),
            Duration::from_millis(60),
            activity,
        );
        // First 8 bytes fill the duplex buffer; the next write stalls because _peer never reads.
        let err = tokio::time::timeout(Duration::from_secs(2), stream.write_all(&[0u8; 32]))
            .await
            .expect("write stall must time out promptly")
            .expect_err("expected TimedOut error");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test(start_paused = true)]
    async fn header_read_timeout_fires_on_slowloris_dribble_but_not_keep_alive_idle() {
        let (stream, mut peer) = tokio::io::duplex(64);
        let activity = ConnActivity::new();
        let mut stream = IdleTimeoutStream::new(
            stream,
            Duration::from_millis(80),
            Duration::from_millis(300),
            Arc::clone(&activity),
        );

        // Request 1 arrives and finishes cleanly.
        peer.write_all(b"GET / HTTP/1.1\r\n\r\n")
            .await
            .expect("write req1");
        let mut buf = [0u8; 32];
        let n = stream.read(&mut buf).await.expect("read req1");
        assert!(n > 0);
        {
            let _guard = activity.begin_request();
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\n\r\n")
            .await
            .expect("write resp1");

        // Keep-alive idle survives past header_timeout (80ms) while below idle timeout (300ms).
        tokio::time::sleep(Duration::from_millis(130)).await;
        peer.write_all(b"G")
            .await
            .expect("write first byte of req2");
        assert_eq!(stream.read_u8().await.expect("read req2 byte 0"), b'G');

        // Dribbling 1 byte every 30ms must still trigger the non-resetting header_timeout (80ms)
        // well before idle timeout (300ms).
        let started = Instant::now();
        let err = loop {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ = peer.write_all(b"E").await;
            match stream.read_u8().await {
                Ok(_) => {
                    assert!(
                        started.elapsed() < Duration::from_millis(260),
                        "header read timeout failed to fire during dribble"
                    );
                }
                Err(e) => break e,
            }
        };
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test(start_paused = true)]
    async fn keep_alive_idle_expires_in_single_timeout_after_write() {
        let (stream, mut peer) = tokio::io::duplex(64);
        let activity = ConnActivity::new();
        let mut stream = IdleTimeoutStream::new(
            stream,
            Duration::from_millis(80),
            Duration::from_millis(200),
            Arc::clone(&activity),
        );

        peer.write_all(b"HEAD / HTTP/1.1\r\n\r\n")
            .await
            .expect("write req1");
        let mut buf = [0u8; 64];
        assert!(stream.read(&mut buf).await.expect("read req1") > 0);
        {
            let _guard = activity.begin_request();
        }
        stream
            .write_all(b"HTTP/1.1 200 OK\r\n\r\n")
            .await
            .expect("write resp1");

        let started = Instant::now();
        let err = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
            .await
            .expect("idle timeout should fire")
            .expect_err("expected idle timeout");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() >= Duration::from_millis(200)
                && started.elapsed() < Duration::from_millis(250),
            "expected ~1x idle timeout (200ms), got {:?}",
            started.elapsed()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pipelined_partial_and_crlf_second_request_arm_header_timeout_from_final_write() {
        for trailing in [
            &b"GET / HTTP/1.1\r\nHost: localhost\r\n"[..],
            &b"\r\n"[..],
            &b"\r"[..],
        ] {
            let (stream, mut peer) = tokio::io::duplex(256);
            let activity = ConnActivity::new();
            let mut stream = IdleTimeoutStream::new(
                stream,
                Duration::from_millis(80),
                Duration::from_millis(500),
                Arc::clone(&activity),
            );

            let mut req = b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec();
            req.extend_from_slice(trailing);
            peer.write_all(&req).await.expect("write pipelined");
            let mut buf = [0u8; 256];
            assert!(stream.read(&mut buf).await.expect("read pipelined") > 0);
            {
                let _guard = activity.begin_request();
            }
            // Simulate Response 1 draining across two writes > header_timeout apart:
            // Request 2's header timeout must start from the final write of Response 1.
            stream
                .write_all(b"HTTP/1.1 401 Unauthorized\r\n")
                .await
                .expect("write resp1 part1");
            tokio::time::sleep(Duration::from_millis(120)).await;
            stream
                .write_all(b"Content-Length: 0\r\n\r\n")
                .await
                .expect("write resp1 part2");

            let started = Instant::now();
            let err = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut buf))
                .await
                .expect("pipelined header timeout should fire")
                .expect_err("expected header timeout");
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert!(
                started.elapsed() >= Duration::from_millis(80)
                    && started.elapsed() < Duration::from_millis(120),
                "trailing={trailing:?}: expected ~80ms header_timeout from final write, got {:?}",
                started.elapsed()
            );
        }
    }
}
