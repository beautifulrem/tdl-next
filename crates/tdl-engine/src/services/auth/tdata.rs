use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};

use tdl_core::{
    AppProfile, TdataAccount, TdataReader, account_data_prefix, discover_tdata_paths,
    open_tdf_file, parse_key_data, tdesktop_file_key,
};
use tdl_protocol::{SessionSnapshot, SnapshotDcOption, SnapshotUpdatesState, encode_hex_lower};
use zeroize::Zeroizing;

use super::{
    AuthSessionInfo, TdataAccountSelector, TdataAccountSummary, TdataImportOptions,
    TdataImportOutcome, TdataInspection, persist_snapshot_and_profile,
};
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::scheduler::now_unix_ms;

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
    inspection: Option<TdataInspection>,
) -> Result<TdataImportOutcome, EngineError> {
    let selector = match (opts.user_id, opts.account_index) {
        (Some(uid), _) => TdataAccountSelector::ByUserId(uid),
        (None, Some(idx)) => TdataAccountSelector::ByIndex(idx),
        (None, None) => TdataAccountSelector::SingleOrFirst,
    };
    crate::services::auth::ensure_namespace_not_signed_in(engine).await?;
    let desktop_path = opts.desktop_path;
    let passcode_owned = Zeroizing::new(opts.passcode.as_bytes().to_vec());
    let logout_desktop = opts.logout_desktop;
    let (tdata_dir, selected, passcode) = tokio::task::spawn_blocking(move || {
        let dir = match &inspection {
            Some(view) => view.tdata_dir.clone(),
            None => resolve_tdata_dir(desktop_path.as_deref())?,
        };
        let accounts = read_tdata_accounts_safe(&dir, &passcode_owned)?;
        let sel = select_tdata_account(accounts, selector)?;
        validate_selection(&sel, inspection.as_ref())?;
        Ok::<_, EngineError>((dir, sel, passcode_owned))
    })
    .await
    .map_err(|e| EngineError::Io(format!("tdata read task panicked: {e}")))??;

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
        &app_profile,
        &snapshot,
        tdl_protocol::AuthOutcome {
            user_id,
            username: None,
            first_name: None,
            last_name: None,
            is_bot: false,
        },
        now_ms,
    )
    .await?;

    let desktop_logged_out = if logout_desktop {
        let dir_for_rm = tdata_dir.clone();
        let key_for_rm = selected.file_key.clone();
        let expected = selected.authorization;
        let index = selected.index;
        tokio::task::spawn_blocking(move || {
            // Persisting the imported session takes time. Desktop may have
            // reused this slot even after the initial selection was verified.
            let current = read_tdata_accounts_safe(&dir_for_rm, &passcode)?;
            if !current.iter().any(|account| {
                account.index == index && account.file_key == key_for_rm
                    && account.authorization == expected
            }) {
                return Err(EngineError::InvalidInput(
                    "account imported, but the Desktop session changed. Local Desktop files were preserved".into()
                ));
            }
            remove_tdata_account_files_safe(&dir_for_rm, &key_for_rm)
        })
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

fn validate_selection(
    sel: &TdataAccount,
    inspection: Option<&TdataInspection>,
) -> Result<(), EngineError> {
    if let Some(view) = inspection
        && !view.accounts.iter().any(|account| {
            account.index == sel.index
                && account.user_id == sel.authorization.user_id
                && account.main_dc == sel.authorization.main_dc
                && account.file_key == sel.file_key
        })
    {
        return Err(EngineError::InvalidInput(
            "Telegram Desktop account changed after inspection. Review the accounts and try again"
                .into(),
        ));
    }
    if sel.authorization.main_dc <= 0 {
        return Err(EngineError::InvalidInput(format!(
            "tdata account index {} (user {}) has invalid main DC {}",
            sel.index, sel.authorization.user_id, sel.authorization.main_dc
        )));
    }
    if sel.main_auth_key().is_none() {
        return Err(EngineError::InvalidInput(format!(
            "tdata account index {} (user {}) is missing main DC {} auth key",
            sel.index, sel.authorization.user_id, sel.authorization.main_dc
        )));
    }
    Ok(())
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

    let raw_path = crate::disk::strip_trailing_for_lstat(raw_path);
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
        raw_path
            .parent()
            .map(|p| {
                if p.as_os_str().is_empty() {
                    Path::new(".")
                } else {
                    p
                }
            })
            .ok_or_else(|| {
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

    let tdata_dir =
        if base.file_name() == Some(OsStr::new("tdata")) || is_valid_non_symlink_tdata_dir(base)? {
            base.to_path_buf()
        } else {
            base.join("tdata")
        };

    let tdata_meta = match fs::symlink_metadata(&tdata_dir) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(EngineError::NotFound(format!(
                "no Telegram Desktop data (key_datas) under '{}' (looked for '{}')",
                base.display(),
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
    let dir = crate::disk::strip_trailing_for_lstat(dir);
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
    let path = crate::disk::strip_trailing_for_lstat(path);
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
        if cfg_dir.is_dir() {
            verify_tdf_suffixes_non_symlink(&cfg_dir, "config")?;
        }
    }

    Ok(TdataReader::read_dir_with_key_data(tdata_dir, &key_data)?)
}

fn remove_tdata_account_files_safe(tdata_dir: &Path, file_key: &str) -> Result<(), EngineError> {
    reject_tdata_symlinks(tdata_dir)?;
    verify_tdf_suffixes_non_symlink(tdata_dir, file_key)?;
    let root = open_tdata_root(tdata_dir)?;

    for suffix in ['0', '1', 's'] {
        remove_non_symlink_path_at(&root, Path::new(&format!("{file_key}{suffix}")), false)?;
    }
    remove_non_symlink_path_at(&root, Path::new(file_key), true)
}

fn open_tdata_root(tdata_dir: &Path) -> Result<cap_std::fs::Dir, EngineError> {
    let path = crate::disk::strip_trailing_for_lstat(tdata_dir);
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path.file_name().ok_or_else(|| {
        EngineError::UnsafePath(format!(
            "tdata path '{}' has no directory name",
            path.display()
        ))
    })?;
    let parent_dir = cap_std::fs::Dir::open_ambient_dir(parent, cap_std::ambient_authority())
        .map_err(|e| EngineError::from_io_with_path(parent.display().to_string(), e))?;
    open_tdata_dir_nofollow(&parent_dir, Path::new(name))
        .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))
}

fn open_tdata_dir_nofollow(
    parent: &cap_std::fs::Dir,
    name: &Path,
) -> std::io::Result<cap_std::fs::Dir> {
    #[cfg(unix)]
    {
        use cap_fs_ext::DirExt as _;
        parent.open_dir_nofollow(name)
    }
    #[cfg(windows)]
    {
        use cap_primitives::fs::{OpenOptions, OpenOptionsExt as _, open};
        use io_lifetimes::AsFilelike as _;
        use std::os::windows::fs::MetadataExt;

        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
        const FILE_SHARE_READ: u32 = 0x0000_0001;
        const FILE_SHARE_WRITE: u32 = 0x0000_0002;
        const FILE_SHARE_DELETE: u32 = 0x0000_0004;

        let mut options = OpenOptions::new();
        options
            .read(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
        let file = open(&parent.as_filelike_view::<std::fs::File>(), name, &options)?;
        let meta = file.metadata()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !meta.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "tdata directory changed to a non-directory or reparse point during open",
            ));
        }
        Ok(cap_std::fs::Dir::from_std_file(file))
    }
    #[cfg(not(any(unix, windows)))]
    {
        use cap_fs_ext::DirExt as _;
        parent.open_dir_nofollow(name)
    }
}

fn remove_non_symlink_path_at(
    dir: &cap_std::fs::Dir,
    name: &Path,
    allow_dir: bool,
) -> Result<(), EngineError> {
    match dir.symlink_metadata(name) {
        Ok(m) if m.file_type().is_symlink() => Err(EngineError::UnsafePath(format!(
            "refusing to delete symlink '{}'",
            name.display()
        ))),
        Ok(m) if allow_dir && m.is_dir() => remove_dir_no_symlinks_at(dir, name, 0),
        Ok(m) if m.is_file() => dir
            .remove_file(name)
            .map_err(|e| EngineError::from_io_with_path(name.display().to_string(), e)),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(EngineError::from_io_with_path(
            name.display().to_string(),
            e,
        )),
    }
}

const MAX_TDATA_DIR_DEPTH: usize = 32;

fn remove_dir_no_symlinks_at(
    parent: &cap_std::fs::Dir,
    name: &Path,
    depth: usize,
) -> Result<(), EngineError> {
    if depth > MAX_TDATA_DIR_DEPTH {
        return Err(EngineError::UnsafePath(format!(
            "tdata directory nesting exceeded limit ({MAX_TDATA_DIR_DEPTH}) at '{}'",
            name.display()
        )));
    }
    let dir = open_tdata_dir_nofollow(parent, name)
        .map_err(|e| EngineError::from_io_with_path(name.display().to_string(), e))?;
    let entries = dir
        .entries()
        .map_err(|e| EngineError::from_io_with_path(name.display().to_string(), e))?;
    let mut children = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|e| EngineError::from_io_with_path(name.display().to_string(), e))?;
        let child_name = PathBuf::from(entry.file_name());
        let meta = entry
            .file_type()
            .map_err(|e| EngineError::from_io_with_path(child_name.display().to_string(), e))?;
        if meta.is_symlink() {
            return Err(EngineError::UnsafePath(format!(
                "refusing to delete symlink inside tdata '{}'",
                child_name.display()
            )));
        }
        children.push((child_name, meta));
    }
    for (child_name, meta) in children {
        if meta.is_dir() {
            remove_dir_no_symlinks_at(&dir, &child_name, depth + 1)?;
        } else {
            dir.remove_file(&child_name)
                .map_err(|e| EngineError::from_io_with_path(child_name.display().to_string(), e))?;
        }
    }
    parent
        .remove_dir(name)
        .map_err(|e| EngineError::from_io_with_path(name.display().to_string(), e))?;
    Ok(())
}

fn normalize_tdata_dc_addr(ip: IpAddr, port: u16) -> Option<SocketAddr> {
    if port == 0 {
        return None;
    }
    let ip = match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        IpAddr::V4(v4) => IpAddr::V4(v4),
    };
    (!ip.is_unspecified()).then_some(SocketAddr::new(ip, port))
}

fn insert_endpoint_addr(
    v4: &mut HashMap<i32, SocketAddr>,
    v6: &mut HashMap<i32, SocketAddr>,
    dc_id: i32,
    addr: SocketAddr,
    is_static: bool,
) {
    let target = if addr.is_ipv6() { v6 } else { v4 };
    if is_static {
        target.insert(dc_id, addr);
    } else {
        target.entry(dc_id).or_insert(addr);
    }
}

fn merge_v6_endpoints(
    mut v4: HashMap<i32, SocketAddr>,
    v6: HashMap<i32, SocketAddr>,
) -> HashMap<i32, SocketAddr> {
    for (dc_id, v6_addr) in v6 {
        if dc_id <= 0 {
            continue;
        }
        let key = if v4.contains_key(&dc_id) {
            -dc_id
        } else {
            dc_id
        };
        v4.insert(key, v6_addr);
    }
    v4
}

fn tdata_account_to_snapshot(account: &TdataAccount) -> SessionSnapshot {
    let mut dc_map: BTreeMap<i32, SnapshotDcOption> = BTreeMap::new();
    let mut media_v4: HashMap<i32, SocketAddr> = HashMap::new();
    let mut media_v6: HashMap<i32, SocketAddr> = HashMap::new();
    let mut cdn_v4: HashMap<i32, SocketAddr> = HashMap::new();
    let mut cdn_v6: HashMap<i32, SocketAddr> = HashMap::new();

    let empty_dc = |id| SnapshotDcOption {
        id,
        ipv4: SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0),
        ipv6: SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0),
        auth_key_hex: None,
    };

    if let Some(cfg) = &account.config {
        for opt in &cfg.dc_options {
            if opt.tcpo_only() || opt.id <= 0 {
                continue;
            }
            let Ok(ip) = opt.ip.parse::<IpAddr>() else {
                continue;
            };
            let Ok(port) = u16::try_from(opt.port) else {
                continue;
            };
            let Some(addr) = normalize_tdata_dc_addr(ip, port) else {
                continue;
            };
            if opt.cdn() {
                insert_endpoint_addr(&mut cdn_v4, &mut cdn_v6, opt.id, addr, opt.is_static());
            } else if opt.media_only() {
                insert_endpoint_addr(&mut media_v4, &mut media_v6, opt.id, addr, opt.is_static());
            } else {
                let entry = dc_map.entry(opt.id).or_insert_with(|| empty_dc(opt.id));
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
        if dc_id <= 0 {
            continue;
        }
        let hex = encode_hex_lower(key.as_bytes());
        dc_map
            .entry(dc_id)
            .or_insert_with(|| empty_dc(dc_id))
            .auth_key_hex = Some(hex);
    }

    SessionSnapshot {
        home_dc: account.authorization.main_dc,
        dc_options: dc_map.into_values().collect(),
        updates_state: SnapshotUpdatesState::default(),
        peers: Vec::new(),
        media_only_endpoints: merge_v6_endpoints(media_v4, media_v6),
        cdn_endpoints: merge_v6_endpoints(cdn_v4, cdn_v6),
    }
}

#[cfg(test)]
mod tests {
    use tdl_core::tdata::{TdataDcOption, TdataMtpConfig, parse_mtp_authorization_body};

    use super::*;

    fn dc_opt(id: i32, flags: u32, ip: &str, port: i32) -> TdataDcOption {
        TdataDcOption {
            id,
            flags,
            ip: ip.to_string(),
            port,
        }
    }

    #[test]
    fn tdata_snapshot_rejects_non_positive_dcs_invalid_addrs_and_unwraps_mapped_v6() {
        const FLAG_MEDIA_ONLY: u32 = 1 << 1;
        const FLAG_CDN: u32 = 1 << 3;
        const FLAG_STATIC: u32 = 1 << 4;

        let mut auth_body = Vec::new();
        auth_body.extend_from_slice(&tdl_core::tdata::DBI_MTP_AUTHORIZATION.to_be_bytes());
        auth_body.extend_from_slice(&0u32.to_be_bytes()); // main_length
        auth_body.extend_from_slice(&12345u32.to_be_bytes()); // user_id
        auth_body.extend_from_slice(&2i32.to_be_bytes()); // main_dc
        auth_body.extend_from_slice(&3u32.to_be_bytes()); // 3 keys: dc 2, 0, -2
        for (dc_id, fill) in [(2i32, 0x22u8), (0, 0x00), (-2, 0xee)] {
            auth_body.extend_from_slice(&dc_id.to_be_bytes());
            auth_body.extend_from_slice(&[fill; 256]);
        }
        let authorization = parse_mtp_authorization_body(&auth_body).expect("parse auth body");

        let account = TdataAccount {
            index: 0,
            file_key: "D877F783D5D3EF8C".to_string(),
            authorization,
            config: Some(TdataMtpConfig {
                dc_options: vec![
                    // Invalid / non-positive entries must be ignored and never clobber valid ones.
                    dc_opt(0, FLAG_STATIC, "198.51.100.1", 443),
                    dc_opt(-2, FLAG_MEDIA_ONLY | FLAG_STATIC, "198.51.100.2", 443),
                    dc_opt(i32::MIN, FLAG_CDN | FLAG_STATIC, "198.51.100.3", 443),
                    dc_opt(2, 0, "198.51.100.10", 0),
                    dc_opt(2, 0, "0.0.0.0", 443),
                    dc_opt(2, 0, "::ffff:0.0.0.0", 443),
                    // Valid native IPv6 + IPv4-mapped IPv6 on DC 2: mapped must land in ipv4, not overwrite ipv6.
                    dc_opt(2, 0, "2001:db8::2", 443),
                    dc_opt(2, 0, "::ffff:198.51.100.20", 443),
                    // Static invalid entry must NOT overwrite the valid DC 2 primary endpoint.
                    dc_opt(2, FLAG_STATIC, "0.0.0.0", 443),
                    // Media-only & CDN mapped IPv6 must unwrap to IPv4.
                    dc_opt(2, FLAG_MEDIA_ONLY, "::ffff:198.51.100.21", 443),
                    dc_opt(203, FLAG_CDN, "::ffff:198.51.100.22", 443),
                ],
            }),
        };

        let snap = tdata_account_to_snapshot(&account);
        assert!(snap.dc_options.iter().all(|d| d.id > 0));
        let dc2 = snap
            .dc_options
            .iter()
            .find(|d| d.id == 2)
            .expect("dc2 present");
        assert_eq!(
            dc2.ipv4,
            "198.51.100.20:443".parse::<SocketAddrV4>().expect("v4")
        );
        assert_eq!(
            dc2.ipv6,
            "[2001:db8::2]:443".parse::<SocketAddrV6>().expect("v6")
        );
        assert!(dc2.auth_key_hex.is_some());
        assert_eq!(
            snap.media_only_endpoints.get(&2),
            Some(&"198.51.100.21:443".parse::<SocketAddr>().expect("m2"))
        );
        assert!(!snap.media_only_endpoints.contains_key(&-2));
        assert_eq!(
            snap.cdn_endpoints.get(&203),
            Some(&"198.51.100.22:443".parse::<SocketAddr>().expect("c203"))
        );
        assert!(!snap.cdn_endpoints.contains_key(&-203));
        assert!(!snap.cdn_endpoints.contains_key(&i32::MIN));
        assert!(!snap.cdn_endpoints.contains_key(&i32::MAX));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_tdata_dir_rejects_symlinks_with_trailing_slash_or_dot() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let real_parent = tmp.path().join("real_parent");
        let real_tdata = real_parent.join("tdata");
        std::fs::create_dir_all(&real_tdata).expect("mkdir tdata");
        std::fs::write(real_tdata.join("key_datas"), b"TDF$dummy").expect("write key_datas");

        let sym_tdata = tmp.path().join("sym_tdata");
        let sym_parent = tmp.path().join("sym_parent");
        symlink(&real_tdata, &sym_tdata).expect("symlink tdata");
        symlink(&real_parent, &sym_parent).expect("symlink parent");

        for bad in [
            PathBuf::from(format!("{}/", sym_tdata.display())),
            sym_tdata.join("."),
            PathBuf::from(format!("{}/", sym_parent.display())),
            sym_parent.join("."),
        ] {
            let err = resolve_tdata_dir(Some(&bad))
                .expect_err("symlink tdata path with trailing slash/dot must be rejected");
            assert!(
                matches!(err, EngineError::UnsafePath(_)),
                "expected UnsafePath for {}, got {err:?}",
                bad.display()
            );
        }
    }
}
