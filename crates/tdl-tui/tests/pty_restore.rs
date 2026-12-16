use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tdl_core::AppConfig;
use tdl_engine::{CancelToken, EngineConfig, EngineHandle};
use tdl_protocol::{BackendConfig, GrammersBackend, MtprotoBackend};
use tdl_storage::{SecretBackendMode, SecretStore, StorageHandle, StorageOptions};
use tdl_testkit::{MockChannelSpec, MockTelegramCluster};
use tdl_tui::{
    TerminalGuard, TuiColorMode, TuiConfig, TuiError, TuiTheme, render, run_tui_with_backend,
};
use tempfile::tempdir;

fn run_child(mode: &str) -> ExitCode {
    if mode == "panic" {
        let mut guard = TerminalGuard::enter(true).expect("enter guard");
        let mut app = tdl_tui::TuiApp::new(
            TuiConfig::default(),
            TuiTheme::from_mode(TuiColorMode::Color),
        );
        guard
            .terminal_mut()
            .draw(|f| render(f, &mut app))
            .expect("draw before panic");
        panic!("intentional pty panic for restore verification");
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async move {
        let cluster = MockTelegramCluster::start().await;
        cluster
            .seed_channel(MockChannelSpec::broadcast(
                2001,
                1,
                "Test Channel 测试频道",
                Some("testchannel"),
            ))
            .await;

        let tmp = tempdir().expect("tempdir");
        let data_dir = tmp.path().join("state");
        let storage = StorageHandle::open(StorageOptions::in_data_dir(&data_dir))
            .await
            .expect("open storage");
        let secrets =
            SecretStore::open(&data_dir, SecretBackendMode::EncryptedFileOnly).expect("secrets");
        let app_cfg = AppConfig::default();
        let backend = Arc::new(
            GrammersBackend::connect(
                cluster.build_client_session(),
                BackendConfig {
                    max_lanes_per_dc: app_cfg.pool_size,
                    ..BackendConfig::default()
                },
            )
            .await
            .expect("connect"),
        );
        let mut eng_cfg = EngineConfig::from_app_config(app_cfg).expect("eng_cfg");
        eng_cfg.disk.progress_emit_interval = Duration::ZERO;
        let engine = Arc::new(
            EngineHandle::open(
                eng_cfg,
                storage.clone(),
                secrets,
                Arc::clone(&backend) as Arc<dyn MtprotoBackend>,
                Arc::clone(&backend) as Arc<dyn tdl_protocol::MediaPool>,
            )
            .await
            .expect("open engine"),
        );

        let tui_cfg = TuiConfig {
            tick_rate: Duration::from_millis(50),
            ..TuiConfig::default()
        };
        let cancel = CancelToken::new();

        match run_tui_with_backend(engine, None, None, tui_cfg, cancel).await {
            Ok(exit) => {
                let code = u8::try_from(exit.exit_code()).unwrap_or(1);
                ExitCode::from(code)
            }
            Err(TuiError::NotATty) => ExitCode::from(2),
            Err(err) => {
                eprintln!("run_tui_with_backend failed: {err}");
                ExitCode::from(3)
            }
        }
    })
}

#[cfg(unix)]
fn run_unix_pty_suite() -> ExitCode {
    let exe = std::env::current_exe().expect("current_exe");
    let status = std::process::Command::new("python3")
        .args(["-E", "-B"])
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/pty_restore.py"))
        .arg(exe)
        .status();

    match status {
        Ok(s) if s.success() => ExitCode::SUCCESS,
        Ok(s) => {
            eprintln!("pty_restore python3 driver failed with {s}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("failed to spawn python3 for pty_restore: {err}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    if let Ok(mode) = std::env::var("TDLN_TUI_PTY_CHILD") {
        return run_child(&mode);
    }
    // Expose the whole PTY driver as one test for nextest's libtest discovery.
    if std::env::args_os().any(|arg| arg == "--list") {
        if cfg!(unix) && !std::env::args_os().any(|arg| arg == "--ignored") {
            println!("pty_restore: test");
        }
        return ExitCode::SUCCESS;
    }
    #[cfg(unix)]
    {
        run_unix_pty_suite()
    }
    #[cfg(not(unix))]
    {
        eprintln!("pty_restore: skipping POSIX PTY/termios suite on non-Unix target");
        ExitCode::SUCCESS
    }
}
