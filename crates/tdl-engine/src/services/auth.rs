use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tdl_core::{
    AppProfile, Namespace, TdataAccount, TdataReader, account_data_prefix, discover_tdata_paths,
    open_tdf_file, parse_key_data, tdesktop_file_key,
};
use tdl_protocol::{
    AuthOutcome, CodeToken, PasswordChallenge, ProtocolError, ProxyConfig, QrLoginStep,
    SessionSnapshot, SnapshotDcOption, SnapshotUpdatesState,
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

#[allow(clippy::too_many_arguments)]
async fn persist_snapshot_and_profile(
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

/// Inspects a Telegram Desktop `tdata` directory and returns non-secret account summaries.
pub fn inspect_tdata(
    desktop_path: Option<&Path>,
    passcode: &[u8],
) -> Result<TdataInspection, EngineError> {
    let tdata_dir = resolve_tdata_dir(desktop_path)?;
    let accounts = read_tdata_accounts_safe(&tdata_dir, passcode)?;
    let summaries = accounts
        .into_iter()
        .map(|a| TdataAccountSummary {
            index: a.index,
            user_id: a.authorization.user_id,
            main_dc: a.authorization.main_dc,
            file_key: a.file_key,
        })
        .collect();
    Ok(TdataInspection {
        tdata_dir,
        accounts: summaries,
    })
}

pub(crate) async fn import_tdata(
    engine: &EngineHandle,
    opts: TdataImportOptions,
) -> Result<TdataImportOutcome, EngineError> {
    let tdata_dir = resolve_tdata_dir(opts.desktop_path.as_deref())?;
    let selector = match (opts.user_id, opts.account_index) {
        (Some(uid), _) => TdataAccountSelector::ByUserId(uid),
        (None, Some(idx)) => TdataAccountSelector::ByIndex(idx),
        (None, None) => TdataAccountSelector::SingleOrFirst,
    };
    import_tdata_account(
        engine,
        &tdata_dir,
        opts.passcode.as_bytes(),
        selector,
        opts.logout_desktop,
    )
    .await
}

pub(crate) async fn import_tdata_account(
    engine: &EngineHandle,
    tdata_dir: &Path,
    passcode: &[u8],
    selector: TdataAccountSelector,
    logout_desktop: bool,
) -> Result<TdataImportOutcome, EngineError> {
    let raw_tdata = tdata_dir.to_path_buf();
    let passcode_owned = Zeroizing::new(passcode.to_vec());
    let (tdata_dir, selected) = tokio::task::spawn_blocking(move || {
        let dir = resolve_tdata_dir(Some(&raw_tdata))?;
        let accounts = read_tdata_accounts_safe(&dir, &passcode_owned)?;
        let sel = select_tdata_account(accounts, selector)?;
        Ok::<_, EngineError>((dir, sel))
    })
    .await
    .map_err(|e| EngineError::Io(format!("tdata read task panicked: {e}")))??;

    if selected.main_auth_key().is_none() {
        return Err(EngineError::InvalidInput(format!(
            "tdata account index {} (user {}) is missing main DC {} auth key",
            selected.index, selected.authorization.user_id, selected.authorization.main_dc
        )));
    }

    let snapshot = tdata_account_to_snapshot(&selected);
    let user_id = i64::try_from(selected.authorization.user_id).map_err(|_| {
        EngineError::InvalidInput("tdata user_id exceeds signed 64-bit range".to_string())
    })?;
    let ns = &engine.config().app.namespace;
    let app_profile = match &engine.config().app.app_profile {
        custom @ AppProfile::Custom { .. } => custom.clone(),
        _ => AppProfile::desktop(),
    };
    let now_ms = now_unix_ms();

    persist_snapshot_and_profile(
        engine,
        ns,
        &app_profile,
        &snapshot,
        Some(user_id),
        None,
        None,
        None,
        false,
        now_ms,
    )
    .await?;

    let desktop_logged_out = if logout_desktop {
        let dir_for_rm = tdata_dir.clone();
        let key_for_rm = selected.file_key.clone();
        tokio::task::spawn_blocking(move || remove_tdata_account_files_safe(&dir_for_rm, &key_for_rm))
            .await
            .map_err(|e| EngineError::Io(format!("tdata cleanup task panicked: {e}")))??;
        true
    } else {
        false
    };

    Ok(TdataImportOutcome {
        tdata_dir,
        account_index: selected.index,
        file_key: selected.file_key,
        desktop_logged_out,
        session: AuthSessionInfo {
            namespace: ns.clone(),
            user_id,
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
            home_dc: snapshot.home_dc,
        },
    })
}

fn select_tdata_account(
    mut accounts: Vec<TdataAccount>,
    selector: TdataAccountSelector,
) -> Result<TdataAccount, EngineError> {
    if accounts.is_empty() {
        return Err(EngineError::NotFound(
            "no accounts found inside Telegram Desktop tdata".to_string(),
        ));
    }
    match selector {
        TdataAccountSelector::ByIndex(idx) => accounts
            .into_iter()
            .find(|a| a.index == idx)
            .ok_or_else(|| EngineError::NotFound(format!("tdata account index {idx} not found"))),
        TdataAccountSelector::ByUserId(uid) => {
            let target = u64::try_from(uid).map_err(|_| {
                EngineError::InvalidInput("tdata user_id must be non-negative".to_string())
            })?;
            accounts
                .into_iter()
                .find(|a| a.authorization.user_id == target)
                .ok_or_else(|| EngineError::NotFound(format!("tdata user_id {uid} not found")))
        }
        TdataAccountSelector::SingleOrFirst => {
            if accounts.len() > 1 {
                return Err(EngineError::InvalidInput(format!(
                    "tdata contains {} accounts; specify account index or user_id",
                    accounts.len()
                )));
            }
            Ok(accounts.remove(0))
        }
    }
}

fn resolve_tdata_dir(desktop_path: Option<&Path>) -> Result<PathBuf, EngineError> {
    let Some(raw_path) = desktop_path else {
        for cand in discover_tdata_paths() {
            if is_valid_non_symlink_tdata_dir(&cand)? {
                return Ok(cand);
            }
        }
        return Err(EngineError::NotFound(
            "no Telegram Desktop tdata directory found".to_string(),
        ));
    };

    let meta = match fs::symlink_metadata(raw_path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(EngineError::NotFound(format!(
                "desktop path '{}' does not exist",
                raw_path.display()
            )));
        }
        Err(e) => {
            return Err(EngineError::from_io_with_path(
                raw_path.display().to_string(),
                e,
            ));
        }
    };
    if meta.file_type().is_symlink() {
        return Err(EngineError::UnsafePath(format!(
            "refusing symlink desktop path '{}'",
            raw_path.display()
        )));
    }

    let base = if meta.is_file() {
        raw_path.parent().ok_or_else(|| {
            EngineError::InvalidInput(format!(
                "desktop executable '{}' has no parent directory",
                raw_path.display()
            ))
        })?
    } else if meta.is_dir() {
        raw_path
    } else {
        return Err(EngineError::UnsafePath(format!(
            "desktop path '{}' is neither a file nor directory",
            raw_path.display()
        )));
    };

    let tdata_dir = if base.file_name() == Some(OsStr::new("tdata")) {
        base.to_path_buf()
    } else {
        base.join("tdata")
    };

    let tdata_meta = match fs::symlink_metadata(&tdata_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(EngineError::NotFound(format!(
                "tdata directory '{}' not found",
                tdata_dir.display()
            )));
        }
        Err(e) => {
            return Err(EngineError::from_io_with_path(
                tdata_dir.display().to_string(),
                e,
            ));
        }
    };
    if tdata_meta.file_type().is_symlink() {
        return Err(EngineError::UnsafePath(format!(
            "refusing symlink tdata directory '{}'",
            tdata_dir.display()
        )));
    }
    if !tdata_meta.is_dir() {
        return Err(EngineError::UnsafePath(format!(
            "tdata path '{}' is not a directory",
            tdata_dir.display()
        )));
    }

    Ok(tdata_dir)
}

fn is_valid_non_symlink_tdata_dir(dir: &Path) -> Result<bool, EngineError> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(false);
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(false);
    }
    for suffix in ['0', '1', 's'] {
        let key_path = dir.join(format!("key_data{suffix}"));
        if let Ok(kmeta) = fs::symlink_metadata(&key_path) {
            if kmeta.file_type().is_symlink() {
                return Err(EngineError::UnsafePath(format!(
                    "refusing symlink tdata file '{}'",
                    key_path.display()
                )));
            }
            if kmeta.is_file() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn reject_tdata_symlinks(path: &Path) -> Result<(), EngineError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(EngineError::UnsafePath(format!(
                    "refusing symlink in tdata at '{}'",
                    path.display()
                )));
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(EngineError::from_io_with_path(
            path.display().to_string(),
            e,
        )),
    }
}

fn verify_tdf_suffixes_non_symlink(dir: &Path, logical_name: &str) -> Result<(), EngineError> {
    for suffix in ['0', '1', 's'] {
        reject_tdata_symlinks(&dir.join(format!("{logical_name}{suffix}")))?;
    }
    Ok(())
}

fn read_tdata_accounts_safe(
    tdata_dir: &Path,
    passcode: &[u8],
) -> Result<Vec<TdataAccount>, EngineError> {
    reject_tdata_symlinks(tdata_dir)?;
    verify_tdf_suffixes_non_symlink(tdata_dir, "key_data")?;

    let key_tdf = open_tdf_file(tdata_dir, "key_data")?;
    let key_data = parse_key_data(&key_tdf, passcode)?;

    for idx in &key_data.account_indices {
        let prefix = account_data_prefix(*idx);
        let file_key = tdesktop_file_key(&prefix);
        verify_tdf_suffixes_non_symlink(tdata_dir, &file_key)?;
        let cfg_dir = tdata_dir.join(&file_key);
        reject_tdata_symlinks(&cfg_dir)?;
        if cfg_dir.exists() {
            verify_tdf_suffixes_non_symlink(&cfg_dir, "config")?;
        }
    }

    Ok(TdataReader::read_dir(tdata_dir, passcode)?)
}

fn remove_tdata_account_files_safe(tdata_dir: &Path, file_key: &str) -> Result<(), EngineError> {
    let dir_or_file = tdata_dir.join(file_key);
    reject_tdata_symlinks(&dir_or_file)?;
    verify_tdf_suffixes_non_symlink(tdata_dir, file_key)?;

    for suffix in ['0', '1', 's'] {
        let p = tdata_dir.join(format!("{file_key}{suffix}"));
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(EngineError::UnsafePath(format!(
                    "refusing to delete symlink '{}'",
                    p.display()
                )));
            }
            Ok(m) if m.is_file() => {
                fs::remove_file(&p)
                    .map_err(|e| EngineError::from_io_with_path(p.display().to_string(), e))?;
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => {
                return Err(EngineError::from_io_with_path(p.display().to_string(), e));
            }
        }
    }

    match fs::symlink_metadata(&dir_or_file) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(EngineError::UnsafePath(format!(
                "refusing to delete symlink '{}'",
                dir_or_file.display()
            )));
        }
        Ok(m) if m.is_dir() => {
            remove_dir_no_symlinks(&dir_or_file)?;
        }
        Ok(m) if m.is_file() => {
            fs::remove_file(&dir_or_file).map_err(|e| {
                EngineError::from_io_with_path(dir_or_file.display().to_string(), e)
            })?;
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(EngineError::from_io_with_path(
                dir_or_file.display().to_string(),
                e,
            ));
        }
    }

    Ok(())
}

fn remove_dir_no_symlinks(dir: &Path) -> Result<(), EngineError> {
    let meta = fs::symlink_metadata(dir)
        .map_err(|e| EngineError::from_io_with_path(dir.display().to_string(), e))?;
    if meta.file_type().is_symlink() {
        return Err(EngineError::UnsafePath(format!(
            "refusing to delete symlink '{}'",
            dir.display()
        )));
    }
    let entries = fs::read_dir(dir)
        .map_err(|e| EngineError::from_io_with_path(dir.display().to_string(), e))?;
    for entry in entries {
        let entry =
            entry.map_err(|e| EngineError::from_io_with_path(dir.display().to_string(), e))?;
        let p = entry.path();
        let em = fs::symlink_metadata(&p)
            .map_err(|e| EngineError::from_io_with_path(p.display().to_string(), e))?;
        if em.file_type().is_symlink() {
            return Err(EngineError::UnsafePath(format!(
                "refusing to delete symlink inside tdata '{}'",
                p.display()
            )));
        }
        if em.is_dir() {
            remove_dir_no_symlinks(&p)?;
        } else {
            fs::remove_file(&p)
                .map_err(|e| EngineError::from_io_with_path(p.display().to_string(), e))?;
        }
    }
    fs::remove_dir(dir)
        .map_err(|e| EngineError::from_io_with_path(dir.display().to_string(), e))?;
    Ok(())
}

fn tdata_account_to_snapshot(account: &TdataAccount) -> SessionSnapshot {
    let mut dc_map: BTreeMap<i32, SnapshotDcOption> = BTreeMap::new();
    let mut media_v4: HashMap<i32, SocketAddr> = HashMap::new();
    let mut media_v6: HashMap<i32, SocketAddr> = HashMap::new();
    let mut cdn_v4: HashMap<i32, SocketAddr> = HashMap::new();
    let mut cdn_v6: HashMap<i32, SocketAddr> = HashMap::new();

    if let Some(cfg) = &account.config {
        for opt in &cfg.dc_options {
            if opt.tcpo_only() {
                continue;
            }
            let Ok(ip) = opt.ip.parse::<IpAddr>() else {
                continue;
            };
            let Ok(port) = u16::try_from(opt.port) else {
                continue;
            };
            let addr = SocketAddr::new(ip, port);
            if opt.cdn() {
                let target = if addr.is_ipv6() {
                    &mut cdn_v6
                } else {
                    &mut cdn_v4
                };
                if opt.is_static() {
                    target.insert(opt.id, addr);
                } else {
                    target.entry(opt.id).or_insert(addr);
                }
            } else if opt.media_only() {
                let target = if addr.is_ipv6() {
                    &mut media_v6
                } else {
                    &mut media_v4
                };
                if opt.is_static() {
                    target.insert(opt.id, addr);
                } else {
                    target.entry(opt.id).or_insert(addr);
                }
            } else {
                let entry = dc_map.entry(opt.id).or_insert_with(|| SnapshotDcOption {
                    id: opt.id,
                    ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
                    ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
                    auth_key_hex: None,
                });
                match addr {
                    SocketAddr::V4(v4) => {
                        if opt.is_static() || entry.ipv4.ip().is_unspecified() {
                            entry.ipv4 = v4;
                        }
                    }
                    SocketAddr::V6(v6) => {
                        if opt.is_static() || entry.ipv6.ip().is_unspecified() {
                            entry.ipv6 = v6;
                        }
                    }
                }
            }
        }
    }

    for (&dc_id, key) in &account.authorization.keys {
        let hex = encode_hex_bytes(key.as_bytes());
        match dc_map.entry(dc_id) {
            std::collections::btree_map::Entry::Occupied(mut occ) => {
                occ.get_mut().auth_key_hex = Some(hex);
            }
            std::collections::btree_map::Entry::Vacant(vac) => {
                vac.insert(SnapshotDcOption {
                    id: dc_id,
                    ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
                    ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
                    auth_key_hex: Some(hex),
                });
            }
        }
    }

    let mut media_only_endpoints = media_v4;
    for (dc_id, v6_addr) in media_v6 {
        if media_only_endpoints.contains_key(&dc_id) {
            media_only_endpoints.insert(-dc_id.saturating_abs(), v6_addr);
        } else {
            media_only_endpoints.insert(dc_id, v6_addr);
        }
    }
    let mut cdn_endpoints = cdn_v4;
    for (dc_id, v6_addr) in cdn_v6 {
        if cdn_endpoints.contains_key(&dc_id) {
            cdn_endpoints.insert(-dc_id.saturating_abs(), v6_addr);
        } else {
            cdn_endpoints.insert(dc_id, v6_addr);
        }
    }

    SessionSnapshot {
        home_dc: account.authorization.main_dc,
        dc_options: dc_map.into_values().collect(),
        updates_state: SnapshotUpdatesState::default(),
        peers: Vec::new(),
        media_only_endpoints,
        cdn_endpoints,
    }
}

fn encode_hex_bytes(bytes: &[u8; 256]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(512);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
