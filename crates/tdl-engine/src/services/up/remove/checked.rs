//! Resume an interrupted, confirmed removal without scanning a new upload batch.

use super::{JOURNAL_PREFIX, Journal, Recovery, RemovalOutcome, acquire_lock, recovery_action};
use crate::services::file_identity::FileIdentity;
use crate::services::plan::fingerprint;
use crate::services::up::{BatchMode, UploadOptions, UploadPreview, UploadSummary};
use crate::{CancelToken, EngineError, EngineHandle};
use std::path::{Path, PathBuf};
use tdl_storage::{decode_path, encode_path};

pub(super) fn private_dir(dir: &Path) -> Result<PathBuf, EngineError> {
    tdl_storage::reject_symlink_entry(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if dir.metadata()?.mode() & 0o077 != 0 {
            return Err(EngineError::UnsafePath(
                "checked --rm requires a private data directory".into(),
            ));
        }
    }
    Ok(std::fs::canonicalize(dir)?)
}

// Linux refuses renames across bind mounts even when st_dev is identical.
#[cfg(target_os = "linux")]
fn mount_id(path: &Path) -> Result<u64, EngineError> {
    use rustix::fs::{AtFlags, CWD, StatxFlags, statx};

    let mask = StatxFlags::MNT_ID;
    let info = statx(CWD, path, AtFlags::SYMLINK_NOFOLLOW, mask)
        .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e.into()))?;
    if info.stx_mask & mask.bits() == 0 {
        return Err(EngineError::UnsafePath(format!(
            "cannot verify the mount for '{}'. Preview again without --rm",
            path.display()
        )));
    }
    Ok(info.stx_mnt_id)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn mount_id(path: &Path) -> Result<u64, EngineError> {
    use std::os::unix::fs::MetadataExt as _;
    Ok(std::fs::symlink_metadata(path)?.dev())
}

/// Check every planned move before sending the first batch. The rename itself
/// remains authoritative if a mount changes or a filesystem refuses the move.
#[cfg(any(unix, windows))]
pub(in crate::services::up) async fn check_volume(
    engine: &EngineHandle,
    paths: Vec<PathBuf>,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    if paths.is_empty() {
        return Ok(());
    }
    let dir = engine.config().app.data_dir.clone();
    let cancel = cancel.clone();
    tokio::task::spawn_blocking(move || {
        let root = private_dir(&dir)?;
        #[cfg(unix)]
        let mount = mount_id(&root)?;
        for path in paths {
            if cancel.is_cancelled() {
                return Err(EngineError::Canceled);
            }
            #[cfg(unix)]
            let same = mount_id(&path)? == mount;
            #[cfg(windows)]
            let same = std::fs::canonicalize(&path)?.components().next() == root.components().next();
            if !same {
                return Err(EngineError::UnsafePath(format!(
                    "checked --rm requires '{}' and the private data directory on the same filesystem mount. Preview again without --rm",
                    path.display()
                )));
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| EngineError::Io(e.to_string()))?
}

/// Keep checked journals outside the prefix that older clients auto-recover.
/// A checked retry only sees this account and the same invocation.
pub(in crate::services::up) fn prefix(
    engine: &EngineHandle,
    opts: &UploadOptions,
) -> Result<String, EngineError> {
    let paths = opts
        .paths
        .iter()
        .map(|p| std::path::absolute(p).map(|p| encode_path(&p)))
        .collect::<Result<Vec<_>, _>>()?;
    let scope = fingerprint((
        engine.session_owner(),
        &opts.namespace,
        paths,
        &opts.chat,
        opts.topic_id,
        &opts.caption,
        &opts.include_exts,
        &opts.exclude_exts,
        opts.photo,
        opts.group,
        opts.restart,
    ));
    Ok(format!("{JOURNAL_PREFIX}checked:{scope}:"))
}

struct Entry {
    key: String,
    source: PathBuf,
    display_path: String,
    quarantine: PathBuf,
    identity: FileIdentity,
    action: Recovery,
}

impl Entry {
    fn inspect(
        (key, raw): (String, String),
        data_dir: &Path,
        cancel: &CancelToken,
    ) -> Result<Self, EngineError> {
        let journal = Journal::parse(&key, &raw)?;
        let source = decode_path(&journal.source)?;
        let quarantine = journal.checked_quarantine(&key, data_dir)?;
        let identity = journal.identity;
        let action = recovery_action(&source, &quarantine, &identity, Some(cancel))?;
        if action == Recovery::Restore {
            return Err(EngineError::UnsafePath(format!(
                "changed upload quarantine '{}', manual recovery required",
                quarantine.display()
            )));
        }
        Ok(Self {
            key,
            display_path: journal
                .display_path
                .unwrap_or_else(|| source.display().to_string()),
            source,
            quarantine,
            identity,
            action,
        })
    }

    fn removal(&self) -> Option<&Path> {
        match self.action {
            Recovery::Quarantined => Some(&self.quarantine),
            Recovery::Source { matched: true, .. } => Some(&self.source),
            _ => None,
        }
    }

    fn record(&self, summary: &mut UploadSummary) -> Option<PathBuf> {
        let Some(path) = self.removal() else {
            // A crash after unlink and a missing or replaced input can leave
            // the same journal. Never credit this run with an unverified unlink.
            summary.unconfirmed_removals.push(self.display_path.clone());
            return None;
        };
        let name = path.display().to_string();
        if name != self.display_path {
            summary
                .cleanup_sources
                .insert(name, self.display_path.clone());
        }
        Some(path.to_owned())
    }

    fn finish(self, cancel: &CancelToken) -> Result<Self, EngineError> {
        let changed = || {
            EngineError::execution_change(serde_json::json!({
                "field": "would_remove_files", "source_path": self.source.display().to_string()
            }))
        };
        let current =
            recovery_action(&self.source, &self.quarantine, &self.identity, Some(cancel))?;
        if current != self.action {
            return Err(changed());
        }
        let removed = self.removal();
        let result = current.apply(&self.source, &self.quarantine, &self.identity, Some(cancel))?;
        if (result == RemovalOutcome::Removed) != removed.is_some() {
            return Err(changed());
        }
        Ok(self)
    }
}

pub(in crate::services::up) async fn resume(
    engine: &EngineHandle,
    opts: &UploadOptions,
    mode: BatchMode,
    prefix: &str,
    cancel: &CancelToken,
) -> Result<Option<UploadSummary>, EngineError> {
    let entries = engine.storage().list_app_metadata_prefix(prefix).await?;
    if entries.is_empty() {
        return Ok(None);
    }
    let id = fingerprint(&entries);
    let token = cancel.clone();
    let data_dir = engine.config().app.data_dir.clone();
    let pending = tokio::task::spawn_blocking(move || {
        entries
            .into_iter()
            .map(|entry| Entry::inspect(entry, &data_dir, &token))
            .collect::<Result<Vec<_>, _>>()
    })
    .await
    .map_err(|e| EngineError::Io(e.to_string()))??;
    let mut view = UploadPreview::default();
    for entry in &pending {
        let path = entry.record(&mut view.summary);
        view.summary.would_remove_files.extend(path);
    }
    if mode == BatchMode::Preview {
        return Ok(Some(view.summary));
    }
    let plan = view.snapshot(
        engine,
        opts.caption.as_deref().unwrap_or(""),
        true,
        opts.restart,
        &[],
        Some(id.clone()),
    );
    if mode != BatchMode::Preflight {
        view.summary.plan = Some(plan);
        return Ok(Some(view.summary));
    }
    let expected = opts.expected_plan.as_ref().expect("checked cleanup");
    let (receipt, _locks) = expected.begin(plan, engine, cancel).await?;
    #[cfg(any(unix, windows))]
    check_volume(engine, view.summary.would_remove_files, cancel).await?;
    let mut summary = UploadSummary {
        receipt: Some(receipt),
        ..Default::default()
    };
    let result = finish(engine, prefix, id, pending, &mut summary, cancel).await;
    summary.finish_checked(result).map(Some)
}

async fn finish(
    engine: &EngineHandle,
    prefix: &str,
    id: String,
    pending: Vec<Entry>,
    summary: &mut UploadSummary,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    let _lock = acquire_lock(engine, cancel).await?;
    if fingerprint(engine.storage().list_app_metadata_prefix(prefix).await?) != id {
        return Err(EngineError::execution_change(
            serde_json::json!({"field":"cleanup_id"}),
        ));
    }
    for entry in pending {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let token = cancel.clone();
        let done = tokio::task::spawn_blocking(move || entry.finish(&token))
            .await
            .map_err(|e| EngineError::Io(e.to_string()))??;
        let path = done.record(summary);
        summary.removed_files.extend(path);
        engine.storage().delete_app_metadata(&done.key).await?;
    }
    Ok(())
}
