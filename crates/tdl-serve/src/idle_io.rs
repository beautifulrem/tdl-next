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
    idle_epoch: AtomicU64,
    read_waker: std::sync::Mutex<Option<Waker>>,
}

impl ConnActivity {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            active_requests: AtomicUsize::new(0),
            idle_epoch: AtomicU64::new(0),
            read_waker: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn begin_request(self: &Arc<Self>) -> ActiveRequestGuard {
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
    timeout: Duration,
    sleep: Pin<Box<Sleep>>,
    activity: Arc<ConnActivity>,
    observed_epoch: u64,
    was_active: bool,
}

impl<S> IdleTimeoutStream<S> {
    pub(crate) fn new(inner: S, timeout: Duration, activity: Arc<ConnActivity>) -> Self {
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
