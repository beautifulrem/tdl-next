use std::sync::Arc;

use tokio::sync::watch;

/// Cooperative, cloneable, hierarchical cancellation token built on `tokio::sync::watch`
/// (zero external `tokio-util` dependency).
#[derive(Debug, Clone)]
pub struct CancelToken {
    tx: Arc<watch::Sender<bool>>,
    rx: watch::Receiver<bool>,
    parent: Option<Box<CancelToken>>,
}

impl Default for CancelToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancelToken {
    /// Creates a new root cancellation token in the un-canceled state.
    pub fn new() -> Self {
        let (tx, rx) = watch::channel(false);
        Self {
            tx: Arc::new(tx),
            rx,
            parent: None,
        }
    }

    /// Creates a child token that triggers whenever either `self` or the child is canceled.
    ///
    /// Canceling the child does NOT cancel the parent.
    pub fn child_token(&self) -> Self {
        let (tx, rx) = watch::channel(self.is_cancelled());
        Self {
            tx: Arc::new(tx),
            rx,
            parent: Some(Box::new(self.clone())),
        }
    }

    /// Cancels this token and all derived child tokens idempotently.
    pub fn cancel(&self) {
        let _ = self.tx.send(true);
    }

    /// Returns true if this token or any ancestor token has been canceled.
    pub fn is_cancelled(&self) -> bool {
        if *self.rx.borrow() {
            return true;
        }
        self.parent
            .as_deref()
            .is_some_and(CancelToken::is_cancelled)
    }

    /// Resolves when this token or any ancestor token is canceled.
    ///
    /// Cancellation-safe for use inside `tokio::select!`.
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let mut local_rx = self.rx.clone();
        let parent = self.parent.as_deref();
        let local_fut = async {
            while !*local_rx.borrow_and_update() {
                if local_rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        match parent {
            Some(p) => {
                tokio::select! {
                    () = local_fut => {}
                    () = Box::pin(p.cancelled()) => {}
                }
            }
            None => {
                local_fut.await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parent_child_propagation_and_idempotency() {
        let root = CancelToken::new();
        let child = root.child_token();
        let grandchild = child.child_token();

        assert!(!root.is_cancelled());
        assert!(!child.is_cancelled());
        assert!(!grandchild.is_cancelled());

        // Canceling grandchild does not cancel parent or root.
        grandchild.cancel();
        assert!(grandchild.is_cancelled());
        assert!(!child.is_cancelled());
        assert!(!root.is_cancelled());

        // New child after parent is canceled starts canceled.
        let child2 = root.child_token();
        let wait_task = tokio::spawn({
            let c = child2.clone();
            async move {
                c.cancelled().await;
            }
        });
        root.cancel();
        root.cancel(); // idempotent
        assert!(root.is_cancelled());
        assert!(child.is_cancelled());
        assert!(child2.is_cancelled());
        wait_task.await.expect("wait task");

        // select! wakeup works cleanly
        tokio::select! {
            () = child.cancelled() => {}
            () = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                panic!("child.cancelled() did not wake up");
            }
        }
    }
}
