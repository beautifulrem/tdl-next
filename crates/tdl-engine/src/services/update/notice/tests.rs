use super::*;

const DAY: u64 = 24 * 60 * 60;
const NOW: u64 = 1_800_000_000;

fn cached(latest: &str) -> NoticeState {
    NoticeState {
        checked_at: NOW,
        latest: Some(latest.to_string()),
        ..NoticeState::default()
    }
}

#[test]
fn only_newer_stable_releases_count() {
    assert!(is_newer_stable("0.1.6", "0.1.7"));
    assert!(is_newer_stable("v0.1.6", "v0.2.0"));
    assert!(is_newer_stable("0.2.0-rc.1", "0.2.0"));
    assert!(!is_newer_stable("0.1.6", "0.1.5"));
    assert!(!is_newer_stable("0.1.6", "0.1.6"));
    assert!(!is_newer_stable("0.1.6", "0.1.7-rc.1"));
    assert!(!is_newer_stable("0.1.6+build.1", "0.1.6+build.2"));
    assert!(!is_newer_stable("dev", "0.1.7"));
    assert!(!is_newer_stable("0.1.6", "nightly"));
    assert!(is_newer_stable("0.1.6", "1.0.0"));
    assert!(!is_newer_stable("1.10.0", "1.9.9"));
}

#[test]
fn checks_run_daily_and_back_off_an_hour_after_a_failure() {
    let fresh = NoticeState::default();
    assert!(fresh.check_due(NOW), "a first run checks");
    let checked = cached("0.1.7");
    assert!(!checked.check_due(NOW + DAY - 1));
    assert!(checked.check_due(NOW + DAY));

    let failed = NoticeState {
        failed_at: NOW,
        ..NoticeState::default()
    };
    assert!(!failed.check_due(NOW + 59 * 60));
    assert!(failed.check_due(NOW + 60 * 60));

    // A clock that moved back does not freeze checks for a day.
    assert!(cached("0.1.7").check_due(NOW - 10));

    // A check another process started a moment ago is left to finish.
    let started = NoticeState {
        started_at: NOW,
        ..NoticeState::default()
    };
    assert!(!started.check_due(NOW + 59));
    assert!(started.check_due(NOW + 60));

    let off = NoticeState {
        disabled: true,
        ..NoticeState::default()
    };
    assert!(!off.check_due(NOW));
}

#[test]
fn a_pending_notice_needs_a_newer_unskipped_unreminded_release() {
    assert_eq!(
        cached("0.1.7").pending("0.1.6", NOW),
        Some(UpdateNotice {
            current: "0.1.6".to_string(),
            latest: "0.1.7".to_string()
        })
    );
    assert_eq!(cached("0.1.5").pending("0.1.6", NOW), None);
    assert_eq!(NoticeState::default().pending("0.1.6", NOW), None);

    let skipped = NoticeState {
        skipped: Some("v0.1.7".to_string()),
        ..cached("0.1.7")
    };
    assert_eq!(skipped.pending("0.1.6", NOW), None, "a turned-down version");
    let newer = NoticeState {
        latest: Some("0.1.8".to_string()),
        ..skipped
    };
    assert!(
        newer.pending("0.1.6", NOW).is_some(),
        "the next release asks again"
    );

    let reminded = NoticeState {
        reminded: Some("0.1.7".to_string()),
        reminded_at: NOW,
        ..cached("0.1.7")
    };
    assert_eq!(reminded.pending("0.1.6", NOW + DAY - 1), None);
    assert!(reminded.pending("0.1.6", NOW + DAY).is_some());

    let off = NoticeState {
        disabled: true,
        ..cached("0.1.7")
    };
    assert_eq!(off.pending("0.1.6", NOW), None);
}

#[test]
fn env_switches_turn_checks_off() {
    assert!(!update_check_disabled_by_env(|_| None));
    for name in [NO_UPDATE_CHECK_ENV, "CI"] {
        for (values, expected) in [
            (&["1", "true", " YeS ", "maybe", "on"][..], true),
            (&["off", "0", "false", " NO ", "", " "][..], false),
        ] {
            for &value in values {
                let disabled = update_check_disabled_by_env(|k| (k == name).then(|| value.into()));
                assert_eq!(disabled, expected, "{name}={value:?}");
            }
        }
    }
    assert!(update_check_disabled_by_env(|k| {
        Some(if k == "CI" { "1" } else { "off" }.into())
    }));
}

#[test]
fn state_round_trips_and_never_creates_the_data_dir() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let path = tmp.path().join(NOTICE_STATE_FILE);
    let state = NoticeState {
        skipped: Some("0.1.7".to_string()),
        ..cached("0.1.8")
    };
    state.save(&path).expect("save");
    assert_eq!(NoticeState::load(&path), state);

    std::fs::write(&path, b"{not json").expect("corrupt");
    assert_eq!(NoticeState::load(&path), NoticeState::default());

    let missing = tmp.path().join("absent").join(NOTICE_STATE_FILE);
    NoticeState::update(&missing, |s| s.checked_at = NOW);
    assert!(!missing.parent().expect("parent").exists());

    // Unknown and missing fields load leniently, for files from other versions.
    std::fs::write(&path, br#"{"latest":"0.2.0","future_field":1}"#).expect("write");
    assert_eq!(NoticeState::load(&path).latest.as_deref(), Some("0.2.0"));
}

#[tokio::test]
async fn skip_confirmation_requires_a_writable_notice_file() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = AppConfig {
        data_dir: tmp.path().to_owned(),
        ..AppConfig::default()
    };
    let notifier = UpdateNotifier::new(app, "0.1.6", InstallChannel::Standalone);
    std::fs::create_dir(notifier.state_path()).expect("non-file");
    assert!(
        notifier
            .clone()
            .skip_and_confirm("v0.1.7".into())
            .await
            .is_err()
    );
    std::fs::remove_dir(notifier.state_path()).expect("clear");
    notifier
        .clone()
        .skip_and_confirm("v0.1.7".into())
        .await
        .expect("remember");
    assert_eq!(notifier.state().skipped.as_deref(), Some("0.1.7"));
}

#[test]
fn the_notifier_remembers_answers_and_respects_the_switch() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = AppConfig {
        data_dir: tmp.path().join("data"),
        ..AppConfig::default()
    };
    let notifier = UpdateNotifier::new(app, "0.1.6", InstallChannel::Standalone);
    notifier.set_enabled(true).expect("creates the data dir");
    NoticeState::update(notifier.state_path(), |s| {
        s.checked_at = tdl_core::unix_time().as_secs();
        s.latest = Some("0.1.7".to_string());
    });
    assert!(!notifier.check_due());
    assert!(notifier.pending().is_some());
    NoticeState::update(notifier.state_path(), |s| s.checked_at = 0);
    assert!(notifier.check_due());
    assert!(NoticeState::claim_check(notifier.state_path()).expect("claim check"));
    assert!(!NoticeState::claim_check(notifier.state_path()).expect("second claim"));
    assert!(!notifier.check_due(), "one check at a time");

    let offer = notifier.pending().expect("pending update");
    assert!(notifier.claim_notice(&offer));
    assert!(!notifier.claim_notice(&offer));
    assert!(notifier.pending().is_none(), "quiet for a day once shown");
    NoticeState::update(notifier.state_path(), |s| s.reminded_at = 0);
    assert!(notifier.pending().is_some());

    notifier.skip("v0.1.7");
    assert!(notifier.pending().is_none());
    NoticeState::update(notifier.state_path(), |s| s.latest = Some("0.1.8".into()));
    assert!(notifier.pending().is_some());

    notifier.set_enabled(false).expect("turn off");
    assert!(notifier.pending().is_none());
    assert!(!notifier.check_due());

    let container = UpdateNotifier::new(
        AppConfig {
            data_dir: tmp.path().join("data"),
            ..AppConfig::default()
        },
        "0.1.6",
        InstallChannel::Container,
    );
    notifier.set_enabled(true).expect("turn on");
    assert!(!container.applies());
    assert!(container.pending().is_none());
    assert!(!container.check_due());
}

#[test]
fn stale_offers_cannot_claim_a_newer_reminder() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let app = AppConfig {
        data_dir: tmp.path().to_owned(),
        ..Default::default()
    };
    let notifier = UpdateNotifier::new(app, "0.1.6", InstallChannel::Standalone);
    cached("0.1.7").save(notifier.state_path()).expect("seed");
    let old = notifier.pending().expect("pending");
    cached("0.1.8")
        .save(notifier.state_path())
        .expect("refresh");
    assert!(!notifier.claim_notice(&old));
    let new = notifier.pending().expect("newer version");
    assert!(notifier.claim_notice(&new));
    assert!(!notifier.claim_notice(&new));
    assert_eq!(notifier.state().reminded.as_deref(), Some("0.1.8"));
}

#[test]
fn concurrent_notice_updates_preserve_all_fields() {
    const CHILD_ENV: &str = "TDLN_NOTICE_LOCK_TEST_CHILD";
    const PATH_ENV: &str = "TDLN_NOTICE_LOCK_TEST_PATH";
    const GATE_ENV: &str = "TDLN_NOTICE_LOCK_TEST_GATE";
    if let Ok(mode) = std::env::var(CHILD_ENV) {
        let path = PathBuf::from(std::env::var_os(PATH_ENV).expect("child path"));
        let gate = PathBuf::from(std::env::var_os(GATE_ENV).expect("child gate"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !gate.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for gate"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        for _ in 0..10 {
            NoticeState::update_if(&path, |state| {
                if mode == "disable" {
                    state.disabled = true;
                } else {
                    state.skipped = Some("0.1.7".to_string());
                }
                true
            })
            .expect("child notice update");
        }
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    for round in 0..5 {
        let path = tmp.path().join(format!("notice-{round}.json"));
        let gate = tmp.path().join(format!("gate-{round}"));
        let children: Vec<_> = ["disable", "skip"]
                .into_iter()
                .map(|mode| {
                    std::process::Command::new(std::env::current_exe().expect("test binary"))
                        .args([
                            "--exact",
                            "services::update::notice::tests::concurrent_notice_updates_preserve_all_fields",
                        ])
                        .env(CHILD_ENV, mode)
                        .env(PATH_ENV, &path)
                        .env(GATE_ENV, &gate)
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn()
                        .expect("spawn notice updater")
                })
                .collect();
        std::fs::write(&gate, b"go").expect("open gate");
        for mut child in children {
            assert!(child.wait().expect("wait notice updater").success());
        }
        let state = NoticeState::load(&path);
        assert!(state.disabled, "disabled update was lost in round {round}");
        assert_eq!(state.skipped.as_deref(), Some("0.1.7"));
    }
}

#[cfg(unix)]
#[test]
fn save_and_set_enabled_reject_symlinks_and_trailing_slashes() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().expect("tempdir");
    let real_dir = tmp.path().join("real");
    std::fs::create_dir(&real_dir).expect("mkdir");
    let sym_dir = tmp.path().join("sym_data");
    symlink(&real_dir, &sym_dir).expect("symlink dir");

    let state = cached("0.1.8");
    let via_sym_dir = sym_dir.join(NOTICE_STATE_FILE);
    assert_eq!(
        state.save(&via_sym_dir).expect_err("symlinked dir").kind(),
        std::io::ErrorKind::InvalidInput
    );
    assert!(!real_dir.join(NOTICE_STATE_FILE).exists());

    let trailing_slash = PathBuf::from(format!("{}/", real_dir.join(NOTICE_STATE_FILE).display()));
    let trailing_dot = real_dir.join(NOTICE_STATE_FILE).join(".");
    for bad in [&trailing_slash, &trailing_dot] {
        assert_eq!(
            state.save(bad).expect_err("invalid target").kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    let sym_dir_slash = PathBuf::from(format!("{}/", sym_dir.display()));
    for bad_dir in [&sym_dir, &sym_dir_slash] {
        let notifier = UpdateNotifier::new(
            AppConfig {
                data_dir: bad_dir.clone(),
                ..AppConfig::default()
            },
            "0.1.6",
            InstallChannel::Standalone,
        );
        assert!(matches!(
            notifier.set_enabled(false),
            Err(EngineError::UnsafePath(_))
        ));
    }

    // A valid data_dir containing a symlinked or directory notice file must also fail with UnsafePath.
    let sym_notice_dir = tmp.path().join("dir_with_sym_notice");
    std::fs::create_dir(&sym_notice_dir).expect("mkdir");
    let victim = tmp.path().join("victim.json");
    std::fs::write(&victim, b"{}").expect("write victim");
    symlink(&victim, sym_notice_dir.join(NOTICE_STATE_FILE)).expect("symlink notice");
    let sym_notifier = UpdateNotifier::new(
        AppConfig {
            data_dir: sym_notice_dir,
            ..AppConfig::default()
        },
        "0.1.6",
        InstallChannel::Standalone,
    );
    assert!(matches!(
        sym_notifier.set_enabled(false),
        Err(EngineError::UnsafePath(_))
    ));

    let dir_notice_dir = tmp.path().join("dir_with_dir_notice");
    std::fs::create_dir_all(dir_notice_dir.join(NOTICE_STATE_FILE)).expect("mkdir notice dir");
    assert_eq!(
        state
            .save(&dir_notice_dir.join(NOTICE_STATE_FILE))
            .expect_err("directory notice")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
    let dir_notifier = UpdateNotifier::new(
        AppConfig {
            data_dir: dir_notice_dir,
            ..AppConfig::default()
        },
        "0.1.6",
        InstallChannel::Standalone,
    );
    assert!(matches!(
        dir_notifier.set_enabled(false),
        Err(EngineError::UnsafePath(_))
    ));

    // A regular file where the notice parent directory should be must fail instead of returning Ok(()).
    let file_as_dir = tmp.path().join("not_a_dir");
    std::fs::write(&file_as_dir, b"x").expect("write file_as_dir");
    assert_eq!(
        state
            .save(&file_as_dir.join(NOTICE_STATE_FILE))
            .expect_err("non-dir parent")
            .kind(),
        std::io::ErrorKind::InvalidInput
    );
}
