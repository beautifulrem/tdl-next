mod tdata;

pub use tdata::inspect_tdata;
pub(crate) use tdata::{import_tdata, import_tdata_account};

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tdl_core::{AppProfile, Namespace};
use tdl_protocol::{
    AuthOutcome, CodeToken, PasswordChallenge, ProtocolError, ProxyConfig, QrLoginStep,
    SessionSnapshot,
};
use tdl_storage::NamespaceRecord;
use zeroize::Zeroizing;

use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::scheduler::now_unix_ms;

/// Opaque 2FA SRP password challenge returned when `SESSION_PASSWORD_NEEDED` occurs.
#[derive(Debug, Clone)]
pub struct TwoFactorChallenge {
    pub hint: Option<String>,
    pub(crate) challenge: PasswordChallenge,
}

/// Persisted session metadata returned upon successful authentication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthSessionInfo {
    pub namespace: Namespace,
    pub user_id: i64,
    pub username: Option<String>,
    pub first_name: Option<String>,
    pub last_name: Option<String>,
    pub is_bot: bool,
    pub home_dc: i32,
}

/// Outcome of `login_code_complete`.
#[derive(Debug, Clone)]
pub enum LoginStepOutcome {
    Success(AuthSessionInfo),
    PasswordRequired(TwoFactorChallenge),
}

/// Outcome of `login_qr_start` / `login_qr_step`.
#[derive(Debug, Clone)]
pub enum QrStepOutcome {
    Token {
        token: Vec<u8>,
        login_url: String,
        expires_unix: i32,
    },
    PasswordRequired(TwoFactorChallenge),
    Success(AuthSessionInfo),
}

/// Non-secret summary of a decrypted account inside Telegram Desktop `tdata`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TdataAccountSummary {
    pub index: u32,
    pub user_id: u64,
    pub main_dc: i32,
    pub file_key: String,
}

/// Inspection result from `inspect_tdata` for interactive account picking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TdataInspection {
    pub tdata_dir: PathBuf,
    pub accounts: Vec<TdataAccountSummary>,
}

/// Selector for choosing an account during `import_tdata_account`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TdataAccountSelector {
    SingleOrFirst,
    ByIndex(u32),
    ByUserId(i64),
}

/// Options for importing a Telegram Desktop `tdata` session.
#[derive(Clone)]
pub struct TdataImportOptions {
    pub desktop_path: Option<PathBuf>,
    pub passcode: Zeroizing<String>,
    pub account_index: Option<u32>,
    pub user_id: Option<i64>,
    pub logout_desktop: bool,
}

impl std::fmt::Debug for TdataImportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TdataImportOptions")
            .field("desktop_path", &self.desktop_path)
            .field("has_passcode", &(!self.passcode.is_empty()))
            .field("account_index", &self.account_index)
            .field("user_id", &self.user_id)
            .field("logout_desktop", &self.logout_desktop)
            .finish()
    }
}

impl Default for TdataImportOptions {
    fn default() -> Self {
        Self {
            desktop_path: None,
            passcode: Zeroizing::new(String::new()),
            account_index: None,
            user_id: None,
            logout_desktop: false,
        }
    }
}

/// Result of importing a Telegram Desktop `tdata` account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TdataImportOutcome {
    pub tdata_dir: PathBuf,
    pub account_index: u32,
    pub file_key: String,
    pub desktop_logged_out: bool,
    pub session: AuthSessionInfo,
}

pub(crate) async fn ensure_namespace_not_signed_in(
    engine: &EngineHandle,
) -> Result<(), EngineError> {
    let ns = &engine.config().app.namespace;
    let signed_in = engine
        .storage()
        .get_namespace(ns)
        .await?
        .and_then(|record| record.user_id)
        .is_some();
    if signed_in {
        return Err(EngineError::InvalidInput(format!(
            "namespace '{ns}' is already signed in; use `-n <other-namespace>` to add another account or `tdln logout` first"
        )));
    }
    Ok(())
}

pub(crate) async fn login_code_start(
    engine: &EngineHandle,
    phone: &str,
) -> Result<CodeToken, EngineError> {
    let trimmed = phone.trim();
    if trimmed.is_empty() {
        return Err(EngineError::InvalidInput(
            "phone number must not be empty".to_string(),
        ));
    }
    ensure_namespace_not_signed_in(engine).await?;
    let api_hash = engine.config().app.app_profile.api_hash();
    Ok(engine
        .backend()
        .request_login_code(trimmed, api_hash)
        .await?)
}

pub(crate) async fn login_code_complete(
    engine: &EngineHandle,
    token: &CodeToken,
    code: &str,
) -> Result<LoginStepOutcome, EngineError> {
    let trimmed_code = code.trim();
    if trimmed_code.is_empty() {
        return Err(EngineError::InvalidInput(
            "login code must not be empty".to_string(),
        ));
    }
    match engine.backend().sign_in_code(token, trimmed_code).await {
        Ok(outcome) => {
            let info = persist_auth_session(engine, outcome).await?;
            Ok(LoginStepOutcome::Success(info))
        }
        Err(ProtocolError::PasswordRequired { .. }) => {
            let challenge = engine.backend().password_challenge().await?;
            Ok(LoginStepOutcome::PasswordRequired(TwoFactorChallenge {
                hint: challenge.hint.clone(),
                challenge,
            }))
        }
        Err(err) => Err(EngineError::from(err)),
    }
}

pub(crate) async fn login_password(
    engine: &EngineHandle,
    challenge: &TwoFactorChallenge,
    password: &[u8],
) -> Result<AuthSessionInfo, EngineError> {
    let outcome = engine
        .backend()
        .check_password(&challenge.challenge, password)
        .await?;
    persist_auth_session(engine, outcome).await
}

pub(crate) async fn login_qr_start(
    engine: &EngineHandle,
    except_ids: &[i64],
) -> Result<QrStepOutcome, EngineError> {
    execute_qr_step(engine, except_ids).await
}

pub(crate) async fn login_qr_step(
    engine: &EngineHandle,
    except_ids: &[i64],
) -> Result<QrStepOutcome, EngineError> {
    execute_qr_step(engine, except_ids).await
}

async fn execute_qr_step(
    engine: &EngineHandle,
    except_ids: &[i64],
) -> Result<QrStepOutcome, EngineError> {
    ensure_namespace_not_signed_in(engine).await?;
    let api_hash = engine.config().app.app_profile.api_hash();
    let mut step = match engine
        .backend()
        .export_login_token(api_hash, except_ids)
        .await
    {
        Ok(s) => s,
        Err(ProtocolError::PasswordRequired { .. }) => {
            let challenge = engine.backend().password_challenge().await?;
            return Ok(QrStepOutcome::PasswordRequired(TwoFactorChallenge {
                hint: challenge.hint.clone(),
                challenge,
            }));
        }
        Err(err) => return Err(EngineError::from(err)),
    };

    for _ in 0..2 {
        match step {
            QrLoginStep::Token {
                token,
                login_url,
                expires_unix,
            } => {
                return Ok(QrStepOutcome::Token {
                    token,
                    login_url,
                    expires_unix,
                });
            }
            QrLoginStep::Success(outcome) => {
                let info = persist_auth_session(engine, outcome).await?;
                return Ok(QrStepOutcome::Success(info));
            }
            QrLoginStep::MigrateTo { dc_id, token } => {
                step = match engine.backend().import_login_token(dc_id, &token).await {
                    Ok(next) => next,
                    Err(ProtocolError::PasswordRequired { .. }) => {
                        let challenge = engine.backend().password_challenge().await?;
                        return Ok(QrStepOutcome::PasswordRequired(TwoFactorChallenge {
                            hint: challenge.hint.clone(),
                            challenge,
                        }));
                    }
                    Err(err) => return Err(EngineError::from(err)),
                };
            }
        }
    }

    Err(EngineError::Protocol(
        "QR login exceeded maximum DC migration hops".to_string(),
    ))
}

async fn persist_auth_session(
    engine: &EngineHandle,
    mut outcome: AuthOutcome,
) -> Result<AuthSessionInfo, EngineError> {
    if let Ok(Some(u)) = engine.backend().get_self_user().await {
        outcome.user_id = u.id;
        outcome.username = u.username;
        outcome.first_name = u.first_name;
        outcome.last_name = u.last_name;
        outcome.is_bot = u.is_bot;
    }

    let snapshot = engine.backend().snapshot_session().await?;
    let ns = &engine.config().app.namespace;
    let profile = &engine.config().app.app_profile;
    let now_ms = now_unix_ms();

    persist_snapshot_and_profile(
        engine,
        ns,
        profile,
        &snapshot,
        Some(outcome.user_id),
        outcome.username.clone(),
        outcome.first_name.clone(),
        outcome.last_name.clone(),
        outcome.is_bot,
        now_ms,
    )
    .await?;

    Ok(AuthSessionInfo {
        namespace: ns.clone(),
        user_id: outcome.user_id,
        username: outcome.username,
        first_name: outcome.first_name,
        last_name: outcome.last_name,
        is_bot: outcome.is_bot,
        home_dc: snapshot.home_dc,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "call shape mirrors the service/protocol layer; a parameter struct would be forwarding boilerplate"
)]
pub(super) async fn persist_snapshot_and_profile(
    engine: &EngineHandle,
    ns: &Namespace,
    app_profile: &AppProfile,
    snapshot: &SessionSnapshot,
    user_id: Option<i64>,
    username: Option<String>,
    first_name: Option<String>,
    last_name: Option<String>,
    is_bot: bool,
    now_ms: i64,
) -> Result<(), EngineError> {
    let proxy_password = extract_proxy_password(&engine.config().app.proxy);
    engine
        .storage()
        .save_session_split_with_proxy(
            engine.secrets(),
            ns,
            app_profile,
            (user_id, proxy_password),
            snapshot,
            now_ms,
        )
        .await?;

    let existing_created = engine
        .storage()
        .get_namespace(ns)
        .await?
        .map_or(now_ms, |r| r.created_at_ms);

    let profile_rec = NamespaceRecord {
        namespace: ns.clone(),
        app_kind: app_kind_label(app_profile).to_string(),
        api_id: Some(app_profile.api_id()),
        home_dc: snapshot.home_dc,
        user_id,
        username,
        first_name,
        last_name,
        is_bot,
        secret_ref: Some(engine.secrets().secret_ref_for(ns)),
        created_at_ms: existing_created,
        updated_at_ms: now_ms,
    };
    engine
        .storage()
        .upsert_namespace_profile(profile_rec)
        .await?;
    engine.storage().flush().await?;
    Ok(())
}

pub(crate) fn extract_proxy_password(proxy: &ProxyConfig) -> Option<Zeroizing<String>> {
    match proxy {
        ProxyConfig::Direct => None,
        ProxyConfig::Socks5 { password, .. } | ProxyConfig::HttpConnect { password, .. } => {
            password.clone().map(Zeroizing::new)
        }
    }
}

pub(crate) fn app_kind_label(profile: &AppProfile) -> &'static str {
    match profile {
        AppProfile::Builtin { .. } => "builtin",
        AppProfile::Desktop { .. } => "desktop",
        AppProfile::Custom { .. } => "custom",
    }
}
