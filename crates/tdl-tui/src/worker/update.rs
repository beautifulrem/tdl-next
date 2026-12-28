//! The worker's side of release notices: the startup check and installing a release.

use super::Worker;
use tdl_engine::{CancelToken, UpdateNotifier, UpdateOptions, UpdateRoute};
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
    send_offer(&notifier, &tx, &cancel).await;
    if !tx.is_closed() && notifier.refresh_if_due(&cancel).await {
        send_offer(&notifier, &tx, &cancel).await;
    }
}

async fn send_offer(
    notifier: &UpdateNotifier,
    tx: &mpsc::Sender<WorkerUpdate>,
    cancel: &CancelToken,
) {
    if cancel.is_cancelled() || tx.is_closed() {
        return;
    }
    let Some(notice) = run_blocking_notifier(notifier, |n| n.pending())
        .await
        .flatten()
    else {
        return;
    };
    let command = match notifier.route(&notice) {
        UpdateRoute::SelfUpdate => None,
        UpdateRoute::Command(cmd) => Some(cmd),
        UpdateRoute::Silent => return,
    };
    let permit = tokio::select! {
        biased;
        _ = cancel.cancelled() => return,
        permit = tx.clone().reserve_owned() => match permit {
            Ok(permit) => permit,
            Err(_) => return,
        },
    };
    // Claim and enqueue in the same task so dropping the async waiter cannot
    // consume a reminder between these two steps.
    let cancel = cancel.clone();
    let tx = tx.clone();
    run_blocking_notifier(notifier, move |n| {
        if !cancel.is_cancelled() && !tx.is_closed() && n.claim_notice(&notice) {
            permit.send(WorkerUpdate::UpdateAvailable(UpdateOffer {
                release_url: notice.release_url(),
                current: notice.current,
                latest: notice.latest,
                installed_with: n.channel().label(),
                command,
            }));
        }
    })
    .await;
}

impl Worker {
    pub(super) fn skip_update(&mut self, version: String) {
        let notifier = self.update_notifier.clone();
        let tx = self.ctx.tx.clone();
        self.update_tasks.spawn(async move {
            let result = match notifier {
                Some(n) => n.skip_and_confirm(version.clone()).await,
                None => Err("Release notices are unavailable in this session"),
            };
            let _ = tx
                .send(WorkerUpdate::UpdateSkipFinished { version, result })
                .await;
        });
    }

    pub(super) fn install_update(&mut self, version: String) {
        let notifier = self.update_notifier.clone();
        let tx = self.ctx.tx.clone();
        let cancel = self.cancel.child_token();
        self.update_tasks.spawn(async move {
            let update = match install(notifier, &version, &cancel).await {
                Ok(()) => WorkerUpdate::UpdateInstalled { version },
                Err(message) => WorkerUpdate::UpdateFailed { version, message },
            };
            let _ = tx.send(update).await;
        });
    }
}

/// Only install the offered version, and only for a self-managed binary.
async fn install(
    notifier: Option<UpdateNotifier>,
    version: &str,
    cancel: &CancelToken,
) -> Result<(), String> {
    let notifier = notifier.ok_or("self-update is unavailable in this session")?;
    if notifier.channel().route(version) != UpdateRoute::SelfUpdate {
        return Err(
            "this installation is managed externally; update via its package manager".into(),
        );
    }
    let opts = UpdateOptions {
        target_version: Some(version.to_string()),
        current_version: Some(notifier.current().to_string()),
        ..UpdateOptions::default()
    };
    let result = tdl_engine::apply_update(notifier.app(), opts, cancel)
        .await
        .map_err(|err| super::format_engine_error(&err))?;
    if result.updated {
        Ok(())
    } else {
        Err(format!(
            "nothing to install: this binary is already {}",
            result.check.current_version
        ))
    }
}

#[cfg(test)]
mod tests {
    use tdl_core::AppConfig;
    use tdl_engine::{InstallChannel, NOTICE_STATE_FILE, NoticeState};
    use tdl_testkit::MockUpdateServer;

    use super::*;

    #[tokio::test]
    async fn installation_requires_an_available_self_managed_notifier() {
        let cancel = CancelToken::new();
        let absent = install(None, "0.2.0", &cancel).await.expect_err("disabled");
        assert!(absent.contains("unavailable"));
        let cargo = UpdateNotifier::new(AppConfig::default(), "0.1.6", InstallChannel::Cargo);
        let managed = install(Some(cargo), "0.2.0", &cancel)
            .await
            .expect_err("managed");
        assert!(managed.contains("package manager"));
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
            checked_at: tdl_core::unix_time().as_secs() - 2 * 86_400,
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
            checked_at: tdl_core::unix_time().as_secs(),
            latest: Some("0.1.7".into()),
            ..Default::default()
        }
        .save(notifier.state_path())
        .expect("seed cache");
        let cancel = CancelToken::new();
        cancel.cancel();
        let (canceled, mut rx) = mpsc::channel(1);
        offer_update(notifier.clone(), canceled, cancel.clone()).await;
        assert!(
            offers(&mut rx).is_empty(),
            "a canceled session must not show a reminder"
        );
        assert!(notifier.pending().is_some());

        let (full, _rx) = mpsc::channel(1);
        let _slot = full.try_reserve().expect("fill queue");
        let cancel = CancelToken::new();
        let offer = send_offer(&notifier, &full, &cancel);
        tokio::pin!(offer);
        tokio::select! {
            biased;
            () = &mut offer => panic!("full channel accepted an offer"),
            () = tokio::task::yield_now() => cancel.cancel(),
        }
        tokio::time::timeout(std::time::Duration::from_secs(1), offer)
            .await
            .expect("full queue must not block shutdown");
        assert!(notifier.pending().is_some());

        let cancel = CancelToken::new();
        let (closed, rx) = mpsc::channel(1);
        drop(rx);
        send_offer(&notifier, &closed, &cancel).await;
        assert!(notifier.pending().is_some());

        let (tx, mut rx) = mpsc::channel(2);
        tokio::join!(
            send_offer(&notifier, &tx, &cancel),
            send_offer(&notifier, &tx, &cancel)
        );
        assert_eq!(offers(&mut rx).len(), 1);
        assert!(notifier.pending().is_none());
    }

    /// A copy that replaces itself is offered the install, not a command.
    #[tokio::test]
    async fn release_binaries_are_offered_the_install_itself() {
        let tmp = tempfile::tempdir().expect("tempdir");
        NoticeState {
            checked_at: tdl_core::unix_time().as_secs(),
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
