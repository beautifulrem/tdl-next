mod tests {
    use crate::CancelToken;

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

        // Children that already exist observe cancellation.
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
        assert!(root.child_token().is_cancelled());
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
