pub mod bbolt;
pub mod file_kv;

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use serde::{Deserialize, Deserializer, Serialize};
use tdl_core::{AppProfile, Namespace};
use tdl_protocol::{
    PeerIdKind, SessionSnapshot, SnapshotChannelState, SnapshotDcOption, SnapshotUpdatesState,
};
use zeroize::Zeroizing;

use crate::error::StorageError;
use crate::fs_sec::{atomic_write_secure, reject_symlink_entry};
use crate::handle::StorageHandle;
use crate::models::CachedPeerRecord;
use crate::secrets::{
    AccountCredentials, SecretStore, derive_argon2_key, encode_hex_256, split_session_snapshot,
};
use crate::writer::{PreparedNamespaceImport, PreparedSessionMeta};

pub use bbolt::BboltReader;
pub use file_kv::{
    LegacyMeta, MAX_LEGACY_META_JSON_BYTES, encode_legacy_meta_json, parse_legacy_meta_json,
    read_file_kv,
};

/// Default hard cap on uncompressed `.backup.tdl` archive payload (64 MiB).
pub const MAX_BACKUP_UNCOMPRESSED_BYTES: usize = MAX_LEGACY_META_JSON_BYTES;

const ENCRYPTED_BACKUP_MAGIC: &[u8; 8] = b"TDLBK1\0\0";
const ENCRYPTED_BACKUP_HEADER_LEN: usize = 8 + 32 + 12; // magic(8) + salt(32) + nonce(12)

/// Detected legacy Go `tdl` storage source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacySourceKind {
    BoltDir(PathBuf),
    LegacyBboltFile(PathBuf),
    FileKv(PathBuf),
    BackupArchive(PathBuf),
}

/// Options controlling `.backup.tdl` / `.backup.tdl.enc` archive creation.
#[derive(Clone, Default)]
pub struct BackupOptions {
    /// Optional passphrase producing an `Argon2id` + `ChaCha20Poly1305` encrypted `.backup.tdl.enc` envelope.
    pub passphrase: Option<Zeroizing<String>>,
    /// Zstd compression level (`0` uses zstd default; `1..=22` explicit).
    pub compression_level: i32,
}

impl std::fmt::Debug for BackupOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackupOptions")
            .field("encrypted", &self.passphrase.is_some())
            .field("compression_level", &self.compression_level)
            .finish()
    }
}

/// Summary of entities imported by [`LegacyMigrator`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationReport {
    pub namespaces_imported: Vec<Namespace>,
    pub sessions_imported: usize,
    pub peers_imported: usize,
    pub resume_entries_imported: usize,
    pub extras_imported: usize,
}

/// Importer, exporter, and `.backup.tdl` archive handler for legacy Go `tdl` data.
#[derive(Debug, Clone, Copy, Default)]
pub struct LegacyMigrator;

impl LegacyMigrator {
    /// Auto-detects existing, non-empty legacy Go `tdl` storage sources in `data_dir`
    /// without ever creating empty legacy files (`data.kv` or `data/`).
    pub fn detect_sources(data_dir: &Path) -> Vec<LegacySourceKind> {
        let mut found = Vec::new();
        let bolt_dir = data_dir.join("data");
        if let Ok(meta) = std::fs::symlink_metadata(&bolt_dir)
            && !meta.file_type().is_symlink()
            && meta.is_dir()
            && dir_has_non_ignored_file(&bolt_dir)
        {
            found.push(LegacySourceKind::BoltDir(bolt_dir));
        }
        let legacy_kv = data_dir.join("data.kv");
        if let Ok(meta) = std::fs::symlink_metadata(&legacy_kv)
            && !meta.file_type().is_symlink()
            && meta.is_file()
            && meta.len() >= 2048
        {
            found.push(LegacySourceKind::LegacyBboltFile(legacy_kv));
        }
        found
    }

    /// Reads a Go `pkg/kv/bolt` directory (`~/.tdl/data/`), safely skipping OS metadata files
    /// like `.DS_Store` or `Thumbs.db`.
    pub fn read_bolt_dir(dir: &Path) -> Result<LegacyMeta, StorageError> {
        reject_symlink_entry(dir)?;
        let dir_meta = std::fs::symlink_metadata(dir)?;
        if !dir_meta.is_dir() {
            return Err(StorageError::LegacyFormat(format!(
                "'{}' is not a directory",
                dir.display()
            )));
        }

        let mut combined = LegacyMeta::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let name_os = entry.file_name();
            let name = name_os.to_string_lossy();
            if should_skip_bolt_dir_entry(&name) {
                continue;
            }
            let meta = std::fs::symlink_metadata(&path)?;
            if meta.file_type().is_symlink() {
                return Err(StorageError::UnsafePath(format!(
                    "refusing symlink '{}' inside bolt directory",
                    path.display()
                )));
            }
            if !meta.is_file() {
                continue;
            }
            let reader = BboltReader::open(&path)?;
            let mut buckets = reader.read_all_buckets()?;
            if let Some(entries) = buckets.remove(name.as_ref()) {
                combined.insert(name.into_owned(), entries);
            } else {
                for (b_name, entries) in buckets {
                    combined.insert(b_name, entries);
                }
            }
        }
        Ok(combined)
    }

    /// Reads a single Go `pkg/kv/legacy` `data.kv` bbolt file containing one top-level bucket per namespace.
    pub fn read_legacy_bbolt(path: &Path) -> Result<LegacyMeta, StorageError> {
        BboltReader::open(path)?.read_all_buckets()
    }

    /// Reads a Go `pkg/kv/file` JSON KV file.
    pub fn read_file_kv(path: &Path) -> Result<LegacyMeta, StorageError> {
        read_file_kv(path)
    }

    /// Reads a Go-compatible `.backup.tdl` (raw zstd) or encrypted `.backup.tdl.enc` archive
    /// with strict bounded zstd decompression (`max_uncompressed_bytes`).
    pub fn read_backup(
        path: &Path,
        passphrase: Option<&str>,
        max_uncompressed_bytes: usize,
    ) -> Result<LegacyMeta, StorageError> {
        reject_symlink_entry(path)?;
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.is_file() {
            return Err(StorageError::LegacyFormat(format!(
                "backup '{}' is not a regular file",
                path.display()
            )));
        }

        let cap_bytes = max_uncompressed_bytes.min(MAX_BACKUP_UNCOMPRESSED_BYTES);
        let mut file = File::open(path)?;
        let mut prefix = [0u8; 8];
        let n = file.read(&mut prefix)?;

        if n == 8 && &prefix == ENCRYPTED_BACKUP_MAGIC {
            // Encrypted envelope: magic(8) + salt(32) + nonce(12) + ciphertext
            let pass = passphrase
                .filter(|s| !s.is_empty())
                .ok_or(StorageError::BackupAuthFailed)?;
            let mut rest = Vec::new();
            file.take((cap_bytes as u64) + 1024)
                .read_to_end(&mut rest)?;
            let total_hdr_rest = ENCRYPTED_BACKUP_HEADER_LEN - 8;
            if rest.len() < total_hdr_rest + 16 {
                return Err(StorageError::BackupAuthFailed);
            }
            let salt = &rest[0..32];
            let nonce_bytes = &rest[32..44];
            let ciphertext = &rest[44..];
            let key = derive_argon2_key(pass.as_bytes(), salt)?;
            let cipher = ChaCha20Poly1305::new(&Key::from(*key));
            let mut nonce_arr = [0u8; 12];
            nonce_arr.copy_from_slice(nonce_bytes);
            let nonce = Nonce::from(nonce_arr);
            let mut aad = Vec::with_capacity(8 + 32);
            aad.extend_from_slice(&prefix);
            aad.extend_from_slice(salt);
            let compressed = Zeroizing::new(
                cipher
                    .decrypt(
                        &nonce,
                        Payload {
                            msg: ciphertext,
                            aad: &aad,
                        },
                    )
                    .map_err(|_| StorageError::BackupAuthFailed)?,
            );
            decompress_bounded_zstd(std::io::Cursor::new(&compressed[..]), cap_bytes)
        } else {
            // Raw zstd stream (.backup.tdl): rewind and stream-decompress with strict cap.
            drop(file);
            let reopened = File::open(path)?;
            decompress_bounded_zstd(reopened, cap_bytes)
        }
    }

    /// Writes a backup archive atomically with `0o600` permissions (`0o700` parent dir).
    ///
    /// Writes standard Go-compatible `.backup.tdl` (zstd-compressed `kv.Meta` JSON) when
    /// `options.passphrase` is `None`, or `Argon2id` + `ChaCha20Poly1305` encrypted envelope
    /// when `options.passphrase` is `Some`.
    pub fn write_backup(
        meta: &LegacyMeta,
        dst: &Path,
        options: &BackupOptions,
    ) -> Result<(), StorageError> {
        let json = Zeroizing::new(encode_legacy_meta_json(meta)?);
        let level = if options.compression_level == 0 {
            3
        } else {
            options.compression_level.clamp(1, 22)
        };
        let compressed = Zeroizing::new(
            zstd::bulk::compress(&json, level)
                .map_err(|e| StorageError::Io(format!("zstd compression failed: {e}")))?,
        );

        if let Some(ref pass) = options.passphrase {
            if pass.trim().is_empty() {
                return Err(StorageError::BackupAuthFailed);
            }
            let mut salt = [0u8; 32];
            let mut nonce_bytes = [0u8; 12];
            getrandom::fill(&mut salt)
                .map_err(|e| StorageError::Io(format!("CSPRNG failed: {e}")))?;
            getrandom::fill(&mut nonce_bytes)
                .map_err(|e| StorageError::Io(format!("CSPRNG failed: {e}")))?;
            let key = derive_argon2_key(pass.as_bytes(), &salt)?;
            let cipher = ChaCha20Poly1305::new(&Key::from(*key));
            let nonce = Nonce::from(nonce_bytes);
            let mut aad = Vec::with_capacity(8 + 32);
            aad.extend_from_slice(ENCRYPTED_BACKUP_MAGIC);
            aad.extend_from_slice(&salt);
            let ciphertext = cipher
                .encrypt(
                    &nonce,
                    Payload {
                        msg: &compressed,
                        aad: &aad,
                    },
                )
                .map_err(|_| StorageError::BackupAuthFailed)?;

            let mut out = Vec::with_capacity(ENCRYPTED_BACKUP_HEADER_LEN + ciphertext.len());
            out.extend_from_slice(ENCRYPTED_BACKUP_MAGIC);
            out.extend_from_slice(&salt);
            out.extend_from_slice(&nonce_bytes);
            out.extend_from_slice(&ciphertext);
            atomic_write_secure(dst, &out)
        } else {
            atomic_write_secure(dst, &compressed)
        }
    }

    /// Validates and imports a [`LegacyMeta`] bundle into SQLite + [`SecretStore`].
    ///
    /// Executes atomically across both [`SecretStore`] (with pre-import snapshot rollback on any
    /// failure) and SQLite (single transaction).
    pub async fn import_meta(
        storage: &StorageHandle,
        secrets: &SecretStore,
        meta: &LegacyMeta,
        now_ms: i64,
    ) -> Result<MigrationReport, StorageError> {
        let staged = prepare_staged_import(meta)?;
        let mut report = MigrationReport::default();
        let mut rollback_snapshots: Vec<(Namespace, Option<AccountCredentials>)> = Vec::new();
        let mut prepared_items: Vec<PreparedNamespaceImport> = Vec::with_capacity(staged.len());

        for item in staged {
            let ns = item.namespace.clone();
            let app_kind = StorageHandle::app_kind_label(&item.app_profile).to_string();
            let api_id = Some(item.app_profile.api_id());

            let prepared_session = if let Some(ref snapshot) = item.session {
                let (creds, split_meta) = match split_session_snapshot(
                    ns.clone(),
                    &item.app_profile,
                    None,
                    None,
                    snapshot,
                ) {
                    Ok(pair) => pair,
                    Err(e) => {
                        rollback_secrets(secrets, rollback_snapshots);
                        return Err(e);
                    }
                };
                match secrets.store_account_returning_previous(&creds) {
                    Ok(prev) => rollback_snapshots.push((ns.clone(), prev)),
                    Err(e) => {
                        rollback_secrets(secrets, rollback_snapshots);
                        return Err(e);
                    }
                }
                report.sessions_imported += 1;
                Some(PreparedSessionMeta {
                    app_kind: app_kind.clone(),
                    api_id,
                    home_dc: split_meta.home_dc,
                    user_id: None,
                    secret_ref: secrets.secret_ref_for(&ns),
                    dc_endpoints: split_meta.dc_endpoints,
                    updates_state: split_meta.updates_state,
                })
            } else {
                None
            };

            report.peers_imported += item.peers.len();
            report.extras_imported += item.extras.len();
            report.resume_entries_imported += item.resume_entries.len();
            report.namespaces_imported.push(ns.clone());

            prepared_items.push(PreparedNamespaceImport {
                namespace: ns,
                app_kind,
                api_id,
                session: prepared_session,
                peers: item.peers,
                updates_state: item.updates_state,
                channels: item.channels,
                extras: item.extras,
                resume_entries: item.resume_entries,
            });
        }

        if let Err(err) = storage.import_prepared_atomic(prepared_items, now_ms).await {
            rollback_secrets(secrets, rollback_snapshots);
            return Err(err);
        }

        if let Err(err) = storage.flush().await {
            rollback_secrets(secrets, rollback_snapshots);
            return Err(err);
        }

        Ok(report)
    }

    /// Exports all namespaces from SQLite + [`SecretStore`] back into a Go-compatible [`LegacyMeta`].
    pub async fn export_meta(
        storage: &StorageHandle,
        secrets: &SecretStore,
    ) -> Result<LegacyMeta, StorageError> {
        let namespaces = storage.list_namespaces().await?;
        let mut out = LegacyMeta::new();

        for ns_rec in namespaces {
            let ns = &ns_rec.namespace;
            let mut kv = BTreeMap::new();
            kv.insert("app".to_string(), ns_rec.app_kind.as_bytes().to_vec());

            let creds_opt = if let Some((snapshot, creds)) =
                storage.load_session_rehydrated(secrets, ns).await?
            {
                let session_json = encode_gotd_session(&snapshot)?;
                kv.insert("session".to_string(), session_json);
                Some(creds)
            } else {
                match secrets.load_account(ns) {
                    Ok(c) => Some(c),
                    Err(StorageError::SecretNotFound(_)) => None,
                    Err(e) => return Err(e),
                }
            };

            if ns_rec.app_kind == "custom" {
                if let Some(api_id) = ns_rec
                    .api_id
                    .filter(|&id| id > 0)
                    .or_else(|| creds_opt.as_ref().map(|c| c.app_id).filter(|&id| id > 0))
                {
                    kv.insert("app_id".to_string(), api_id.to_string().into_bytes());
                }
                if let Some(ref creds) = creds_opt
                    && !creds.app_hash.trim().is_empty()
                {
                    kv.insert("app_hash".to_string(), creds.app_hash.as_bytes().to_vec());
                }
            }

            for peer in storage.list_peers(ns).await? {
                if let Some(ch) = peer.contacts_hash {
                    kv.insert(
                        "peers:contacts:hash".to_string(),
                        ch.to_string().into_bytes(),
                    );
                }
                if let Some(ref phone) = peer.phone {
                    let prefix = peer_kind_to_gotd_prefix(peer.kind);
                    let pk = GotdPeerKey {
                        prefix: prefix.to_string(),
                        id: peer.id,
                    };
                    let val = serde_json::to_vec(&pk)
                        .map_err(|e| StorageError::LegacyFormat(e.to_string()))?;
                    kv.insert(format!("peers:phone:{phone}"), val);
                }
                if let Some(access_hash) = peer.access_hash {
                    let prefix = peer_kind_to_gotd_prefix(peer.kind);
                    let pv = GotdPeerValue { access_hash };
                    let val = serde_json::to_vec(&pv)
                        .map_err(|e| StorageError::LegacyFormat(e.to_string()))?;
                    kv.insert(format!("peers:key:{prefix}:{}", peer.id), val);
                }
            }

            if let Some(up) = storage.load_updates_state(ns).await? {
                let uid = ns_rec.user_id.unwrap_or(0);
                let state_json = serde_json::to_vec(&GotdUpdatesState {
                    pts: up.pts,
                    qts: up.qts,
                    date: up.date,
                    seq: up.seq,
                })
                .map_err(|e| StorageError::LegacyFormat(e.to_string()))?;
                kv.insert(format!("state:{uid}"), state_json);
                if !up.channels.is_empty() {
                    let mut chan_map: BTreeMap<String, i32> = BTreeMap::new();
                    for c in up.channels {
                        chan_map.insert(c.id.to_string(), c.pts);
                    }
                    let chan_json = serde_json::to_vec(&chan_map)
                        .map_err(|e| StorageError::LegacyFormat(e.to_string()))?;
                    kv.insert(format!("chan:{uid}"), chan_json);
                }
            }

            let (extras, resumes) = storage.load_legacy_extras(ns).await?;
            for (k, v) in extras {
                kv.insert(k, v);
            }
            for (fp, json) in resumes {
                kv.insert(format!("resume:{fp}"), json.into_bytes());
            }

            out.insert(ns.to_string(), kv);
        }

        Ok(out)
    }
}

fn rollback_secrets(
    secrets: &SecretStore,
    snapshots: Vec<(Namespace, Option<AccountCredentials>)>,
) {
    for (ns, prev) in snapshots.into_iter().rev() {
        if let Err(rb_err) = secrets.restore_account(&ns, prev) {
            tracing::warn!(
                %ns,
                error = %rb_err,
                "failed to roll back SecretStore after import_meta failure"
            );
        }
    }
}

fn decompress_bounded_zstd<R: Read>(
    reader: R,
    max_bytes: usize,
) -> Result<LegacyMeta, StorageError> {
    let decoder = zstd::stream::Decoder::new(reader)
        .map_err(|e| StorageError::LegacyFormat(format!("invalid zstd stream: {e}")))?;
    let mut buf = Zeroizing::new(Vec::new());
    decoder
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| StorageError::LegacyFormat(format!("zstd decompression failed: {e}")))?;
    if buf.len() > max_bytes {
        return Err(StorageError::BackupTooLarge {
            limit_bytes: max_bytes,
        });
    }
    parse_legacy_meta_json(&buf)
}

fn should_skip_bolt_dir_entry(name: &str) -> bool {
    name == ".DS_Store" || name == "Thumbs.db" || name.starts_with("._")
}

fn dir_has_non_ignored_file(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_bolt_dir_entry(&name_str) {
            continue;
        }
        if entry.file_type().is_ok_and(|ft| ft.is_file()) {
            return true;
        }
    }
    false
}

struct StagedNamespaceImport {
    namespace: Namespace,
    app_profile: AppProfile,
    session: Option<SessionSnapshot>,
    peers: Vec<CachedPeerRecord>,
    updates_state: Option<SnapshotUpdatesState>,
    channels: Vec<SnapshotChannelState>,
    extras: Vec<(String, Vec<u8>)>,
    resume_entries: Vec<(String, String)>,
}

fn prepare_staged_import(meta: &LegacyMeta) -> Result<Vec<StagedNamespaceImport>, StorageError> {
    let mut staged = Vec::with_capacity(meta.len());

    for (ns_str, kv) in meta {
        let namespace = Namespace::new(ns_str)?;

        let custom_api_id: Option<i32> = match kv.get("app_id") {
            Some(bytes) => {
                let s = std::str::from_utf8(bytes)
                    .map_err(|_| StorageError::LegacyFormat("non-UTF-8 'app_id' key".to_string()))?
                    .trim();
                let id: i32 = s.parse().map_err(|_| {
                    StorageError::LegacyFormat(format!("invalid 'app_id' value '{s}'"))
                })?;
                if id <= 0 {
                    return Err(StorageError::LegacyFormat(format!(
                        "'app_id' must be positive, got {id}"
                    )));
                }
                Some(id)
            }
            None => None,
        };
        let custom_app_hash: Option<Zeroizing<String>> = match kv.get("app_hash") {
            Some(bytes) => {
                let s = std::str::from_utf8(bytes).map_err(|_| {
                    StorageError::LegacyFormat("non-UTF-8 'app_hash' key".to_string())
                })?;
                if s.trim().is_empty() {
                    return Err(StorageError::LegacyFormat(
                        "'app_hash' must not be empty".to_string(),
                    ));
                }
                Some(Zeroizing::new(s.to_string()))
            }
            None => None,
        };

        let app_profile = match kv.get("app") {
            Some(bytes) => {
                let s = std::str::from_utf8(bytes)
                    .map_err(|_| StorageError::LegacyFormat("non-UTF-8 'app' key".to_string()))?
                    .trim();
                match s {
                    "desktop" => AppProfile::desktop(),
                    "builtin" | "" => AppProfile::builtin(),
                    "custom" => {
                        let api_id = custom_api_id.unwrap_or(tdl_core::BUILTIN_APP_ID);
                        let api_hash = custom_app_hash
                            .as_ref()
                            .map(|h| h.as_str().to_string())
                            .unwrap_or_else(|| tdl_core::BUILTIN_APP_HASH.to_string());
                        AppProfile::custom(api_id, api_hash)?
                    }
                    other => {
                        return Err(StorageError::LegacyFormat(format!(
                            "unsupported legacy app profile '{other}'"
                        )));
                    }
                }
            }
            None => AppProfile::builtin(),
        };

        let session = match kv.get("session") {
            Some(raw) if !raw.is_empty() => Some(parse_gotd_session(raw)?),
            _ => None,
        };

        let mut peer_map: BTreeMap<(u8, i64), CachedPeerRecord> = BTreeMap::new();
        let mut updates_state: Option<SnapshotUpdatesState> = None;
        let mut channels: Vec<SnapshotChannelState> = Vec::new();
        let mut extras: Vec<(String, Vec<u8>)> = Vec::new();
        let mut resume_entries: Vec<(String, String)> = Vec::new();

        for (key, val) in kv {
            if key == "app" || key == "app_id" || key == "app_hash" || key == "session" {
                continue;
            }
            if let Some(rest) = key.strip_prefix("peers:key:") {
                let (prefix, id_str) = rest.split_once(':').ok_or_else(|| {
                    StorageError::LegacyFormat(format!("malformed peer key '{key}'"))
                })?;
                let kind = gotd_prefix_to_peer_kind(prefix)?;
                let id: i64 = id_str.parse().map_err(|_| {
                    StorageError::LegacyFormat(format!("invalid peer id in '{key}'"))
                })?;
                let pv: GotdPeerValue = serde_json::from_slice(val).map_err(|e| {
                    StorageError::LegacyFormat(format!("invalid peer value '{key}': {e}"))
                })?;
                peer_map
                    .entry((peer_kind_ord(kind), id))
                    .and_modify(|p| p.access_hash = Some(pv.access_hash))
                    .or_insert(CachedPeerRecord {
                        kind,
                        id,
                        access_hash: Some(pv.access_hash),
                        bot: None,
                        is_self: None,
                        username: None,
                        title: None,
                        phone: None,
                        contacts_hash: None,
                    });
            } else if let Some(phone) = key.strip_prefix("peers:phone:") {
                let pk: GotdPeerKey = serde_json::from_slice(val).map_err(|e| {
                    StorageError::LegacyFormat(format!("invalid phone peer '{key}': {e}"))
                })?;
                let kind = gotd_prefix_to_peer_kind(&pk.prefix)?;
                peer_map
                    .entry((peer_kind_ord(kind), pk.id))
                    .and_modify(|p| p.phone = Some(phone.to_string()))
                    .or_insert(CachedPeerRecord {
                        kind,
                        id: pk.id,
                        access_hash: None,
                        bot: None,
                        is_self: None,
                        username: None,
                        title: None,
                        phone: Some(phone.to_string()),
                        contacts_hash: None,
                    });
            } else if key == "peers:contacts:hash" {
                let s = std::str::from_utf8(val).map_err(|_| {
                    StorageError::LegacyFormat("non-UTF-8 peers:contacts:hash".to_string())
                })?;
                let ch: i64 = s.trim().parse().map_err(|_| {
                    StorageError::LegacyFormat(format!("invalid contacts hash '{s}'"))
                })?;
                extras.push((key.clone(), ch.to_string().into_bytes()));
            } else if key.starts_with("state:") {
                let st: GotdUpdatesState = serde_json::from_slice(val).map_err(|e| {
                    StorageError::LegacyFormat(format!("invalid updates state '{key}': {e}"))
                })?;
                updates_state = Some(SnapshotUpdatesState {
                    pts: st.pts,
                    qts: st.qts,
                    date: st.date,
                    seq: st.seq,
                    channels: Vec::new(),
                });
            } else if key.starts_with("chan:") {
                let map_opt: Option<BTreeMap<String, i32>> =
                    serde_json::from_slice(val).map_err(|e| {
                        StorageError::LegacyFormat(format!("invalid channel state '{key}': {e}"))
                    })?;
                if let Some(map) = map_opt {
                    for (cid_str, pts) in map {
                        let id: i64 = cid_str.parse().map_err(|_| {
                            StorageError::LegacyFormat(format!("invalid channel id '{cid_str}'"))
                        })?;
                        channels.push(SnapshotChannelState { id, pts });
                    }
                }
            } else if let Some(fp) = key.strip_prefix("resume:") {
                let json = String::from_utf8(val.clone()).map_err(|_| {
                    StorageError::LegacyFormat(format!("non-UTF-8 resume entry '{key}'"))
                })?;
                let _: serde_json::Value = serde_json::from_str(&json).map_err(|e| {
                    StorageError::LegacyFormat(format!("invalid JSON in '{key}': {e}"))
                })?;
                resume_entries.push((fp.to_string(), json));
            } else {
                extras.push((key.clone(), val.clone()));
            }
        }

        if let Some(ref mut up) = updates_state
            && !channels.is_empty()
        {
            up.channels = channels.clone();
        }

        staged.push(StagedNamespaceImport {
            namespace,
            app_profile,
            session,
            peers: peer_map.into_values().collect(),
            updates_state,
            channels,
            extras,
            resume_entries,
        });
    }

    Ok(staged)
}

/// Parses a Go `gotd/td/session` JSON blob into a [`SessionSnapshot`].
pub fn parse_gotd_session(raw: &[u8]) -> Result<SessionSnapshot, StorageError> {
    let parsed: GotdSessionFile = serde_json::from_slice(raw)
        .map_err(|e| StorageError::LegacyFormat(format!("invalid gotd session JSON: {e}")))?;
    if parsed.version != 1 {
        return Err(StorageError::LegacyFormat(format!(
            "unsupported gotd session version {} (expected 1)",
            parsed.version
        )));
    }
    let data = parsed.data;
    let home_dc = if data.dc != 0 {
        data.dc
    } else if data.config.this_dc != 0 {
        data.config.this_dc
    } else {
        2
    };

    let auth_key_hex = match data.auth_key.as_deref() {
        Some(b64) if !b64.is_empty() => {
            let bytes =
                Zeroizing::new(STANDARD.decode(b64.as_bytes()).map_err(|e| {
                    StorageError::LegacyFormat(format!("invalid AuthKey b64: {e}"))
                })?);
            if bytes.len() != 256 {
                return Err(StorageError::LegacyFormat(format!(
                    "gotd AuthKey length {} != 256",
                    bytes.len()
                )));
            }
            let mut arr = Zeroizing::new([0u8; 256]);
            arr.copy_from_slice(&bytes);
            Some(encode_hex_256(&arr))
        }
        _ => None,
    };

    let mut primary_v4: BTreeMap<i32, SocketAddrV4> = BTreeMap::new();
    let mut primary_v6: BTreeMap<i32, SocketAddrV6> = BTreeMap::new();
    let mut media_only_endpoints: HashMap<i32, SocketAddr> = HashMap::new();
    let mut cdn_endpoints: HashMap<i32, SocketAddr> = HashMap::new();

    for opt in &data.config.dc_options {
        if opt.tcp_obfuscated_only {
            continue;
        }
        let Ok(ip) = opt.ip_address.parse::<IpAddr>() else {
            continue;
        };
        let Ok(port) = u16::try_from(opt.port) else {
            continue;
        };
        let addr = SocketAddr::new(ip, port);
        if opt.cdn {
            cdn_endpoints.entry(opt.id).or_insert(addr);
        } else if opt.media_only {
            media_only_endpoints.entry(opt.id).or_insert(addr);
        } else {
            match addr {
                SocketAddr::V4(v4) => {
                    primary_v4.entry(opt.id).or_insert(v4);
                }
                SocketAddr::V6(v6) => {
                    primary_v6.entry(opt.id).or_insert(v6);
                }
            }
        }
    }

    if !data.addr.trim().is_empty() {
        let resolved = resolve_gotd_addr(data.addr.trim(), home_dc, &data.config.dc_options)?;
        match resolved {
            SocketAddr::V4(v4) => {
                primary_v4.entry(home_dc).or_insert(v4);
            }
            SocketAddr::V6(v6) => {
                primary_v6.entry(home_dc).or_insert(v6);
            }
        }
    }

    let mut all_primary_dcs: BTreeMap<i32, ()> = BTreeMap::new();
    for id in primary_v4.keys().chain(primary_v6.keys()) {
        all_primary_dcs.insert(*id, ());
    }
    if auth_key_hex.is_some() {
        all_primary_dcs.insert(home_dc, ());
    }

    let mut dc_options = Vec::with_capacity(all_primary_dcs.len());
    for dc_id in all_primary_dcs.keys().copied() {
        let ipv4 = primary_v4
            .get(&dc_id)
            .copied()
            .unwrap_or_else(|| SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0));
        let ipv6 = primary_v6.get(&dc_id).copied().unwrap_or_else(|| {
            if !ipv4.ip().is_unspecified() && ipv4.port() != 0 {
                SocketAddrV6::new(ipv4.ip().to_ipv6_mapped(), ipv4.port(), 0, 0)
            } else {
                SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)
            }
        });
        dc_options.push(SnapshotDcOption {
            id: dc_id,
            ipv4,
            ipv6,
            auth_key_hex: if dc_id == home_dc {
                auth_key_hex.clone()
            } else {
                None
            },
        });
    }

    Ok(SessionSnapshot {
        home_dc,
        dc_options,
        updates_state: SnapshotUpdatesState::default(),
        peers: Vec::new(),
        media_only_endpoints,
        cdn_endpoints,
    })
}

/// Encodes a [`SessionSnapshot`] into Go `gotd/td/session` JSON for `.backup.tdl` export.
pub fn encode_gotd_session(snapshot: &SessionSnapshot) -> Result<Vec<u8>, StorageError> {
    let mut dc_options = Vec::new();
    let mut home_addr = String::new();
    let mut auth_key_b64: Option<String> = None;

    for dc in &snapshot.dc_options {
        if !dc.ipv4.ip().is_unspecified() && dc.ipv4.port() != 0 {
            if dc.id == snapshot.home_dc && home_addr.is_empty() {
                home_addr = dc.ipv4.to_string();
            }
            dc_options.push(GotdDcOption {
                flags: 0,
                ipv6: false,
                media_only: false,
                tcp_obfuscated_only: false,
                cdn: false,
                r#static: false,
                this_port_only: false,
                id: dc.id,
                ip_address: dc.ipv4.ip().to_string(),
                port: i32::from(dc.ipv4.port()),
                secret: None,
            });
        }
        if !dc.ipv6.ip().is_unspecified()
            && dc.ipv6.port() != 0
            && dc.ipv6.ip().to_ipv4_mapped().is_none()
        {
            if dc.id == snapshot.home_dc && home_addr.is_empty() {
                home_addr = dc.ipv6.to_string();
            }
            dc_options.push(GotdDcOption {
                flags: 0,
                ipv6: true,
                media_only: false,
                tcp_obfuscated_only: false,
                cdn: false,
                r#static: false,
                this_port_only: false,
                id: dc.id,
                ip_address: dc.ipv6.ip().to_string(),
                port: i32::from(dc.ipv6.port()),
                secret: None,
            });
        }
        if dc.id == snapshot.home_dc
            && let Some(ref hex) = dc.auth_key_hex
        {
            let key = crate::secrets::decode_hex_256_zeroizing(hex)?;
            auth_key_b64 = Some(STANDARD.encode(key.as_ref()));
        }
    }

    for (&dc_id, &addr) in &snapshot.media_only_endpoints {
        dc_options.push(GotdDcOption {
            flags: 0,
            ipv6: addr.is_ipv6(),
            media_only: true,
            tcp_obfuscated_only: false,
            cdn: false,
            r#static: false,
            this_port_only: false,
            id: dc_id,
            ip_address: addr.ip().to_string(),
            port: i32::from(addr.port()),
            secret: None,
        });
    }
    for (&dc_id, &addr) in &snapshot.cdn_endpoints {
        dc_options.push(GotdDcOption {
            flags: 0,
            ipv6: addr.is_ipv6(),
            media_only: false,
            tcp_obfuscated_only: false,
            cdn: true,
            r#static: false,
            this_port_only: false,
            id: dc_id,
            ip_address: addr.ip().to_string(),
            port: i32::from(addr.port()),
            secret: None,
        });
    }

    let doc = GotdSessionFile {
        version: 1,
        data: GotdSessionData {
            config: GotdConfig {
                blocked_mode: false,
                force_try_ipv6: false,
                date: 0,
                expires: 0,
                test_mode: false,
                this_dc: snapshot.home_dc,
                dc_options,
                dc_txt_domain_name: String::new(),
                tmp_sessions: 0,
                webfile_dc_id: snapshot.home_dc,
            },
            dc: snapshot.home_dc,
            addr: home_addr,
            auth_key: auth_key_b64,
            auth_key_id: None,
            salt: 0,
        },
    };
    serde_json::to_vec(&doc).map_err(|e| StorageError::LegacyFormat(e.to_string()))
}

fn resolve_gotd_addr(
    raw: &str,
    home_dc: i32,
    dc_options: &[GotdDcOption],
) -> Result<SocketAddr, StorageError> {
    if let Ok(sa) = raw.parse::<SocketAddr>() {
        return Ok(sa);
    }
    // `session.TDesktopSession` emits bare IP address in `Data.Addr` without `:port`.
    let ip: IpAddr = raw
        .parse()
        .map_err(|e| StorageError::LegacyFormat(format!("invalid gotd Data.Addr '{raw}': {e}")))?;
    let port = dc_options
        .iter()
        .find(|opt| {
            opt.id == home_dc
                && !opt.tcp_obfuscated_only
                && !opt.cdn
                && opt.ipv6 == ip.is_ipv6()
                && (1..=65535).contains(&opt.port)
        })
        .or_else(|| {
            dc_options.iter().find(|opt| {
                opt.id == home_dc && !opt.tcp_obfuscated_only && (1..=65535).contains(&opt.port)
            })
        })
        .and_then(|opt| u16::try_from(opt.port).ok())
        .unwrap_or(443);
    Ok(SocketAddr::new(ip, port))
}

fn peer_kind_ord(kind: PeerIdKind) -> u8 {
    match kind {
        PeerIdKind::User => 0,
        PeerIdKind::Chat => 1,
        PeerIdKind::Channel => 2,
    }
}

fn gotd_prefix_to_peer_kind(prefix: &str) -> Result<PeerIdKind, StorageError> {
    match prefix {
        "users_" => Ok(PeerIdKind::User),
        "chats_" => Ok(PeerIdKind::Chat),
        "channel_" => Ok(PeerIdKind::Channel),
        other => Err(StorageError::LegacyFormat(format!(
            "unknown gotd peer prefix '{other}'"
        ))),
    }
}

fn peer_kind_to_gotd_prefix(kind: PeerIdKind) -> &'static str {
    match kind {
        PeerIdKind::User => "users_",
        PeerIdKind::Chat => "chats_",
        PeerIdKind::Channel => "channel_",
    }
}

fn null_to_empty_vec<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let opt = Option::<Vec<T>>::deserialize(deserializer)?;
    Ok(opt.unwrap_or_default())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct GotdSessionFile {
    #[serde(rename = "Version")]
    version: i32,
    #[serde(rename = "Data")]
    data: GotdSessionData,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GotdSessionData {
    #[serde(rename = "Config", default)]
    config: GotdConfig,
    #[serde(rename = "DC", default)]
    dc: i32,
    #[serde(rename = "Addr", default)]
    addr: String,
    #[serde(rename = "AuthKey", default)]
    auth_key: Option<String>,
    #[serde(rename = "AuthKeyID", default)]
    auth_key_id: Option<String>,
    #[serde(rename = "Salt", default)]
    salt: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GotdConfig {
    #[serde(rename = "BlockedMode", default)]
    blocked_mode: bool,
    #[serde(rename = "ForceTryIpv6", default)]
    force_try_ipv6: bool,
    #[serde(rename = "Date", default)]
    date: i32,
    #[serde(rename = "Expires", default)]
    expires: i32,
    #[serde(rename = "TestMode", default)]
    test_mode: bool,
    #[serde(rename = "ThisDC", default)]
    this_dc: i32,
    #[serde(rename = "DCOptions", default, deserialize_with = "null_to_empty_vec")]
    dc_options: Vec<GotdDcOption>,
    #[serde(rename = "DCTxtDomainName", default)]
    dc_txt_domain_name: String,
    #[serde(rename = "TmpSessions", default)]
    tmp_sessions: i32,
    #[serde(rename = "WebfileDCID", default)]
    webfile_dc_id: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct GotdDcOption {
    #[serde(rename = "Flags", default)]
    flags: i32,
    #[serde(rename = "Ipv6", default)]
    ipv6: bool,
    #[serde(rename = "MediaOnly", default)]
    media_only: bool,
    #[serde(rename = "TCPObfuscatedOnly", default)]
    tcp_obfuscated_only: bool,
    #[serde(rename = "CDN", default)]
    cdn: bool,
    #[serde(rename = "Static", default)]
    r#static: bool,
    #[serde(rename = "ThisPortOnly", default)]
    this_port_only: bool,
    #[serde(rename = "ID", default)]
    id: i32,
    #[serde(rename = "IPAddress", default)]
    ip_address: String,
    #[serde(rename = "Port", default)]
    port: i32,
    #[serde(rename = "Secret", default)]
    secret: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GotdPeerValue {
    #[serde(rename = "AccessHash")]
    access_hash: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct GotdPeerKey {
    #[serde(rename = "Prefix")]
    prefix: String,
    #[serde(rename = "ID")]
    id: i64,
}

#[derive(Debug, Serialize, Deserialize)]
struct GotdUpdatesState {
    #[serde(rename = "Pts")]
    pts: i32,
    #[serde(rename = "Qts")]
    qts: i32,
    #[serde(rename = "Date")]
    date: i32,
    #[serde(rename = "Seq")]
    seq: i32,
}
