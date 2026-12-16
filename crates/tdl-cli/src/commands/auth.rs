use std::io::{self, IsTerminal};
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::time::Duration;

use serde::Serialize;
use tdl_core::{AppConfig, Namespace};
use tdl_engine::{
    AuthSessionInfo, CancelToken, EngineError, EngineHandle, LoginStepOutcome, QrStepOutcome,
    TdataAccountSelector, TwoFactorChallenge, format_accounts_json, format_accounts_jsonl,
    format_accounts_table,
};
use zeroize::Zeroizing;

use crate::cancel::{OnCancel, cancel_error, finish_command, spawn_cancel_watcher};
use crate::cli::{
    AccountArgs, AccountCommands, LoginArgs, LoginTypeArg, LogoutArgs, TableOutputFormat,
};
use crate::commands::{run_bootstrapped, run_session, write_rendered_output};
use crate::config::BootstrapPreset;
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stderr_line, write_stdout_line};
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

pub(super) async fn run_login(
    mut args: LoginArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let passcode = args.passcode.take().map(Zeroizing::new);
    let method = if let Some(explicit) = args.login_type {
        explicit
    } else if args.code_alias {
        LoginTypeArg::Code
    } else {
        LoginTypeArg::Desktop
    };

    if method != LoginTypeArg::Desktop
        && (args.desktop.is_some()
            || passcode.is_some()
            || args.account_index.is_some()
            || args.user_id.is_some()
            || args.logout_desktop)
    {
        return Err(CliError::Usage(
            "desktop-only options (--desktop, --passcode, --account-index, --user-id, --logout-desktop) require -T desktop"
                .to_string(),
        ));
    }

    run_session(
        app,
        BootstrapPreset::Login,
        sig_num,
        |engine, _, cancel, local_sig| async move {
            OnCancel::Drop
                .run(&cancel, &local_sig, engine.ensure_namespace_not_signed_in())
                .await?;
            match method {
                LoginTypeArg::Desktop => {
                    run_login_desktop(&engine, args, passcode, output, &cancel, &local_sig).await
                }
                LoginTypeArg::Code => run_login_code(&engine, output, &cancel, &local_sig).await,
                LoginTypeArg::Qr => run_login_qr(&engine, output, &cancel, &local_sig).await,
            }
        },
    )
    .await
}

async fn inspect_tdata_cancellable(
    desktop: Option<&std::path::Path>,
    passcode: &[u8],
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<tdl_engine::TdataInspection, CliError> {
    let path = desktop.map(std::path::Path::to_path_buf);
    let pass = Zeroizing::new(passcode.to_vec());
    OnCancel::Drop
        .run(cancel, local_sig, async move {
            tokio::task::spawn_blocking(move || tdl_engine::inspect_tdata(path.as_deref(), &pass))
                .await
                .map_err(|e| EngineError::Io(format!("tdata inspect task panicked: {e}")))?
        })
        .await
}

async fn run_login_desktop(
    engine: &EngineHandle,
    args: LoginArgs,
    passcode_arg: Option<Zeroizing<String>>,
    output: OutputConfig,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<CliExit, CliError> {
    let explicit_passcode = passcode_arg.is_some();
    let mut passcode = passcode_arg.unwrap_or_else(|| Zeroizing::new(String::new()));
    let inspection = match inspect_tdata_cancellable(
        args.desktop.as_deref(),
        passcode.as_bytes(),
        cancel,
        local_sig,
    )
    .await
    {
        Ok(insp) => insp,
        Err(CliError::Engine(EngineError::InvalidInput(ref msg)))
            if !explicit_passcode
                && io::stdin().is_terminal()
                && msg.contains("wrong passcode") =>
        {
            passcode = prompt_password_cancellable(
                "Enter Telegram Desktop local passcode: ",
                cancel,
                local_sig,
            )
            .await?;
            inspect_tdata_cancellable(
                args.desktop.as_deref(),
                passcode.as_bytes(),
                cancel,
                local_sig,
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

    let (account_index, user_id) = match selector {
        TdataAccountSelector::ByIndex(idx) => (Some(idx), None),
        TdataAccountSelector::ByUserId(uid) => (None, Some(uid)),
        TdataAccountSelector::SingleOrFirst => (None, None),
    };
    let options = tdl_engine::TdataImportOptions {
        passcode,
        account_index,
        user_id,
        logout_desktop,
        ..Default::default()
    };
    let import = engine.import_inspected_tdata(options, inspection);
    let outcome = OnCancel::Drop.run(cancel, local_sig, import).await?;

    let note = if outcome.desktop_logged_out {
        "Telegram Desktop signed out"
    } else {
        ""
    };
    emit_login_summary(&outcome.session, "desktop", note, output)
}

async fn run_login_code(
    engine: &EngineHandle,
    output: OutputConfig,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<CliExit, CliError> {
    let phone = prompt_line_cancellable("Enter your phone number: ", cancel, local_sig).await?;
    let token = OnCancel::Drop
        .run(cancel, local_sig, engine.login_code_start(&phone))
        .await?;
    let code = crate::prompt::prompt_zeroizing_line_cancellable(
        "Enter the login code: ",
        cancel,
        local_sig,
    )
    .await?;
    let info = match OnCancel::Drop
        .run(cancel, local_sig, engine.login_code_complete(&token, &code))
        .await?
    {
        LoginStepOutcome::Success(info) => info,
        LoginStepOutcome::PasswordRequired(challenge) => {
            login_with_password(engine, &challenge, cancel, local_sig).await?
        }
    };

    emit_login_summary(&info, "code", "", output)
}

/// Shows the account's 2FA hint, asks for the password, and completes the login with it.
async fn login_with_password(
    engine: &EngineHandle,
    challenge: &TwoFactorChallenge,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<AuthSessionInfo, CliError> {
    if let Some(hint) = challenge.hint.as_deref().filter(|h| !h.is_empty()) {
        write_stderr_line(&format!(
            "2FA password hint: {}",
            tdl_core::text::sanitize_single_line(hint)
        ))?;
    }
    let password = prompt_password_cancellable("Enter 2FA password: ", cancel, local_sig).await?;
    OnCancel::Drop
        .run(
            cancel,
            local_sig,
            engine.login_password(challenge, password.as_bytes()),
        )
        .await
}

/// Prints the login result: the JSON summary, or a receipt line with `note` as its last
/// detail (empty for none).
fn emit_login_summary(
    info: &AuthSessionInfo,
    method: &'static str,
    note: &str,
    output: OutputConfig,
) -> Result<CliExit, CliError> {
    let login_summary = LoginJsonSummary {
        namespace: info.namespace.to_string(),
        user_id: info.user_id,
        username: info.username.clone(),
        home_dc: info.home_dc,
        method,
    };
    if output.json || output.jsonl {
        write_json(&output, &login_summary)?;
    } else {
        write_stdout_line(
            &Paint::stdout(&output).receipt(
                Outcome::Ok,
                &format!("Logged in to namespace '{}'", info.namespace),
                &[
                    format!("user {}", info.user_id),
                    info.username
                        .as_deref()
                        .map(|u| format!("@{}", tdl_core::text::sanitize_single_line(u)))
                        .unwrap_or_default(),
                    format!("home DC {}", info.home_dc),
                    note.to_string(),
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
    let info = {
        let mut qr =
            QrTerminalRenderer::new(io::stderr().is_terminal()).with_color(output.color_stderr());
        loop {
            if cancel.is_cancelled() {
                return Err(cancel_error(local_sig));
            }
            match OnCancel::Drop
                .run(cancel, local_sig, engine.login_qr_step(&[]))
                .await?
            {
                QrStepOutcome::Token { login_url, .. } => {
                    qr.render_url(&login_url)?;
                    tokio::select! {
                        biased;
                        () = cancel.cancelled() => return Err(cancel_error(local_sig)),
                        () = tokio::time::sleep(Duration::from_millis(500)) => {}
                    }
                }
                QrStepOutcome::PasswordRequired(challenge) => {
                    // Drop renderer before prompting so its hidden cursor guard restores visibility.
                    drop(qr);
                    break login_with_password(engine, &challenge, cancel, local_sig).await?;
                }
                QrStepOutcome::Success(info) => break info,
            }
        }
    };

    emit_login_summary(&info, "qr", "", output)
}

pub(super) async fn run_account(
    args: AccountArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    match args.command {
        AccountCommands::Ls(ls_args) => {
            // Listing must still work if the selected session cannot be unlocked.
            let cancel = CancelToken::new();
            let (sig, _guard) = spawn_cancel_watcher(cancel.clone(), sig_num);
            let (storage, secrets) =
                crate::config::open_local_stores(&app, &cancel, tdl_storage::SecretStoreUse::List)
                    .await?;
            let result = OnCancel::Drop
                .run(
                    &cancel,
                    &sig,
                    tdl_engine::list_local_accounts(&storage, &secrets),
                )
                .await;
            let (accounts, warnings) = finish_command(
                async { Ok(storage.shutdown().await?) },
                &cancel,
                &sig,
                result,
            )
            .await?;
            for warning in warnings {
                write_stderr_line(&format!(
                    "warning: {}",
                    tdl_core::text::sanitize_single_line(&warning)
                ))?;
            }
            let fmt = ls_args.format.resolve(output);

            let rendered = match fmt {
                TableOutputFormat::Table => format_accounts_table(&accounts),
                TableOutputFormat::Json => format_accounts_json(&accounts)?,
                TableOutputFormat::Jsonl => format_accounts_jsonl(&accounts)?,
            };
            write_rendered_output(&rendered)?;
            Ok(CliExit::Ok)
        }
        AccountCommands::Logout(logout_args) => run_logout(logout_args, app, output, sig_num).await,
    }
}

pub(super) async fn run_logout(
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

    let summary = run_bootstrapped(
        OnCancel::Drop,
        app,
        BootstrapPreset::Session,
        sig_num,
        |engine, _, _| async move { engine.logout(None).await },
    )
    .await?;

    if output.json || output.jsonl {
        write_json(&output, &summary)?;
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
