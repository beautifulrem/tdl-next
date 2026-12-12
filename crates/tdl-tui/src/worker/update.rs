//! The worker's side of release notices: the startup check and installing a release.

use tdl_core::AppConfig;
use tdl_engine::{CancelToken, UpdateNotice, UpdateNotifier, UpdateOptions, UpdateRoute};
use tokio::sync::mpsc;

use crate::state::{UpdateOffer, WorkerUpdate};

async fn run_blocking_notifier<R: Send + 'static>(
    notifier: &UpdateNotifier,
    f: impl FnOnce(UpdateNotifier) -> R + Send + 'static,
) -> Option<R> {
    let cloned = notifier.clone();
    tokio::task::spawn_blocking(move || f(cloned)).await.ok()
}

/// Offers the release the cache already knows about, then asks GitHub when a day has passed
/// and offers anything newer. An offer counts as the day's reminder, so the next command or
/// TUI session within a day stays quiet about the same release.
pub(super) async fn offer_update(
    notifier: UpdateNotifier,
    tx: mpsc::Sender<WorkerUpdate>,
    cancel: CancelToken,
) {
    if let Some(notice) = run_blocking_notifier(&notifier, |n| n.pending())
        .await
        .flatten()
    {
        send_offer(&notifier, &notice, &tx).await;
    }
    let check_due = run_blocking_notifier(&notifier, |n| {
        if !n.check_due() {
            return false;
        }
        n.mark_check_started();
        true
    })
    .await
    .unwrap_or(false);
    if !check_due {
        return;
    }
    notifier.refresh(&cancel).await;
    if let Some(notice) = run_blocking_notifier(&notifier, |n| n.pending())
        .await
        .flatten()
    {
        send_offer(&notifier, &notice, &tx).await;
    }
}

async fn send_offer(
    notifier: &UpdateNotifier,
    notice: &UpdateNotice,
    tx: &mpsc::Sender<WorkerUpdate>,
) {
    let command = match notifier.route(notice) {
        UpdateRoute::SelfUpdate => None,
        UpdateRoute::Command(cmd) => Some(cmd),
        UpdateRoute::Silent => return,
    };
    let offer = UpdateOffer {
        current: notice.current.clone(),
        latest: notice.latest.clone(),
        release_url: notice.release_url(),
        installed_with: notifier.channel().label(),
        command,
    };
    // A closed or full UI queue must not consume the daily reminder.
    let Ok(permit) = tx.reserve().await else {
        return;
    };
    let expected = notice.clone();
    if run_blocking_notifier(notifier, move |n| n.claim_notice(&expected)).await == Some(true) {
        permit.send(WorkerUpdate::UpdateAvailable(offer));
    }
}

/// Downloads, verifies and swaps in release `version`, then reports how it went. The swap
/// itself is a rename, so stopping part way leaves the running binary as it was.
pub(super) async fn install_update(
    app: AppConfig,
    current: String,
    version: String,
    tx: mpsc::Sender<WorkerUpdate>,
    cancel: CancelToken,
) {
    let opts = UpdateOptions {
        // Pin the offered tag so the release cannot move between the offer and the install.
        target_version: Some(version.clone()),
        current_version: Some(current),
        ..UpdateOptions::default()
    };
    let upd = match tdl_engine::apply_update(&app, opts, &cancel).await {
        Ok(res) if res.updated => WorkerUpdate::UpdateInstalled { version },
        Ok(res) => WorkerUpdate::UpdateFailed {
            version,
            message: format!(
                "nothing to install: this binary is already {}",
                res.check.current_version
            ),
        },
        Err(err) => WorkerUpdate::UpdateFailed {
            version,
            message: err.to_string(),
        },
    };
    let _ = tx.send(upd).await;
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use tdl_core::AppConfig;
    use tdl_engine::{InstallChannel, NOTICE_STATE_FILE, NoticeState};
    use tdl_testkit::MockUpdateServer;

    use super::*;

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    fn offers(rx: &mut mpsc::Receiver<WorkerUpdate>) -> Vec<UpdateOffer> {
        let mut out = Vec::new();
        while let Ok(upd) = rx.try_recv() {
            match upd {
                WorkerUpdate::UpdateAvailable(offer) => out.push(offer),
                other => panic!("unexpected update {other:?}"),
            }
        }
        out
    }

    /// The cached release shows at once; a stale cache is then refreshed and anything newer
    /// is offered too. Each offer is the day's reminder, so a second session stays quiet.
    #[tokio::test]
    async fn offers_the_cached_release_then_a_newer_one_once_a_day() {
        let srv = MockUpdateServer::start(false).await;
        srv.set_tag("v0.1.8").await;
        let tmp = tempfile::tempdir().expect("tempdir");
        let app = AppConfig {
            data_dir: tmp.path().to_path_buf(),
            update_base_url: Some(srv.base_url().to_string()),
            ..AppConfig::default()
        };
        NoticeState {
            checked_at: now() - 2 * 86_400,
            latest: Some("0.1.7".to_string()),
            ..NoticeState::default()
        }
        .save(&tmp.path().join(NOTICE_STATE_FILE))
        .expect("seed cache");
        let notifier = UpdateNotifier::new(app, "0.1.6", InstallChannel::Cargo);

        let (tx, mut rx) = mpsc::channel(8);
        offer_update(notifier.clone(), tx, CancelToken::new()).await;
        let got = offers(&mut rx);
        assert_eq!(
            got.iter().map(|o| o.latest.as_str()).collect::<Vec<_>>(),
            ["0.1.7", "0.1.8"]
        );
        let newest = &got[1];
        assert_eq!(newest.current, "0.1.6");
        assert_eq!(newest.installed_with, "cargo install");
        assert!(
            newest
                .command
                .as_deref()
                .is_some_and(|c| c.contains("--tag v0.1.8")),
            "{newest:?}"
        );
        assert!(newest.release_url.ends_with("/releases/tag/v0.1.8"));

        let (tx, mut rx) = mpsc::channel(8);
        offer_update(notifier, tx, CancelToken::new()).await;
        assert!(offers(&mut rx).is_empty(), "shown once a day");
        assert_eq!(
            srv.requested_paths().await,
            ["/repos/beautifulrem/tdl-next/releases/latest"],
            "one check a day, and only the latest stable release"
        );
    }

    #[tokio::test]
    async fn concurrent_offers_share_one_reminder_and_a_closed_receiver_leaves_it_pending() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let app = AppConfig {
            data_dir: tmp.path().to_owned(),
            ..Default::default()
        };
        let notifier = UpdateNotifier::new(app, "0.1.6", InstallChannel::Standalone);
        NoticeState {
            checked_at: now(),
            latest: Some("0.1.7".into()),
            ..Default::default()
        }
        .save(notifier.state_path())
        .expect("seed cache");
        let notice = notifier.pending().expect("pending");
        let (closed, rx) = mpsc::channel(1);
        drop(rx);
        send_offer(&notifier, &notice, &closed).await;
        assert!(notifier.pending().is_some());

        let (tx, mut rx) = mpsc::channel(2);
        tokio::join!(
            send_offer(&notifier, &notice, &tx),
            send_offer(&notifier, &notice, &tx)
        );
        assert_eq!(offers(&mut rx).len(), 1);
        assert!(notifier.pending().is_none());
    }

    /// A copy that replaces itself is offered the install, not a command.
    #[tokio::test]
    async fn release_binaries_are_offered_the_install_itself() {
        let tmp = tempfile::tempdir().expect("tempdir");
        NoticeState {
            checked_at: now(),
            latest: Some("0.1.7".to_string()),
            ..NoticeState::default()
        }
        .save(&tmp.path().join(NOTICE_STATE_FILE))
        .expect("seed cache");
        let app = AppConfig {
            data_dir: tmp.path().to_path_buf(),
            // Never asked: the cache is fresh.
            update_base_url: Some("http://127.0.0.1:9".to_string()),
            ..AppConfig::default()
        };
        let (tx, mut rx) = mpsc::channel(8);
        offer_update(
            UpdateNotifier::new(app, "0.1.6", InstallChannel::Standalone),
            tx,
            CancelToken::new(),
        )
        .await;
        let got = offers(&mut rx);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].command, None);
        assert_eq!(got[0].installed_with, "release binary");
    }
}
