//! The update notice after a command.
//!
//! On an interactive terminal, a command that knows of a newer stable release (from the
//! daily check cached in the data directory) says so once it is done. A standalone binary
//! asks whether to update in place; anything a package manager installed shows that
//! manager's command instead.
//!
//! The daily check itself runs in a detached `tdln` child process, so it never delays the
//! command, its output, or its exit code, however quick the command or slow the network.
//! Its answer is cached and shown from the next run on.

use std::io::{self, IsTerminal, Read as _, Write as _};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicI32;

use serde::{Deserialize, Serialize};
use tdl_core::ProxyConfig;
use zeroize::Zeroizing;

use tdl_core::AppConfig;
use tdl_engine::{
    CancelToken, InstallChannel, UpdateNotice, UpdateNotifier, UpdateRoute, detect_install_channel,
    update_check_disabled_by_env,
};

use crate::cli::{
    AccountArgs, AccountCommands, ChatArgs, ChatCommands, Commands, TableOutputFormat, UpdateArgs,
};
use crate::commands::spawn_cancel_watcher;
use crate::exit_code::CliExit;
use crate::output::{OutputConfig, write_stderr_line};
use crate::prompt::prompt_line_cancellable;
use crate::style::{Ink, Paint};

/// Why a run stays quiet about updates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Quiet {
    /// `update`, `tui` (it has its own banner), `dl --serve`, and the local-only commands.
    Command,
    /// `--json` / `--jsonl`: scripts read the output.
    Json,
    /// A pipe or file on stdin, stdout or stderr.
    NotInteractive,
    /// `TDLN_NO_UPDATE_CHECK` or `CI`.
    Env,
}

/// Whether `cmd` may end with an update notice.
pub(crate) fn command_allows_notice(cmd: &Commands) -> bool {
    match cmd {
        // `ls -o json|jsonl` is output for a script, like the global `--json`.
        Commands::Account(AccountArgs {
            command: AccountCommands::Ls(ls),
        }) => ls.format.output == TableOutputFormat::Table,
        Commands::Chat(ChatArgs {
            command: ChatCommands::Ls(ls),
        }) => ls.format.output == TableOutputFormat::Table,
        Commands::Login(_)
        | Commands::Account(_)
        | Commands::Logout(_)
        | Commands::Upload(_)
        | Commands::Forward(_)
        | Commands::Chat(_)
        | Commands::Backup(_)
        | Commands::Recover(_)
        | Commands::Doctor(_) => true,
        #[cfg(feature = "serve")]
        Commands::Download(args) => !args.serve,
        #[cfg(not(feature = "serve"))]
        Commands::Download(_) => true,
        Commands::Update(_)
        | Commands::Version(_)
        | Commands::Completion(_)
        | Commands::Extension(_)
        | Commands::External(_) => false,
        #[cfg(feature = "tui")]
        Commands::Tui(_) => false,
    }
}

/// The reason this run shows no notice, or `None` when it may show one.
pub(crate) fn quiet_reason<F>(
    command_allows: bool,
    output: &OutputConfig,
    stdin_is_tty: bool,
    get_env: F,
) -> Option<Quiet>
where
    F: Fn(&str) -> Option<String>,
{
    if !command_allows {
        Some(Quiet::Command)
    } else if output.json || output.jsonl {
        Some(Quiet::Json)
    } else if !(stdin_is_tty && output.stdout_is_tty && output.stderr_is_tty) {
        Some(Quiet::NotInteractive)
    } else if update_check_disabled_by_env(get_env) {
        Some(Quiet::Env)
    } else {
        None
    }
}

/// How the running binary was installed.
fn current_channel() -> InstallChannel {
    let exe = std::env::current_exe()
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .unwrap_or_else(|_| PathBuf::from("tdln"));
    detect_install_channel(&exe, |k| std::env::var(k).ok())
}

/// Async wrapper around [`current_channel`] so `current_exe` + `canonicalize` stay off Tokio workers.
pub(crate) async fn current_channel_async() -> InstallChannel {
    tokio::task::spawn_blocking(current_channel)
        .await
        .unwrap_or(InstallChannel::Standalone)
}

/// A command's pending update notice.
pub(crate) struct NoticeRun {
    pending_at_start: Option<UpdateNotice>,
    notifier: UpdateNotifier,
    app: AppConfig,
    output: OutputConfig,
    check_child: Option<Child>,
}

impl NoticeRun {
    /// Starts the notice for a command about to run with `app`: refreshes the cached check in
    /// the background when it is a day old. `None` when this run stays quiet.
    pub(crate) async fn start(
        cmd: &Commands,
        output: &OutputConfig,
        app: &AppConfig,
    ) -> Option<Self> {
        let env = |k: &str| std::env::var(k).ok();
        if quiet_reason(
            command_allows_notice(cmd),
            output,
            io::stdin().is_terminal(),
            env,
        )
        .is_some()
        {
            return None;
        }
        let app_owned = app.clone();
        let output_copy = *output;
        tokio::task::spawn_blocking(move || {
            let notifier = UpdateNotifier::new(
                app_owned.clone(),
                env!("CARGO_PKG_VERSION"),
                current_channel(),
            );
            if !notifier.applies() {
                return None;
            }
            let state = notifier.state();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let pending_at_start = state.pending(notifier.current(), now);
            let check_child = if state.check_due(now) {
                spawn_check(&app_owned, &notifier)
            } else {
                None
            };
            Some(Self {
                pending_at_start,
                notifier,
                app: app_owned,
                output: output_copy,
                check_child,
            })
        })
        .await
        .ok()
        .flatten()
    }

    /// Shows the notice, if one is due, after a command that ended with `code`. Nothing here
    /// changes `code`: a declined, interrupted or failed update leaves it as it was.
    pub(crate) async fn finish(mut self, code: CliExit) {
        // Reap the detached check child non-blockingly if it already finished during this command.
        if let Some(child) = self.check_child.as_mut() {
            let _ = child.try_wait();
        }
        if matches!(code, CliExit::SigHup | CliExit::SigInt | CliExit::SigTerm) {
            return;
        }
        let Some(pending_at_start) = &self.pending_at_start else {
            return;
        };
        let notifier = self.notifier.clone();
        let current_pending = tokio::task::spawn_blocking(move || notifier.pending())
            .await
            .ok()
            .flatten();
        let Some(notice) = current_pending.filter(|notice| notice == pending_at_start) else {
            return;
        };
        let paint = Paint::stderr(&self.output);
        match self.notifier.route(&notice) {
            UpdateRoute::SelfUpdate => self.ask(&paint, &notice).await,
            UpdateRoute::Command(cmd) => {
                for line in notice_lines(&paint, &notice, Some(&cmd)) {
                    let _ = write_stderr_line(&line);
                }
                let notifier = self.notifier;
                let latest = notice.latest;
                let _ = tokio::task::spawn_blocking(move || notifier.remind_later(&latest)).await;
            }
            UpdateRoute::Silent => {}
        }
    }

    async fn ask(self, paint: &Paint, notice: &UpdateNotice) {
        for line in notice_lines(paint, notice, None) {
            let _ = write_stderr_line(&line);
        }
        let cancel = CancelToken::new();
        let (sig_num, _guard) = spawn_cancel_watcher(cancel.clone(), Arc::new(AtomicI32::new(0)));
        let answer = prompt_line_cancellable(&prompt_text(paint), &cancel, &sig_num).await;
        drop(_guard);
        match answer.as_deref().map(|a| a.trim().to_ascii_lowercase()) {
            Ok(a) if a == "y" || a == "yes" => self.update(paint, notice).await,
            Ok(a) if a == "n" || a == "no" => {
                let notifier = self.notifier;
                let latest = notice.latest.clone();
                let _ = tokio::task::spawn_blocking(move || notifier.skip(&latest)).await;
                let _ = write_stderr_line(&paint.ink(
                    &format!(
                        "  Not asking about {} again · tdln update installs it any time",
                        notice.latest
                    ),
                    Ink::Dim,
                ));
            }
            // Enter, or a line typed ahead for the shell: only an explicit `n` skips a
            // release for good, so anything else asks again tomorrow.
            Ok(_) => {
                let notifier = self.notifier;
                let latest = notice.latest.clone();
                let _ = tokio::task::spawn_blocking(move || notifier.remind_later(&latest)).await;
                let _ = write_stderr_line(&paint.ink(
                    "  Asking again tomorrow · tdln update installs it any time",
                    Ink::Dim,
                ));
            }
            // End of input or Ctrl-C: no answer, so ask again tomorrow.
            Err(_) => {
                let notifier = self.notifier;
                let latest = notice.latest.clone();
                let _ = tokio::task::spawn_blocking(move || notifier.remind_later(&latest)).await;
            }
        }
    }

    async fn update(self, paint: &Paint, notice: &UpdateNotice) {
        let app = app_for_update(&self.app);
        let args = UpdateArgs {
            yes: true,
            dry_run: false,
            version: Some(notice.latest.clone()),
            force: false,
            notify: None,
        };
        let sig_num = Arc::new(AtomicI32::new(0));
        if let Err(err) = crate::commands::update::run(args, app, self.output, sig_num).await {
            let notifier = self.notifier;
            let latest = notice.latest.clone();
            let _ = tokio::task::spawn_blocking(move || notifier.remind_later(&latest)).await;
            let msg = tdl_core::text::sanitize_single_line(&err.to_string());
            let _ = write_stderr_line(&format!(
                "{} {msg}{}",
                paint.ink("error:", Ink::Err),
                paint.ink(" · tdln update tries again", Ink::Dim)
            ));
        }
    }
}

/// Set on the detached child that runs the daily check; never meant for users.
pub(crate) const CHECK_CHILD_ENV: &str = "TDLN_UPDATE_CHECK_CHILD";

/// What the check child needs from the command's configuration: where to cache the answer
/// and how to reach GitHub. Sent over the child's stdin, never its arguments or environment.
#[derive(Debug, Serialize, Deserialize)]
struct CheckRequest {
    data_dir: PathBuf,
    proxy: ProxyConfig,
    custom_ca_pem_path: Option<PathBuf>,
    update_base_url: Option<String>,
}

impl CheckRequest {
    fn from_app(app: &AppConfig) -> Self {
        let mut proxy = app.proxy.clone();
        // When `custom_ca_pem_path` is carried separately, omit the in-memory PEM bytes so
        // multi-certificate bundles never overflow the child's stdin buffer; `build_update_http_client`
        // reads `custom_ca_pem_path` from disk.
        if app.custom_ca_pem_path.is_some()
            && let ProxyConfig::HttpConnect { custom_ca_pem, .. } = &mut proxy
        {
            *custom_ca_pem = None;
        }
        Self {
            data_dir: app.data_dir.clone(),
            proxy,
            custom_ca_pem_path: app.custom_ca_pem_path.clone(),
            update_base_url: app.update_base_url.clone(),
        }
    }

    fn into_app(self) -> AppConfig {
        AppConfig {
            data_dir: self.data_dir,
            proxy: self.proxy,
            custom_ca_pem_path: self.custom_ca_pem_path,
            update_base_url: self.update_base_url,
            ..AppConfig::default()
        }
    }
}

/// Returns a clone of `app` suitable for update checks/applies, avoiding routing custom
/// (e.g. loopback) `TDLN_UPDATE_BASE_URL` endpoints through an auto-detected system proxy.
pub(crate) fn app_for_update(app: &AppConfig) -> AppConfig {
    let mut cfg = app.clone();
    if cfg.update_base_url.is_some() && crate::system_proxy::active().is_some() {
        cfg.proxy = ProxyConfig::Direct;
    }
    cfg
}

/// Starts the daily check in a detached copy of this binary with no terminal attached: in
/// its own process group, so `Ctrl-C` at the shell never reaches it, and with null stdio, so
/// nothing waits on it.
fn spawn_check(app: &AppConfig, notifier: &UpdateNotifier) -> Option<Child> {
    let exe = std::env::current_exe().ok()?;
    let check_app = app_for_update(app);
    let request = Zeroizing::new(serde_json::to_vec(&CheckRequest::from_app(&check_app)).ok()?);
    let mut cmd = Command::new(exe);
    cmd.env(CHECK_CHILD_ENV, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let mut child = cmd.spawn().ok()?;
    // Persist `started_at` before closing the child's stdin so `run_check_child` blocks on
    // `stdin.read_to_end` and cannot race its `refresh()` write against `mark_check_started()`.
    notifier.mark_check_started();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(&request);
    }
    Some(child)
}

/// The body of the check child: reads its [`CheckRequest`] from stdin, asks GitHub for the
/// latest stable release, and caches the answer. Prints nothing.
pub(crate) async fn run_check_child() {
    // Outlive a closing terminal: with a handler registered, SIGHUP no longer ends the check.
    #[cfg(unix)]
    let _hangup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup());
    let read = tokio::task::spawn_blocking(|| {
        let mut buf = Zeroizing::new(Vec::new());
        io::stdin()
            .take(64 * 1024)
            .read_to_end(&mut buf)
            .map(|_| buf)
    })
    .await;
    let Ok(Ok(bytes)) = read else {
        return;
    };
    let Ok(request) = serde_json::from_slice::<CheckRequest>(&bytes) else {
        return;
    };
    let notifier = UpdateNotifier::new(
        request.into_app(),
        env!("CARGO_PKG_VERSION"),
        InstallChannel::Standalone,
    );
    notifier.refresh(&CancelToken::new()).await;
}

/// The notice block: a headline, then the channel's update command (when `tdln` cannot
/// update itself) and the release notes, as right-aligned dim keys on a color terminal and
/// `Key: value` lines otherwise.
pub(crate) fn notice_lines(
    paint: &Paint,
    notice: &UpdateNotice,
    command: Option<&str>,
) -> Vec<String> {
    let mut head = String::new();
    if paint.color {
        head.push_str(&paint.ink("↑", Ink::Accent));
        head.push(' ');
    }
    head.push_str(&paint.ink(&format!("tdln {} is available", notice.latest), Ink::Bold));
    head.push_str(&paint.ink(&format!(" · you have {}", notice.current), Ink::Dim));

    let url = notice.release_url();
    let mut fields: Vec<(&str, String, Ink)> = Vec::new();
    if let Some(cmd) = command {
        fields.push(("Update with", cmd.to_string(), Ink::Key));
    }
    fields.push(("Release notes", url, Ink::Accent));
    let key_width = fields
        .iter()
        .map(|(k, _, _)| k.chars().count())
        .max()
        .unwrap_or(0);

    let mut lines = vec![String::new(), head];
    for (key, value, ink) in fields {
        lines.push(if paint.color {
            let pad = " ".repeat(key_width - key.chars().count());
            format!(
                "  {pad}{}  {}",
                paint.ink(key, Ink::Dim),
                paint.ink(&value, ink)
            )
        } else {
            format!("  {key}: {value}")
        });
    }
    lines
}

/// `  Update now? [y/N] `, with the question bold and the choices dim on a color terminal.
pub(crate) fn prompt_text(paint: &Paint) -> String {
    format!(
        "  {} {} ",
        paint.ink("Update now?", Ink::Bold),
        paint.ink("[y/N]", Ink::Dim)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tty() -> OutputConfig {
        OutputConfig::detect_with(false, false, false, true, true, |_| None)
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn notice() -> UpdateNotice {
        UpdateNotice {
            current: "0.1.6".to_string(),
            latest: "0.1.7".to_string(),
        }
    }

    #[tokio::test]
    async fn a_release_discovered_mid_command_waits_for_the_next_run() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let app = AppConfig {
            data_dir: tmp.path().to_path_buf(),
            ..AppConfig::default()
        };
        let notifier = UpdateNotifier::new(app.clone(), "0.1.6", InstallChannel::Source);
        let path = notifier.state_path().to_path_buf();
        let run = NoticeRun {
            pending_at_start: notifier.pending(),
            notifier,
            app: app.clone(),
            output: tty(),
            check_child: None,
        };
        tdl_engine::NoticeState::update(&path, |state| state.latest = Some("0.1.7".into()));
        run.finish(CliExit::Ok).await;
        assert!(tdl_engine::NoticeState::load(&path).reminded.is_none());

        let notifier = UpdateNotifier::new(app.clone(), "0.1.6", InstallChannel::Source);
        let next = NoticeRun {
            pending_at_start: notifier.pending(),
            notifier,
            app,
            output: tty(),
            check_child: None,
        };
        next.finish(CliExit::Ok).await;
        assert_eq!(
            tdl_engine::NoticeState::load(&path).reminded.as_deref(),
            Some("0.1.7")
        );
    }

    #[test]
    fn notices_need_an_eligible_command_on_an_interactive_terminal() {
        assert_eq!(quiet_reason(true, &tty(), true, no_env), None);
        assert_eq!(
            quiet_reason(false, &tty(), true, no_env),
            Some(Quiet::Command)
        );

        let json = OutputConfig::detect_with(true, false, false, true, true, |_| None);
        assert_eq!(quiet_reason(true, &json, true, no_env), Some(Quiet::Json));
        let jsonl = OutputConfig::detect_with(false, true, false, true, true, |_| None);
        assert_eq!(quiet_reason(true, &jsonl, true, no_env), Some(Quiet::Json));

        for (stdout, stderr, stdin) in [
            (false, true, true),
            (true, false, true),
            (true, true, false),
        ] {
            let out = OutputConfig::detect_with(false, false, false, stdout, stderr, |_| None);
            assert_eq!(
                quiet_reason(true, &out, stdin, no_env),
                Some(Quiet::NotInteractive),
                "stdout={stdout} stderr={stderr} stdin={stdin}"
            );
        }

        assert_eq!(
            quiet_reason(true, &tty(), true, |k| (k == "CI")
                .then(|| "true".to_string())),
            Some(Quiet::Env)
        );
        assert_eq!(
            quiet_reason(true, &tty(), true, |k| {
                (k == "TDLN_NO_UPDATE_CHECK").then(|| "1".to_string())
            }),
            Some(Quiet::Env)
        );
        // NO_COLOR only drops the color; the notice still shows.
        let plain = OutputConfig::detect_with(false, false, true, true, true, |_| None);
        assert_eq!(quiet_reason(true, &plain, true, no_env), None);
    }

    #[test]
    fn only_commands_with_a_result_to_read_end_with_a_notice() {
        use clap::Parser;
        let parse = |args: &[&str]| {
            crate::cli::Cli::try_parse_from(args)
                .expect("parse")
                .command
        };
        for args in [
            &["tdln", "account", "ls"][..],
            &["tdln", "chat", "ls"],
            &["tdln", "doctor"],
            &["tdln", "dl", "-u", "https://t.me/c/1/2"],
        ] {
            assert!(command_allows_notice(&parse(args)), "{args:?}");
        }
        for args in [
            &["tdln", "update"][..],
            &["tdln", "update", "--dry-run"],
            &["tdln", "version"],
            &["tdln", "completion", "zsh"],
            &["tdln", "extension", "list"],
            &["tdln", "account", "ls", "-o", "json"],
            &["tdln", "chat", "ls", "--output", "jsonl"],
        ] {
            assert!(!command_allows_notice(&parse(args)), "{args:?}");
        }
        #[cfg(feature = "serve")]
        assert!(!command_allows_notice(&parse(&[
            "tdln",
            "dl",
            "-u",
            "https://t.me/c/1/2",
            "--serve"
        ])));
        #[cfg(feature = "tui")]
        assert!(!command_allows_notice(&parse(&["tdln", "tui"])));
    }

    #[test]
    fn the_check_child_gets_only_what_the_check_needs() {
        let app = AppConfig {
            data_dir: PathBuf::from("/data"),
            proxy: ProxyConfig::from_url("socks5://127.0.0.1:6153").expect("proxy"),
            update_base_url: Some("http://127.0.0.1:9".to_string()),
            app_profile: tdl_core::AppProfile::custom(12_345, "0123456789abcdef0123456789abcdef")
                .expect("profile"),
            ..AppConfig::default()
        };
        let wire = serde_json::to_string(&CheckRequest::from_app(&app)).expect("json");
        assert!(
            !wire.contains("0123456789abcdef"),
            "no API credentials: {wire}"
        );
        let back = serde_json::from_str::<CheckRequest>(&wire)
            .expect("parse")
            .into_app();
        assert_eq!(back.data_dir, app.data_dir);
        assert_eq!(back.proxy, app.proxy);
        assert_eq!(back.update_base_url, app.update_base_url);
        assert_eq!(back.app_profile, AppConfig::default().app_profile);
    }

    #[test]
    fn check_request_strips_in_memory_proxy_ca_when_path_is_set() {
        let big_pem = vec![b'-'; 32 * 1024];
        let http_proxy = ProxyConfig::HttpConnect {
            host: "127.0.0.1".into(),
            port: 8443,
            username: None,
            password: None,
            tls: true,
            tls_verify: true,
            custom_ca_pem: Some(big_pem.clone()),
        };

        let with_path = AppConfig {
            data_dir: PathBuf::from("/data"),
            proxy: http_proxy.clone(),
            custom_ca_pem_path: Some(PathBuf::from("/etc/ssl/corp.pem")),
            ..AppConfig::default()
        };
        let wire = serde_json::to_string(&CheckRequest::from_app(&with_path)).expect("json");
        assert!(
            wire.len() < 1024,
            "path-backed CA must not expand stdin JSON: len={}",
            wire.len()
        );
        let restored = serde_json::from_str::<CheckRequest>(&wire)
            .expect("parse")
            .into_app();
        assert_eq!(restored.custom_ca_pem_path, with_path.custom_ca_pem_path);
        assert!(matches!(
            restored.proxy,
            ProxyConfig::HttpConnect {
                custom_ca_pem: None,
                ..
            }
        ));

        let without_path = AppConfig {
            data_dir: PathBuf::from("/data"),
            proxy: http_proxy,
            custom_ca_pem_path: None,
            ..AppConfig::default()
        };
        let preserved = CheckRequest::from_app(&without_path).into_app();
        assert!(matches!(
            preserved.proxy,
            ProxyConfig::HttpConnect {
                custom_ca_pem: Some(ref pem),
                ..
            } if pem == &big_pem
        ));
    }

    #[test]
    fn plain_notices_read_as_key_value_lines() {
        let plain = Paint::new(false);
        assert_eq!(
            notice_lines(&plain, &notice(), Some("npm install -g tdl-next@latest")),
            vec![
                String::new(),
                "tdln 0.1.7 is available · you have 0.1.6".to_string(),
                "  Update with: npm install -g tdl-next@latest".to_string(),
                "  Release notes: https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.7"
                    .to_string(),
            ]
        );
        assert_eq!(
            notice_lines(&plain, &notice(), None)[2],
            "  Release notes: https://github.com/beautifulrem/tdl-next/releases/tag/v0.1.7"
        );
        assert_eq!(prompt_text(&plain), "  Update now? [y/N] ");
    }

    #[test]
    fn color_notices_lead_with_a_glyph_and_align_their_keys() {
        let color = Paint {
            color: true,
            truecolor: false,
        };
        let lines = notice_lines(&color, &notice(), Some("cargo install tdl-cli"));
        assert!(lines[1].starts_with("\x1b[36m↑\x1b[0m \x1b[1mtdln 0.1.7 is available"));
        assert!(
            lines[2].starts_with("    \x1b[2mUpdate with\x1b[0m  \x1b[1;36mcargo install"),
            "{:?}",
            lines[2]
        );
        assert!(lines[3].starts_with("  \x1b[2mRelease notes\x1b[0m  "));
    }
}
