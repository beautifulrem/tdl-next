use std::io::{self, IsTerminal};
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::time::Duration;

use serde::Serialize;
use tdl_core::{AppConfig, Namespace};
use tdl_engine::{
    AuthSessionInfo, CancelToken, EngineError, EngineHandle, LoginStepOutcome, QrStepOutcome,
    TdataAccountSelector, format_accounts_json, format_accounts_jsonl, format_accounts_table,
};
use zeroize::Zeroizing;

use crate::cli::{
    AccountArgs, AccountCommands, LoginArgs, LoginTypeArg, LogoutArgs, TableOutputFormat,
};
use crate::commands::{
    interrupted_signal, run_cancellable, shutdown_after_run, spawn_cancel_watcher,
};
use crate::config::{
    BootstrapMode, bootstrap_engine_cancellable, bootstrap_engine_with_reconcile_cancellable,
};
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_stderr_line, write_stdout_json_pretty, write_stdout_jsonl_item,
    write_stdout_line,
};
use crate::prompt::{
    QrTerminalRenderer, prompt_confirm_cancellable, prompt_line_cancellable,
    prompt_password_cancellable, select_tdata_account_cancellable,
};
use crate::style::{Outcome, Paint};

#[derive(Debug, Serialize)]
struct LoginJsonSummary {
    namespace: String,
    user_id: i64,
    username: Option<String>,
    home_dc: i32,
    method: &'static str,
}

pub async fn run_login(
    args: LoginArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let method = if let Some(explicit) = args.login_type {
        explicit
    } else if args.code_alias {
        LoginTypeArg::Code
    } else {
        LoginTypeArg::Desktop
    };

    let cancel = CancelToken::new();
    let local_sig = spawn_cancel_watcher(cancel.clone(), sig_num);
    let boot = bootstrap_engine_cancellable(
        app.clone(),
        BootstrapMode::AllowUnauthenticated,
        true,
        &cancel,
        &local_sig,
    )
    .await?;

    let res: Result<CliExit, CliError> = match boot.engine.ensure_namespace_not_signed_in().await {
        Err(err) => Err(err.into()),
        Ok(()) => match method {
            LoginTypeArg::Desktop => {
                run_login_desktop(&boot.engine, &args, output, &cancel, &local_sig).await
            }
            LoginTypeArg::Code => run_login_code(&boot.engine, output, &cancel, &local_sig).await,
            LoginTypeArg::Qr => run_login_qr(&boot.engine, output, &cancel, &local_sig).await,
        },
    };

    shutdown_after_run(boot, &local_sig, res).await
}

async fn inspect_tdata_blocking(
    desktop: Option<&std::path::Path>,
    passcode: &[u8],
) -> Result<tdl_engine::TdataInspection, EngineError> {
    let path = desktop.map(std::path::Path::to_path_buf);
    let pass = Zeroizing::new(passcode.to_vec());
    tokio::task::spawn_blocking(move || EngineHandle::inspect_tdata(path.as_deref(), &pass))
        .await
        .map_err(|e| EngineError::Io(format!("tdata inspect task panicked: {e}")))?
}

async fn run_login_desktop(
    engine: &EngineHandle,
    args: &LoginArgs,
    output: OutputConfig,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<CliExit, CliError> {
    let mut passcode = Zeroizing::new(args.passcode.clone().unwrap_or_default());
    let inspection = match run_cancellable(
        cancel,
        local_sig,
        inspect_tdata_blocking(args.desktop.as_deref(), passcode.as_bytes()),
    )
    .await
    {
        Ok(insp) => insp,
        Err(CliError::Engine(EngineError::InvalidInput(ref msg)))
            if args.passcode.is_none()
                && io::stdin().is_terminal()
                && msg.contains("wrong passcode") =>
        {
            passcode = prompt_password_cancellable(
                "Enter Telegram Desktop local passcode: ",
                cancel,
                local_sig,
            )
            .await?;
            run_cancellable(
                cancel,
                local_sig,
                inspect_tdata_blocking(args.desktop.as_deref(), passcode.as_bytes()),
            )
            .await?
        }
        Err(err) => return Err(err),
    };

    let selector = if let Some(idx) = args.account_index {
        TdataAccountSelector::ByIndex(idx)
    } else if let Some(uid) = args.user_id {
        TdataAccountSelector::ByUserId(uid)
    } else {
        select_tdata_account_cancellable(&inspection.accounts, cancel, local_sig).await?
    };

    let logout_desktop = if args.logout_desktop {
        true
    } else {
        prompt_confirm_cancellable(
            "Do you want to logout from Desktop client? [y/N]: ",
            cancel,
            local_sig,
        )
        .await?
    };

    let outcome = run_cancellable(
        cancel,
        local_sig,
        engine.import_tdata_account(
            &inspection.tdata_dir,
            passcode.as_bytes(),
            selector,
            logout_desktop,
        ),
    )
    .await?;

    let login_summary = LoginJsonSummary {
        namespace: outcome.session.namespace.to_string(),
        user_id: outcome.session.user_id,
        username: outcome.session.username,
        home_dc: outcome.session.home_dc,
        method: "desktop",
    };
    if output.json {
        write_stdout_json_pretty(&login_summary)?;
    } else if output.jsonl {
        write_stdout_jsonl_item(&login_summary)?;
    } else {
        write_stdout_line(&Paint::stdout(&output).receipt(
            Outcome::Ok,
            &format!("Logged in to namespace '{}'", outcome.session.namespace),
            &[
                format!("user {}", outcome.session.user_id),
                format!("home DC {}", outcome.session.home_dc),
                if outcome.desktop_logged_out {
                    "Telegram Desktop signed out".into()
                } else {
                    String::new()
                },
            ],
        ))?;
    }
    Ok(CliExit::Ok)
}

async fn run_login_code(
    engine: &EngineHandle,
    output: OutputConfig,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<CliExit, CliError> {
    let phone = prompt_line_cancellable("Enter your phone number: ", cancel, local_sig).await?;
    let token = run_cancellable(cancel, local_sig, engine.login_code_start(&phone)).await?;
    let code = prompt_line_cancellable("Enter the login code: ", cancel, local_sig).await?;
    let info = match run_cancellable(cancel, local_sig, engine.login_code_complete(&token, &code))
        .await?
    {
        LoginStepOutcome::Success(info) => info,
        LoginStepOutcome::PasswordRequired(challenge) => {
            if let Some(ref hint) = challenge.hint
                && !hint.is_empty()
            {
                write_stderr_line(&format!("2FA password hint: {hint}"))?;
            }
            let password =
                prompt_password_cancellable("Enter 2FA password: ", cancel, local_sig).await?;
            run_cancellable(
                cancel,
                local_sig,
                engine.login_password(&challenge, password.as_bytes()),
            )
            .await?
        }
    };

    emit_login_summary(&info, "code", output)
}

fn emit_login_summary(
    info: &AuthSessionInfo,
    method: &'static str,
    output: OutputConfig,
) -> Result<CliExit, CliError> {
    let login_summary = LoginJsonSummary {
        namespace: info.namespace.to_string(),
        user_id: info.user_id,
        username: info.username.clone(),
        home_dc: info.home_dc,
        method,
    };
    if output.json {
        write_stdout_json_pretty(&login_summary)?;
    } else if output.jsonl {
        write_stdout_jsonl_item(&login_summary)?;
    } else {
        write_stdout_line(
            &Paint::stdout(&output).receipt(
                Outcome::Ok,
                &format!("Logged in to namespace '{}'", info.namespace),
                &[
                    format!("user {}", info.user_id),
                    info.username
                        .as_deref()
                        .map(|u| format!("@{u}"))
                        .unwrap_or_default(),
                    format!("home DC {}", info.home_dc),
                ],
            ),
        )?;
    }
    Ok(CliExit::Ok)
}

async fn run_login_qr(
    engine: &EngineHandle,
    output: OutputConfig,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<CliExit, CliError> {
    let mut qr = QrTerminalRenderer::new(io::stderr().is_terminal());
    let mut started = false;

    let info = loop {
        if cancel.is_cancelled() {
            qr.clear();
            if let Some(sig) = interrupted_signal(local_sig) {
                return Err(CliError::Signal(sig));
            }
            return Err(CliError::Engine(EngineError::Canceled));
        }

        let step_res = if !started {
            started = true;
            run_cancellable(cancel, local_sig, engine.login_qr_start(&[])).await
        } else {
            run_cancellable(cancel, local_sig, engine.login_qr_step(&[])).await
        };
        let step = match step_res {
            Ok(s) => s,
            Err(err) => {
                qr.clear();
                return Err(err);
            }
        };

        match step {
            QrStepOutcome::Token { login_url, .. } => {
                qr.render_url(&login_url)?;
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        qr.clear();
                        if let Some(sig) = interrupted_signal(local_sig) {
                            return Err(CliError::Signal(sig));
                        }
                        return Err(CliError::Engine(EngineError::Canceled));
                    }
                    () = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
            }
            QrStepOutcome::PasswordRequired(challenge) => {
                qr.clear();
                if let Some(ref hint) = challenge.hint
                    && !hint.is_empty()
                {
                    write_stderr_line(&format!("2FA password hint: {hint}"))?;
                }
                let password =
                    prompt_password_cancellable("Enter 2FA password: ", cancel, local_sig).await?;
                break run_cancellable(
                    cancel,
                    local_sig,
                    engine.login_password(&challenge, password.as_bytes()),
                )
                .await?;
            }
            QrStepOutcome::Success(info) => {
                qr.clear();
                break info;
            }
        }
    };

    emit_login_summary(&info, "qr", output)
}

pub async fn run_account(
    args: AccountArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    match args.command {
        AccountCommands::Ls(ls_args) => {
            let cancel = CancelToken::new();
            let local_sig = spawn_cancel_watcher(cancel.clone(), sig_num);
            let boot = bootstrap_engine_with_reconcile_cancellable(
                app,
                BootstrapMode::AllowUnauthenticated,
                true,
                false,
                &cancel,
                &local_sig,
            )
            .await?;
            let res = run_cancellable(&cancel, &local_sig, boot.engine.list_accounts()).await;
            let accounts = shutdown_after_run(boot, &local_sig, res).await?;

            let fmt = if output.json {
                TableOutputFormat::Json
            } else if output.jsonl {
                TableOutputFormat::Jsonl
            } else {
                ls_args.output
            };

            let rendered = match fmt {
                TableOutputFormat::Table => format_accounts_table(&accounts),
                TableOutputFormat::Json => format_accounts_json(&accounts)?,
                TableOutputFormat::Jsonl => format_accounts_jsonl(&accounts)?,
            };
            if !rendered.is_empty() {
                if rendered.ends_with('\n') {
                    crate::output::write_stdout_str(&rendered)?;
                } else {
                    write_stdout_line(&rendered)?;
                }
            }
            Ok(CliExit::Ok)
        }
        AccountCommands::Logout(logout_args) => run_logout(logout_args, app, output, sig_num).await,
    }
}

pub async fn run_logout(
    args: LogoutArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let target_ns = args.namespace.as_deref().map(Namespace::new).transpose()?;

    // Bind the engine to the logout target so the session is revoked remotely
    // (remote auth.logOut only runs for the engine's bound namespace).
    let mut app = app;
    if let Some(ns) = &target_ns {
        app.namespace = ns.clone();
    }

    let cancel = CancelToken::new();
    let local_sig = spawn_cancel_watcher(cancel.clone(), sig_num);
    let boot = bootstrap_engine_cancellable(
        app,
        BootstrapMode::AllowUnauthenticated,
        true,
        &cancel,
        &local_sig,
    )
    .await?;
    let res = run_cancellable(&cancel, &local_sig, boot.engine.logout(None)).await;
    let summary = shutdown_after_run(boot, &local_sig, res).await?;

    if output.json {
        write_stdout_json_pretty(&summary)?;
    } else if output.jsonl {
        write_stdout_jsonl_item(&summary)?;
    } else {
        write_stdout_line(&Paint::stdout(&output).receipt(
            Outcome::Ok,
            &format!("Logged out of namespace '{}'", summary.namespace),
            &[
                if summary.remote_logged_out {
                    "Telegram session ended".into()
                } else {
                    "local only".into()
                },
                if summary.local_purged {
                    "local data removed".into()
                } else {
                    String::new()
                },
            ],
        ))?;
    }
    Ok(CliExit::Ok)
}
