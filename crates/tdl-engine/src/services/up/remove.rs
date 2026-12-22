pub(super) mod checked;
pub(super) mod legacy;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use cap_std::fs::{Dir, Metadata};
use serde::{Deserialize, Serialize};
use tdl_core::TransferId;
#[cfg(windows)]
use tdl_storage::remove_windows_file;
use tdl_storage::{decode_path, encode_path};

use super::discover::{PreparedUploadItem, UploadFile};
use super::{BatchMode, UploadBatchCtx, UploadOptions, UploadRecovery, UploadSummary};
use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::services::file_identity::{FileIdentity, OsIdentity};
use crate::services::plan::fingerprint;

const JOURNAL_PREFIX: &str = "upload_rm_recovery:";
// v0.2.4 records the pending identity before opening the quarantine path.
// A NUL-tagged private reference cannot be opened as a filesystem path by
// those readers, so they preserve the record and suppress duplicate sends.
const PRIVATE_QUARANTINE: &str = "\0tdln-private-v1:";

type PendingSource = (PathBuf, Journal);

pub(super) struct DeliveryScope {
    pub(super) destination: String,
    caption_id: String,
    pub(super) skipped: Vec<PreparedUploadItem>,
    // Check incomplete journals and unreadable sources again at batch admission.
    pub(super) unresolved: HashMap<PathBuf, Vec<Journal>>,
    // Pending deliveries must not be hidden by another batch layout.
    pub(super) pending_batches: HashMap<PathBuf, String>,
    // A pending original album can overlap a different filtered batch.
    pub(super) unconfirmed_from: Option<PathBuf>,
}

impl DeliveryScope {
    pub(super) fn new(
        engine: &EngineHandle,
        peer: &tdl_protocol::PeerRefData,
        topic: Option<i32>,
        raw_caption: &str,
    ) -> Self {
        let destination = fingerprint((
            engine.session_owner(),
            &engine.config().app.namespace,
            peer.kind.as_str(),
            peer.id,
            super::plan::effective_topic(topic),
        ));
        Self {
            destination,
            caption_id: fingerprint(raw_caption),
            skipped: Vec::new(),
            unresolved: HashMap::new(),
            pending_batches: HashMap::new(),
            unconfirmed_from: None,
        }
    }

    pub(super) fn mark_delivered(
        &mut self,
        items: &mut [PreparedUploadItem],
        entries: Vec<PendingSource>,
        mode: BatchMode,
        cancel: &CancelToken,
    ) -> Result<(), EngineError> {
        let mut pending = HashMap::<_, Vec<_>>::new();
        for (path, record) in entries {
            match (&record.destination, &record.caption_id) {
                (Some(peer), _) if peer != &self.destination => continue,
                (Some(_), Some(caption)) => {
                    if caption == &self.caption_id {
                        pending.entry(path).or_default().push(record);
                    }
                }
                _ => self.unresolved.entry(path).or_default().push(record),
            }
        }
        if pending.is_empty() {
            return Ok(());
        }
        for item in items {
            let Some(records) = pending.remove(&item.file.canon_path) else {
                continue;
            };
            if let Err(err) = item.fingerprint(cancel, None, false) {
                if mode != BatchMode::Execute || err.is_canceled() {
                    return Err(err);
                }
                // Let earlier batches proceed. A transient read failure
                // must not make this delivery eligible for a second send.
                self.unresolved
                    .entry(item.file.canon_path.clone())
                    .or_default()
                    .extend(records);
                continue;
            }
            item.cleanup_pending = records.iter().any(|r| r.matches_delivery(item));
        }
        Ok(())
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Journal {
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_parent: Option<OsIdentity>,
    /// For receipts only. Filesystem operations always use the canonical source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    display_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    destination: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    caption_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    photo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thumb_digest: Option<[u8; 32]>,
    quarantine: String,
    identity: FileIdentity,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    restoring: Option<FileIdentity>,
}

impl Journal {
    // Inspect only the directory that received the original approval. If it
    // moves during a long read, even a failed name lookup can be a conflict.
    fn inspect_restore(
        &self,
        source: &Path,
        cancel: &CancelToken,
        verify: impl FnOnce(&Dir) -> Result<Recovery, EngineError>,
    ) -> Result<(Recovery, Option<Dir>), EngineError> {
        let Some(dir) = recovery_parent(source, self.source_parent)? else {
            return Ok((Recovery::BlockedParent, None));
        };
        let verified = verify(&dir);
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        if recovery_parent(source, self.source_parent)?.is_none() {
            return Ok((Recovery::BlockedParent, None));
        }
        let action = verified?;
        let parent = matches!(action, Recovery::Restore(_)).then_some(dir);
        Ok((action, parent))
    }

    pub(super) fn matches_delivery(&self, item: &PreparedUploadItem) -> bool {
        // An interrupted legacy restore holds this name until its recorded
        // replacement is accounted for, even if another file now occupies it.
        if self.destination.is_none() && self.restoring.is_some() {
            return true;
        }
        if self.identity != item.file.identity {
            return false;
        }
        // Incomplete legacy records can only block on source identity.
        if self.destination.is_none() || self.caption_id.is_none() {
            return true;
        }
        // A sent sidecar may already be gone after shared --rm.
        let thumb = item.thumb_digest();
        self.photo == item.kind.is_photo() && (thumb.is_none() || self.thumb_digest == thumb)
    }

    async fn save(&self, engine: &EngineHandle, key: &str) -> Result<(), EngineError> {
        engine
            .storage()
            .save_app_metadata(key, &self.encode()?, tdl_core::now_unix_ms())
            .await?;
        Ok(())
    }

    fn encode(&self) -> Result<String, EngineError> {
        serde_json::to_string(self)
            .map_err(|e| EngineError::Io(format!("serialize upload removal journal: {e}")))
    }

    fn parse(key: &str, raw: &str) -> Result<PendingSource, EngineError> {
        let journal: Self = serde_json::from_str(raw)
            .map_err(|e| EngineError::Io(format!("invalid upload removal journal '{key}': {e}")))?;
        Ok((decode_path(&journal.source)?, journal))
    }

    fn protect_quarantine(&mut self) {
        if !self.quarantine.starts_with(PRIVATE_QUARANTINE) {
            self.quarantine.insert_str(0, PRIVATE_QUARANTINE);
        }
    }

    fn ordinary_quarantine(&self) -> Result<PathBuf, EngineError> {
        let path = self
            .quarantine
            .strip_prefix(PRIVATE_QUARANTINE)
            .unwrap_or(&self.quarantine);
        Ok(decode_path(path)?)
    }

    // v0.2.4 generated independent IDs for the ordinary key and adjacent file.
    fn legacy_stage(&self, key: &str, source: &Path) -> Option<PathBuf> {
        key[JOURNAL_PREFIX.len()..].parse::<TransferId>().ok()?;
        // An approved restore binds the parent and replacement together.
        if self.source_parent.is_some() != self.restoring.is_some()
            || self.identity.sha256.is_none()
        {
            return None;
        }
        let staged = self.ordinary_quarantine().ok()?;
        let stem = staged.file_stem()?.to_str()?;
        let id = stem.strip_prefix(".tdln-rm-")?.parse().ok()?;
        (staged == quarantine_path(source.parent()?, id)).then_some(staged)
    }

    fn legacy_parent(
        identity: FileIdentity,
        source: &Path,
        cancel: &CancelToken,
    ) -> Result<Option<OsIdentity>, EngineError> {
        let parent = source
            .parent()
            .ok_or_else(|| checked::removal_changed(source))?;
        if entry_metadata(parent)?.is_none() {
            return Ok(None);
        }
        // A copy of this directory can contain the same staging names.
        // Identify the original file through the directory we will pin.
        let dir = restore_parent(source)?;
        let name = source
            .file_name()
            .ok_or_else(|| checked::removal_changed(source))?;
        // Either name can reuse the old inode. A verified stage can be
        // cleaned independently, but cannot authorize restoring other bytes.
        if identity.unique_entry_at(&dir, name)?
            && matches!(
                Recovery::source(source, &identity, false, cancel)?,
                Recovery::Source { matched: true, .. }
            )
        {
            return Ok(Some(OsIdentity::directory(&dir)?));
        }
        Ok(None)
    }

    /// A moved legacy entry still needs its original directory before recovery.
    async fn recover(
        &mut self,
        engine: &EngineHandle,
        key: &str,
        source: PathBuf,
        cancel: &CancelToken,
    ) -> Result<Option<RemovalOutcome>, EngineError> {
        let quarantine = self.ordinary_quarantine()?;
        let identity = self.identity;
        if self.restoring.is_some() {
            return self
                .restore_recorded(engine, source, quarantine, None, cancel)
                .await
                .map(Some);
        }
        if quarantine.parent() == source.parent() {
            let previous = self.source_parent;
            if previous.is_none() {
                let source = source.clone();
                let cancel = cancel.clone();
                self.source_parent = tokio::task::spawn_blocking(move || {
                    Self::legacy_parent(identity, &source, &cancel)
                })
                .await
                .map_err(|e| EngineError::Io(e.to_string()))??;
            }
            // Older clients discard records if both names are gone.
            let tagged = self.quarantine.starts_with(PRIVATE_QUARANTINE);
            if identity.sha256.is_some() && (!tagged || previous != self.source_parent) {
                self.protect_quarantine();
                self.save(engine, key).await?;
            }
        }
        let source_parent = self.source_parent;
        if source_parent.is_none()
            && (self.legacy_stage(key, &source).is_none() || legacy::stage_missing(&quarantine)?)
        {
            return Ok(None);
        }
        let data = engine.config().app.data_dir.clone();
        let token = cancel.clone();
        let original = source.clone();
        let result = tokio::task::spawn_blocking(move || {
            let private = checked::private_dir(&data)?;
            recover_ordinary(
                &original,
                &quarantine,
                &private,
                &identity,
                source_parent,
                &token,
            )
        })
        .await
        .map_err(|e| EngineError::Io(format!("upload removal recovery task panicked: {e}")))?;
        if let Ok(RemovalOutcome::PendingRestore(stage, replacement)) = result {
            // The rename and its acknowledgement cannot be atomic. Record
            // the replacement before it can appear in the next upload scan.
            self.quarantine = encode_path(&stage);
            self.protect_quarantine();
            self.restoring = Some(replacement);
            self.save(engine, key).await?;
            return self
                .restore_recorded(engine, source, stage, None, cancel)
                .await
                .map(Some);
        }
        if let Err(EngineError::UnsafePath(message)) = &result
            && source_parent.is_none()
        {
            engine.bus().warn(message.clone());
        }
        result.map(Some)
    }

    fn checked_quarantine(&self, key: &str, data_dir: &Path) -> Result<PathBuf, EngineError> {
        let encoded = self
            .quarantine
            .strip_prefix(PRIVATE_QUARANTINE)
            .ok_or_else(|| {
                EngineError::UnsafePath("expected a private upload quarantine".into())
            })?;
        let path = decode_path(encoded)?;
        let (_, id) = key.rsplit_once(':').expect("scoped journal key");
        if path != quarantine_path(&checked::private_dir(data_dir)?, id.parse()?) {
            return Err(EngineError::UnsafePath(format!(
                "unexpected checked upload quarantine '{}', manual recovery required",
                path.display()
            )));
        }
        Ok(path)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
enum Recovery {
    Quarantined,
    PreviouslyRemoved,
    PreviouslyRestored { linked: bool },
    Restore(FileIdentity),
    BlockedRestore,
    BlockedParent,
    BlockedStage(String),
    Source { placeholder: bool, matched: bool },
}

#[derive(Default)]
pub(super) struct PendingSources {
    pub(super) entries: Vec<PendingSource>,
    pub(super) handled: HashSet<PathBuf>,
}

/// An unresolved source can be rediscovered as a different batch after the
/// other album members have been removed. Keep its exact confirmed identity.
pub(super) async fn pending_sources(
    engine: &EngineHandle,
    ctx: &UploadBatchCtx<'_>,
    opts: &UploadOptions,
    summary: &mut UploadSummary,
    cancel: &CancelToken,
) -> Result<PendingSources, EngineError> {
    let mut pending = PendingSources::default();
    let recover = ctx.mode == BatchMode::Execute;
    // Match receipts before acquiring the removal lock, in normal batch order.
    let confirmed = if recover && opts.remove {
        legacy::confirmed_inputs(engine, ctx, opts, cancel).await?
    } else {
        HashMap::new()
    };
    let _lock = if recover {
        Some(acquire_lock(engine, cancel).await?)
    } else {
        None
    };
    let entries = engine
        .storage()
        .list_app_metadata_prefix(JOURNAL_PREFIX)
        .await?;
    if entries.is_empty() {
        return Ok(pending);
    }
    let inputs = if recover {
        Some(legacy::Inputs::load(engine, opts, cancel).await?)
    } else {
        None
    };
    for (key, raw) in entries {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let (source, mut journal) = match Journal::parse(&key, &raw) {
            Ok(entry) => entry,
            Err(err) => {
                tracing::warn!(key, %err, "preserving invalid upload removal journal");
                continue;
            }
        };
        // Only the original checked invocation can acknowledge its own removals.
        if let Some(inputs) = &inputs
            && !key[JOURNAL_PREFIX.len()..].contains(':')
        {
            let input = confirmed.get(&key).filter(|(original, _)| *original == raw);
            match journal.recover(engine, &key, source.clone(), cancel).await {
                Ok(Some(outcome)) => {
                    let blocked = outcome.blocked_restore().is_some();
                    let keep_journal =
                        blocked || matches!(outcome, RemovalOutcome::RestoredWithAlias(_));
                    if keep_journal
                        || matches!(
                            outcome,
                            RemovalOutcome::Restored | RemovalOutcome::PreviouslyRestored
                        )
                    {
                        // Report actual restores even for implicit thumbnails.
                        // An unrelated occupied name must not block this upload.
                        let path = inputs.find(&source);
                        if !blocked || path.is_some() {
                            outcome.record_restore(
                                path.as_deref().unwrap_or(&source),
                                &journal.ordinary_quarantine()?,
                                &mut summary.recovery,
                            )?;
                        }
                        pending.handled.insert(source);
                    } else if input.is_some() && entry_metadata(&source)?.is_none() {
                        summary.skipped_idempotent += 1;
                        pending.handled.insert(source);
                    }
                    if !keep_journal {
                        engine.storage().delete_app_metadata(&key).await?;
                    }
                    continue;
                }
                Ok(None) => {}
                Err(EngineError::Canceled) => return Err(EngineError::Canceled),
                Err(err) => {
                    tracing::warn!(key, %err, "preserving unresolved upload removal journal")
                }
            }
            let path = match input {
                Some((_, path)) => Some(path.clone()),
                None if opts.remove && legacy::is_thumbnail(&source) => inputs.find(&source),
                None => None,
            };
            if let Some(path) = path.as_deref()
                && journal.report_missing(&key, &source, path, &mut summary.recovery)?
            {
                summary.skipped_idempotent += usize::from(input.is_some());
                pending.handled.insert(source);
                continue;
            }
        }
        if journal.identity.sha256.is_some() {
            pending.entries.push((source, journal));
        }
    }
    Ok(pending)
}

pub(super) struct Removal<'a> {
    pub(super) file: &'a UploadFile,
    pub(super) thumb_digest: Option<[u8; 32]>,
    pub(super) photo: bool,
}

pub(super) async fn remove_batch(
    engine: &EngineHandle,
    files: Vec<Removal<'_>>,
    ctx: &UploadBatchCtx<'_>,
    summary: &mut UploadSummary,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    if files.is_empty() {
        return Ok(());
    }
    // Delivery is already recorded. Honor cancellation while waiting, then
    // finish journaling the whole batch before removing any of its members.
    let _lock = acquire_lock(engine, cancel).await?;
    let prefix = ctx.removal_prefix;
    let private = checked::private_dir(&engine.config().app.data_dir)?;
    let mut entries = Vec::with_capacity(files.len());
    let mut pending = Vec::with_capacity(files.len());
    for removal in files {
        let file = removal.file;
        let id = TransferId::new();
        let local =
            prefix.is_none() && !checked::same_mount(&file.canon_path, &private).unwrap_or(false);
        let quarantine = if local {
            let parent = file.canon_path.parent().expect("canonical source");
            local_stage(&quarantine_path(parent, id))
        } else {
            quarantine_path(&private, id)
        };
        let journal = Journal {
            source: encode_path(&file.canon_path),
            source_parent: file.removal_parent,
            display_path: prefix.map(|_| file.path.display().to_string()),
            destination: prefix.map(|_| ctx.delivery.destination.clone()),
            caption_id: prefix.map(|_| ctx.delivery.caption_id.clone()),
            photo: prefix.is_some() && removal.photo,
            thumb_digest: prefix.and(removal.thumb_digest),
            // Older clients mistake a not-yet-created local directory for
            // an already removed source and can resend the rest of an album.
            quarantine: if local || prefix.is_some() {
                format!("{PRIVATE_QUARANTINE}{}", encode_path(&quarantine))
            } else {
                encode_path(&quarantine)
            },
            identity: file.identity,
            verified: false,
            restoring: None,
        };
        let key = format!("{}{id}", prefix.unwrap_or(JOURNAL_PREFIX));
        entries.push((key.clone(), journal.encode()?));
        pending.push((key, file, quarantine, journal));
    }
    // A retry discovers a different album as soon as one source disappears.
    // Journal the complete authorized set before renaming the first file.
    engine
        .storage()
        .save_app_metadata_batch(entries, tdl_core::now_unix_ms())
        .await?;
    for (key, file, quarantine, mut journal) in pending {
        let source = file.canon_path.clone();
        let identity = file.identity;
        let checked = prefix.map(|_| cancel.clone());
        let parent = journal.source_parent;
        let private = private.clone();
        let (mut result, quarantine) = tokio::task::spawn_blocking(move || {
            let result = with_staging(&quarantine, &private, |stage| {
                execute_removal(&source, stage, &identity, parent, checked.as_ref())
            })?;
            Ok::<_, EngineError>((result, quarantine))
        })
        .await
        .map_err(|e| EngineError::Io(format!("upload source removal task panicked: {e}")))??;
        if let RemovalOutcome::Staged { restore } = result {
            result = journal
                .finish_staged(
                    engine,
                    &key,
                    quarantine.clone(),
                    restore,
                    &mut summary.recovery,
                )
                .await?;
        }
        if result.blocked_restore().is_some() {
            return result.record_restore(&file.canon_path, &quarantine, &mut summary.recovery);
        }
        // The unlink has taken effect even if clearing its journal fails.
        if result == RemovalOutcome::Removed {
            summary.removed_files.push(file.path.clone());
        }
        engine.storage().delete_app_metadata(&key).await?;
        if result == RemovalOutcome::Restored {
            return Err(EngineError::UnsafePath(format!(
                "upload source '{}' changed after upload; refusing to remove it",
                file.path.display()
            )));
        }
    }
    Ok(())
}

async fn acquire_lock(
    engine: &EngineHandle,
    cancel: &CancelToken,
) -> Result<std::fs::File, EngineError> {
    let dir = &engine.config().app.data_dir;
    tdl_storage::ensure_secure_dir(dir)?;
    let path = dir.join("upload-rm.lock");
    let file = tdl_storage::open_secure_rw(&path)?;
    loop {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::select! {
                    () = cancel.cancelled() => return Err(EngineError::Canceled),
                    () = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
                }
            }
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(EngineError::from_io_with_path(
                    path.display().to_string(),
                    err,
                ));
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum RemovalOutcome {
    Staged { restore: Option<FileIdentity> },
    PendingRestore(PathBuf, FileIdentity),
    BlockedRestore,
    BlockedParent,
    Removed,
    Missing,
    Restored,
    PreviouslyRestored,
    RestoredWithAlias(EngineError),
}

impl RemovalOutcome {
    fn blocked_restore(&self) -> Option<Recovery> {
        match self {
            Self::BlockedRestore => Some(Recovery::BlockedRestore),
            Self::BlockedParent => Some(Recovery::BlockedParent),
            _ => None,
        }
    }

    // The link is already visible at the requested name. A failed unlink
    // leaves a cleanup obligation, even though restoration succeeded.
    fn record_restore(
        self,
        source: &Path,
        staged: &Path,
        recovery: &mut UploadRecovery,
    ) -> Result<(), EngineError> {
        let path = staged.display().to_string();
        let name = source.display().to_string();
        if let Some(blocked) = self.blocked_restore() {
            recovery.blocked_restorations.insert(path, name);
            return Err(blocked.conflict(source, staged));
        }
        let result = match self {
            Self::Restored => Ok(()),
            Self::PreviouslyRestored => {
                recovery.previously_restored_files.push(name);
                return Ok(());
            }
            Self::RestoredWithAlias(error) => Err(error),
            _ => unreachable!("restore never removes the source"),
        };
        recovery.restorations.insert(path, name);
        result
    }
}

fn execute_removal(
    source: &Path,
    stage: &StagedEntry<'_>,
    identity: &FileIdentity,
    expected_parent: Option<OsIdentity>,
    checked: Option<&CancelToken>,
) -> Result<RemovalOutcome, EngineError> {
    if checked.is_some_and(CancelToken::is_cancelled) {
        return Err(EngineError::Canceled);
    }
    let parent = verified_parent(source, expected_parent)?;
    if checked.is_some() && !entry_metadata(source)?.is_some_and(|m| m.is_file()) {
        return Err(checked::removal_changed(source));
    }
    match rename_source(source, stage, &parent) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if checked.is_some() {
                return Err(checked::removal_changed(source));
            }
            return Ok(RemovalOutcome::Missing);
        }
        Err(err) => {
            return Err(EngineError::from_io_with_path(
                source.display().to_string(),
                err,
            ));
        }
    }
    if let Some(cancel) = checked {
        return checked::inspect_staged(stage, &stage.required_metadata()?, identity, cancel);
    }
    let remove = || {
        if !stage.matches(identity, &stage.required_metadata()?, None)? {
            return Ok(RemovalOutcome::Restored);
        }
        stage.remove_ordinary(identity)?;
        Ok(RemovalOutcome::Removed)
    };
    let outcome = remove().map_err(|err| restore_after_error(&parent, source, stage, err))?;
    if outcome == RemovalOutcome::Restored {
        restore_source(&parent, stage, source)?;
    }
    Ok(outcome)
}

fn restore_after_error(
    parent: &Dir,
    source: &Path,
    stage: &StagedEntry<'_>,
    err: EngineError,
) -> EngineError {
    match restore_source(parent, stage, source) {
        Ok(()) => err,
        Err(restore) => EngineError::Io(format!(
            "{err}; restoring '{}' from '{}' also failed: {restore}",
            source.display(),
            stage.path.display()
        )),
    }
}

// Rename, recheck and unlink through the same private directory handle.
struct StagedEntry<'a> {
    path: &'a Path,
    dir: Dir,
}

impl<'a> StagedEntry<'a> {
    // Legacy stages live beside the source and move with its directory.
    fn adjacent(path: &'a Path, parent: &Dir) -> std::io::Result<Self> {
        Ok(Self {
            path,
            dir: parent.try_clone()?,
        })
    }

    fn name(&self) -> &std::ffi::OsStr {
        self.path.file_name().expect("quarantine name")
    }

    fn metadata(&self) -> Result<Option<Metadata>, EngineError> {
        optional_entry(self.path, self.dir.symlink_metadata(self.name()))
    }

    fn required_metadata(&self) -> Result<Metadata, EngineError> {
        self.metadata()?
            .ok_or_else(|| checked::changed_quarantine(self.path))
    }

    fn open(&self) -> Result<std::fs::File, EngineError> {
        #[cfg(unix)]
        let file = {
            use rustix::fs::{Mode, OFlags, openat};
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            std::fs::File::from(
                openat(&self.dir, self.name(), flags, Mode::empty())
                    .map_err(std::io::Error::from)?,
            )
        };
        #[cfg(windows)]
        let file = {
            use cap_std::fs::{OpenOptions, OpenOptionsExt as _};
            let mut options = OpenOptions::new();
            options
                .read(true)
                .custom_flags(winx::file::Flags::FILE_FLAG_OPEN_REPARSE_POINT.bits());
            self.dir.open_with(self.name(), &options)?.into_std()
        };
        if !file.metadata()?.is_file() {
            return Err(checked::changed_quarantine(self.path));
        }
        Ok(file)
    }

    fn identity(&self, meta: &Metadata) -> Result<FileIdentity, EngineError> {
        Ok(FileIdentity::from_entry(&self.dir, self.name(), meta)?)
    }

    fn inspect(
        &self,
        meta: &Metadata,
        cancel: Option<&CancelToken>,
    ) -> Result<FileIdentity, EngineError> {
        let mut file = self.identity(meta)?;
        if meta.is_file()
            && let Some(token) = cancel
        {
            file.fingerprint_open(self.path, self.open()?, Some(token), None)?;
        }
        Ok(file)
    }

    fn same_file(&self, identity: &FileIdentity, meta: &Metadata) -> Result<bool, EngineError> {
        #[cfg(unix)]
        return Ok(identity.same_entry(meta));
        #[cfg(windows)]
        Ok(meta.is_file()
            && identity.same_entry(&FileIdentity::entry_file(&self.dir, self.name())?)?)
    }

    fn matches(
        &self,
        identity: &FileIdentity,
        meta: &Metadata,
        cancel: Option<&CancelToken>,
    ) -> Result<bool, EngineError> {
        Ok(meta.is_file()
            && identity.matches_with(self.path, self.identity(meta)?, cancel, || self.open())?)
    }

    #[cfg(unix)]
    fn remove_ordinary(&self, identity: &FileIdentity) -> Result<(), EngineError> {
        if !identity.same_entry(&self.dir.symlink_metadata(self.name())?) {
            return Err(checked::changed_quarantine(self.path));
        }
        self.remove()
    }

    #[cfg(windows)]
    fn remove_ordinary(&self, identity: &FileIdentity) -> Result<(), EngineError> {
        // A local staging directory inherits the source directory's ACL.
        // Bind deletion to the file we verified even if its name is reused.
        let file = self.open()?;
        if !identity.same_entry(&file)? {
            return Err(checked::changed_quarantine(self.path));
        }
        remove_windows_file(&file)
            .map_err(|e| EngineError::from_io_with_path(self.path.display().to_string(), e))
    }

    fn remove(&self) -> Result<(), EngineError> {
        let result = self.dir.remove_file(self.name());
        // Prefer the native unlink that preserves read-only hard links.
        #[cfg(windows)]
        let result = match result {
            Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
                let file = self.open()?;
                remove_windows_file(&file)
            }
            result => result,
        };
        result.map_err(|e| EngineError::from_io_with_path(self.path.display().to_string(), e))
    }
}

fn recovery_action(
    source: &Path,
    stage: &StagedEntry<'_>,
    identity: &FileIdentity,
    checked: bool,
    cancel: &CancelToken,
) -> Result<Recovery, EngineError> {
    // Both modes can cancel verification. Only a checked plan can approve
    // a replacement here, including a symlink or a truncated original.
    let approval = checked.then_some(cancel);
    match stage.metadata()? {
        None => Recovery::source(source, identity, false, cancel),
        Some(meta) if !meta.is_file() => Recovery::replacement(source, stage, &meta, approval),
        Some(meta) if stage.matches(identity, &meta, Some(cancel))? => Ok(Recovery::Quarantined),
        // A fallback reservation can outlive its source. Only offer to
        // restore an empty file if we can identify the truncated original.
        Some(meta) if meta.len() == 0 && identity.size > 0 && identity.sha256.is_some() => {
            match Recovery::source(source, identity, true, cancel)? {
                Recovery::Source { matched: false, .. } if checked => {
                    if !stage.same_file(identity, &meta)? {
                        return Err(checked::changed_quarantine(stage.path));
                    }
                    Recovery::replacement(source, stage, &meta, approval)
                }
                action => Ok(action),
            }
        }
        Some(meta) => Recovery::replacement(source, stage, &meta, approval),
    }
}

fn unresolved_removal(source: &Path, staged: &Path) -> String {
    format!(
        "unresolved upload cleanup for '{}'. Verify the original directory and preserve any replacement at '{}' before acknowledging the record",
        source.display(),
        staged.display()
    )
}

fn occupied_source(source: &Path, quarantine: &Path) -> EngineError {
    EngineError::UnsafePath(format!(
        "upload source '{}' and changed quarantine '{}' both exist, manual recovery required",
        source.display(),
        quarantine.display()
    ))
}

impl Recovery {
    fn blocked(&self) -> bool {
        matches!(
            self,
            Self::BlockedRestore | Self::BlockedParent | Self::BlockedStage(_)
        )
    }

    fn conflict(&self, source: &Path, staged: &Path) -> EngineError {
        match self {
            Self::BlockedParent => changed_parent(source),
            Self::BlockedStage(reason) => EngineError::UnsafePath(reason.clone()),
            _ => occupied_source(source, staged),
        }
    }

    fn replacement(
        source: &Path,
        stage: &StagedEntry<'_>,
        meta: &Metadata,
        checked: Option<&CancelToken>,
    ) -> Result<Self, EngineError> {
        // Ordinary journals never restore symlinks. Private staging can
        // return the entry without opening it or following the link.
        let supported = match checked {
            Some(_) => checked::can_restore(meta),
            None => !meta.is_symlink(),
        };
        if !supported {
            return Err(EngineError::UnsafePath(format!(
                "cannot restore '{}' to '{}', manual recovery required",
                stage.path.display(),
                source.display()
            )));
        }
        if entry_metadata(source)?.is_some() {
            return Ok(Self::BlockedRestore);
        }
        Ok(Self::Restore(stage.inspect(meta, checked)?))
    }

    fn source(
        path: &Path,
        identity: &FileIdentity,
        placeholder: bool,
        cancel: &CancelToken,
    ) -> Result<Self, EngineError> {
        let matched = match entry_metadata(path)? {
            Some(meta) if meta.is_file() => identity.matches(path, &meta, Some(cancel))?,
            _ => false,
        };
        Ok(Self::Source {
            placeholder,
            matched,
        })
    }

    fn apply(
        self,
        source: &Path,
        stage: &StagedEntry<'_>,
        identity: &FileIdentity,
        expected_parent: Option<OsIdentity>,
        checked: Option<&CancelToken>,
    ) -> Result<RemovalOutcome, EngineError> {
        match self {
            Self::PreviouslyRemoved => Ok(RemovalOutcome::Missing),
            Self::PreviouslyRestored { linked } => {
                if linked {
                    // The restored source and private alias share permissions.
                    stage.remove()?;
                }
                Ok(RemovalOutcome::Restored)
            }
            Self::Quarantined if checked.is_some() => Ok(RemovalOutcome::Staged { restore: None }),
            Self::Quarantined => stage
                .remove_ordinary(identity)
                .map(|()| RemovalOutcome::Removed),
            Self::Restore(_) => {
                let parent = verified_parent(source, expected_parent)?;
                restore_into(&parent, stage, source)
            }
            Self::BlockedRestore | Self::BlockedParent | Self::BlockedStage(_) => {
                Err(self.conflict(source, stage.path))
            }
            Self::Source {
                placeholder,
                matched,
            } => {
                if placeholder {
                    stage.remove()?;
                }
                if matched {
                    execute_removal(source, stage, identity, expected_parent, checked)
                } else {
                    Ok(RemovalOutcome::Missing)
                }
            }
        }
    }
}

fn ordinary_stage(source: &Path, recorded: &Path, private: &Path) -> Result<PathBuf, EngineError> {
    let name = recorded
        .file_name()
        .ok_or_else(|| checked::changed_quarantine(recorded))?;
    if recorded.parent() == Some(private) {
        return Ok(recorded.to_owned());
    }
    let adjacent = source.with_file_name(name);
    let local = local_stage(&adjacent);
    if recorded != adjacent && recorded != local {
        return Err(checked::changed_quarantine(recorded));
    }
    Ok(local)
}

fn recover_ordinary(
    source: &Path,
    recorded: &Path,
    private: &Path,
    identity: &FileIdentity,
    expected_parent: Option<OsIdentity>,
    cancel: &CancelToken,
) -> Result<RemovalOutcome, EngineError> {
    // Older journals named an entry directly beside the source. Move it
    // before unlinking and reuse the same private name after a second crash.
    let staged = ordinary_stage(source, recorded, private)?;
    // Only the separate data directory stays in place when the source
    // directory moves. Local and legacy staging names can move with it.
    if recorded.parent() == Some(private)
        && let Some(parent) = source.parent()
        && entry_metadata(parent)?.is_none()
        && entry_metadata(recorded)?.is_none()
    {
        return Ok(RemovalOutcome::Missing);
    }
    let parent = match expected_parent {
        Some(_) => verified_parent(source, expected_parent)?,
        None => restore_parent(source)?,
    };
    let restore = |stage: &StagedEntry<'_>, mut file: FileIdentity| {
        let meta = stage.required_metadata()?;
        if meta.is_symlink() || stage.identity(&meta)? != file {
            return Err(checked::changed_quarantine(stage.path));
        }
        if identity.sha256.is_some() && checked::can_restore(&meta) {
            if meta.is_file() {
                file.fingerprint_open(stage.path, stage.open()?, Some(cancel), None)?;
            }
            return Ok(RemovalOutcome::PendingRestore(stage.path.to_owned(), file));
        }
        restore_into(&parent, stage, source)
    };
    let inspect = |stage: &StagedEntry<'_>| {
        if expected_parent.is_some() {
            return recovery_action(source, stage, identity, false, cancel);
        }
        // An extra link can identify a delivered file but cannot identify
        // its parent. Only unlink the verified stage, never touch the source.
        if let Some(meta) = stage.metadata()?
            && stage.same_file(identity, &meta)?
            && stage.matches(identity, &meta, Some(cancel))?
        {
            return Ok(Recovery::Quarantined);
        }
        Err(EngineError::UnsafePath(unresolved_removal(
            source, stage.path,
        )))
    };
    with_staging(&staged, private, |stage| {
        if staged != recorded {
            let adjacent = StagedEntry::adjacent(recorded, &parent)?;
            if adjacent.metadata()?.is_some() {
                if stage.metadata()?.is_some() {
                    return Err(checked::changed_quarantine(recorded));
                }
                match inspect(&adjacent)? {
                    Recovery::Restore(file) => return restore(&adjacent, file),
                    Recovery::BlockedRestore => return Err(occupied_source(source, recorded)),
                    _ => rename_source(recorded, stage, &parent)?,
                }
            }
        }
        let action = inspect(stage)?;
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        match action {
            Recovery::Restore(file) => restore(stage, file),
            action => action.apply(source, stage, identity, expected_parent, None),
        }
    })
}

fn quarantine_path(parent: &Path, id: TransferId) -> PathBuf {
    parent.join(format!(".tdln-rm-{}.tmp", id.as_uuid().simple()))
}

fn local_stage(path: &Path) -> PathBuf {
    path.with_extension("stage")
        .join(path.file_name().expect("quarantine name"))
}

fn with_staging<T>(
    path: &Path,
    private: &Path,
    run: impl FnOnce(&StagedEntry<'_>) -> Result<T, EngineError>,
) -> Result<T, EngineError> {
    if path.parent() == Some(private) {
        return run(&private_entry(path)?);
    }
    let parent = path.parent().expect("local staging directory");
    let builder = &mut std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(builder, 0o700);
    if let Err(err) = builder.create(parent)
        && err.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(err.into());
    }
    // Never follow links or change permissions on a pre-existing directory.
    let dir = restore_parent(path)?;
    #[cfg(unix)]
    {
        use cap_std::fs::MetadataExt as _;
        use std::os::unix::fs::MetadataExt as _;
        let meta = dir.dir_metadata()?;
        if meta.mode() & 0o077 != 0 || meta.uid() != private.metadata()?.uid() {
            return Err(checked::changed_quarantine(path));
        }
    }
    let pinned = OsIdentity::directory(&dir)?;
    let result = run(&StagedEntry { path, dir });
    // A pending file must survive for the next recovery attempt.
    if verified_parent(path, Some(pinned)).is_ok() {
        let _ = std::fs::remove_dir(parent);
    }
    result
}

fn private_entry(path: &Path) -> std::io::Result<StagedEntry<'_>> {
    let dir = Dir::open_ambient_dir(
        path.parent().expect("quarantine path"),
        cap_std::ambient_authority(),
    )?;
    Ok(StagedEntry { path, dir })
}

fn rename_source(source: &Path, stage: &StagedEntry<'_>, parent: &Dir) -> std::io::Result<()> {
    let name = source.file_name().expect("canonical source");
    let staged = stage.name();
    let private = &stage.dir;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let result =
        crate::disk::rename_noreplace_at(parent, Path::new(name), private, Path::new(staged));
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let result = crate::disk::rename_noreplace(source, stage.path);
    match result {
        Err(err) if err.kind() == std::io::ErrorKind::Unsupported => {
            // Reserve the fallback name only after the journal is durable.
            private.open_with(
                staged,
                cap_std::fs::OpenOptions::new().write(true).create_new(true),
            )?;
            if let Err(err) = parent.rename(name, private, staged) {
                if let Err(cleanup) = private.remove_file(staged)
                    && cleanup.kind() != std::io::ErrorKind::NotFound
                {
                    // Keep the journal even when the source itself was already missing.
                    return Err(std::io::Error::other(format!(
                        "{err}; removing reserved placeholder '{}' also failed: {cleanup}",
                        stage.path.display()
                    )));
                }
                return Err(err);
            }
            Ok(())
        }
        result => result,
    }
}

fn missing_directory(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

pub(super) fn restore_parent(source: &Path) -> Result<Dir, EngineError> {
    let parent = source
        .parent()
        .ok_or_else(|| checked::removal_changed(source))?;
    let root = parent
        .ancestors()
        .last()
        .filter(|root| root.is_absolute())
        .ok_or_else(|| checked::removal_changed(source))?;
    // Preserve a failed lookup even if the original directory returns
    // before the caller can recheck it.
    let open_error = |error: std::io::Error| {
        if missing_directory(&error)
            || (cfg!(windows) && error.kind() == std::io::ErrorKind::InvalidInput)
        {
            changed_parent(source)
        } else {
            error.into()
        }
    };
    let mut dir = Dir::open_ambient_dir(root, cap_std::ambient_authority()).map_err(open_error)?;
    for component in parent.strip_prefix(root).expect("ancestor") {
        dir = tdl_core::open_dir_nofollow_deletable(&dir, Path::new(component))
            .map_err(open_error)?;
    }
    // cap-std's normal Windows directory handle denies delete sharing.
    #[cfg(windows)]
    let dir = dir.open_dir(".").map_err(open_error)?;
    Ok(dir)
}

fn changed_parent(source: &Path) -> EngineError {
    EngineError::UnsafePath(format!(
        "upload source directory changed for '{}', manual recovery required",
        source.display()
    ))
}

fn verified_parent(source: &Path, expected: Option<OsIdentity>) -> Result<Dir, EngineError> {
    let dir = restore_parent(source)?;
    if Some(OsIdentity::directory(&dir)?) != expected {
        return Err(changed_parent(source));
    }
    Ok(dir)
}

// A missing, redirected or replaced parent blocks only this restore.
// The handle still has to match the directory recorded before the move.
fn recovery_parent(
    source: &Path,
    expected: Option<OsIdentity>,
) -> Result<Option<Dir>, EngineError> {
    // The no-follow walk checks each component and the open directory's identity.
    let error = match verified_parent(source, expected) {
        Ok(dir) => return Ok(Some(dir)),
        Err(EngineError::UnsafePath(_)) => return Ok(None),
        Err(error) => error,
    };
    // Distinguish a changed path from an I/O failure in an intact directory.
    let parent = source
        .parent()
        .ok_or_else(|| checked::removal_changed(source))?;
    match parent.canonicalize() {
        Ok(path) if path != parent || path.metadata().is_ok_and(|m| !m.is_dir()) => Ok(None),
        Err(e) if missing_directory(&e) => Ok(None),
        _ => Err(error),
    }
}

fn restore_into(
    parent: &Dir,
    stage: &StagedEntry<'_>,
    source: &Path,
) -> Result<RemovalOutcome, EngineError> {
    use std::io::ErrorKind;

    let name = source
        .file_name()
        .ok_or_else(|| checked::removal_changed(source))?;
    // The handle pins the move, but the receipt names the path. Check both
    // before moving and before acknowledging a successful restoration.
    let pinned = OsIdentity::directory(parent)?;
    let parent_changed = || recovery_parent(source, Some(pinned)).map(|dir| dir.is_none());
    if parent_changed()? {
        return Ok(RemovalOutcome::BlockedParent);
    }
    let finish = |result: std::io::Result<()>| match result {
        Ok(()) if parent_changed()? => Ok(RemovalOutcome::BlockedParent),
        Ok(()) => Ok(RemovalOutcome::Restored),
        // An occupant can disappear again before a second lookup.
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(RemovalOutcome::BlockedRestore),
        Err(e) => Err(EngineError::from(e)),
    };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    match crate::disk::rename_noreplace_at(
        &stage.dir,
        Path::new(stage.name()),
        parent,
        Path::new(name),
    ) {
        Err(e) if e.kind() == ErrorKind::Unsupported => {}
        result => return finish(result),
    }
    // Unix hard_link uses linkat without following the final symlink.
    // Directories still require a no-replace rename.
    let meta = stage.dir.symlink_metadata(stage.name())?;
    if meta.is_dir() || (!cfg!(unix) && !meta.is_file()) {
        return Err(checked::changed_quarantine(stage.path));
    }
    let outcome = finish(stage.dir.hard_link(stage.name(), parent, name))?;
    // The source is already visible. Report it even if the private alias
    // must be removed by a subsequent checked run.
    if outcome == RemovalOutcome::Restored
        && let Err(error) = stage.remove()
    {
        return Ok(RemovalOutcome::RestoredWithAlias(error));
    }
    Ok(outcome)
}

fn restore_source(parent: &Dir, stage: &StagedEntry<'_>, source: &Path) -> Result<(), EngineError> {
    match restore_into(parent, stage, source)? {
        RemovalOutcome::Restored => Ok(()),
        RemovalOutcome::RestoredWithAlias(error) => Err(error),
        RemovalOutcome::BlockedParent => Err(changed_parent(source)),
        RemovalOutcome::BlockedRestore => Err(EngineError::InvalidInput(format!(
            "refusing to overwrite '{}' while restoring upload source",
            source.display()
        ))),
        _ => unreachable!("restore never removes the source"),
    }
}

pub(super) fn entry_metadata(path: &Path) -> Result<Option<std::fs::Metadata>, EngineError> {
    optional_entry(path, std::fs::symlink_metadata(path))
}

fn optional_entry<T>(path: &Path, metadata: std::io::Result<T>) -> Result<Option<T>, EngineError> {
    match metadata {
        Ok(meta) => Ok(Some(meta)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(EngineError::from_io_with_path(
            path.display().to_string(),
            err,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::super::discover::{DiscoveredFile, test_files};
    use super::*;

    fn upload_dir() -> tempfile::TempDir {
        // Removal uses canonical paths. The macOS temporary root can be a symlink.
        let root = std::env::temp_dir().canonicalize().expect("temporary root");
        tempfile::tempdir_in(root).expect("tempdir")
    }

    fn discover(path: &Path) -> DiscoveredFile {
        let mut file = test_files(&[path.to_path_buf()])
            .expect("discover")
            .pop()
            .expect("file");
        file.identity
            .fingerprint(&file.canon_path, None, None)
            .expect("fingerprint");
        file
    }

    fn recover_entry(
        source: &Path,
        path: &Path,
        identity: &FileIdentity,
    ) -> Result<RemovalOutcome, EngineError> {
        recover_ordinary(
            source,
            path,
            path.parent().expect("parent"),
            identity,
            parent_id(source),
            &CancelToken::new(),
        )
    }

    fn parent_id(source: &Path) -> Option<OsIdentity> {
        Some(OsIdentity::directory(&stage(source).dir).expect("source parent"))
    }

    fn remove_entry(
        source: &Path,
        path: &Path,
        identity: &FileIdentity,
    ) -> Result<RemovalOutcome, EngineError> {
        execute_removal(source, &stage(path), identity, parent_id(source), None)
    }

    fn stage(path: &Path) -> StagedEntry<'_> {
        private_entry(path).expect("open staging directory")
    }

    #[test]
    fn recursive_upload_ignores_the_actual_quarantine_path() {
        let dir = upload_dir();
        let quarantine = quarantine_path(dir.path(), TransferId::new());
        std::fs::write(&quarantine, b"pending removal").expect("write");
        let local = local_stage(&quarantine);
        std::fs::create_dir_all(&local).expect("staged directory");
        std::fs::write(local.join("child"), b"keep").expect("child");
        let ordinary = dir.path().join("regular.tmp");
        std::fs::write(&ordinary, b"ordinary").expect("write");
        let files = test_files(&[dir.path().to_owned()]).expect("discover");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, ordinary);
        assert_eq!(discover(&quarantine).path, quarantine);
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_removal_uses_the_original_private_directory() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = upload_dir();
        let root = dir.path();
        let source = root.join("source.bin");
        let local = local_stage(&quarantine_path(root, TransferId::new()));
        let parent = local.parent().expect("local directory");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        with_staging(&local, root, |stage| {
            assert_eq!(parent.metadata()?.mode() & 0o077, 0);
            rename_source(&source, stage, &restore_parent(&source)?)?;
            let action =
                recovery_action(&source, stage, &file.identity, false, &CancelToken::new())?;
            std::fs::rename(parent, root.join("moved"))?;
            std::fs::create_dir(parent)?;
            std::fs::write(&local, b"keep")?;
            action.apply(&source, stage, &file.identity, parent_id(&source), None)
        })
        .expect("finish removal in pinned directory");
        assert_eq!(std::fs::read(&local).expect("replacement"), b"keep");
        assert_eq!(
            std::fs::read_dir(root.join("moved"))
                .expect("moved")
                .count(),
            0
        );
    }

    #[cfg(unix)]
    #[test]
    fn ordinary_rollback_restores_the_changed_source_from_the_open_stage() {
        let dir = upload_dir();
        let root = dir.path();
        let source = root.join("source.bin");
        let local = local_stage(&quarantine_path(root, TransferId::new()));
        let parent = local.parent().expect("local directory");
        std::fs::write(&source, b"sent").expect("original");
        let file = discover(&source);
        std::fs::write(&source, b"unsent change").expect("edit");
        let outcome = with_staging(&local, root, |stage| {
            std::fs::rename(parent, root.join("moved"))?;
            std::fs::create_dir(parent)?;
            std::fs::write(&local, b"unrelated")?;
            execute_removal(&source, stage, &file.identity, parent_id(&source), None)
        });
        assert_eq!(outcome, Ok(RemovalOutcome::Restored));
        assert_eq!(std::fs::read(&source).expect("restored"), b"unsent change");
        assert_eq!(std::fs::read(&local).expect("replacement"), b"unrelated");
    }

    #[test]
    fn an_interrupted_identity_read_is_not_a_confirmed_mismatch() {
        let dir = upload_dir();
        let path = dir.path().join("source.bin");
        std::fs::write(&path, b"confirmed").expect("write");
        let file = discover(&path);
        let meta = std::fs::metadata(&path).expect("stat");
        std::fs::rename(&path, dir.path().join("moved.bin")).expect("move after stat");
        assert!(file.identity.matches(&path, &meta, None).is_err());
    }

    #[test]
    fn cancellation_preserves_the_source_before_and_after_staging() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        let token = CancelToken::new();
        let action = recovery_action(&source, &stage(&quarantine), &file.identity, true, &token)
            .expect("checked cleanup");
        token.cancel();
        assert_eq!(
            action.apply(
                &source,
                &stage(&quarantine),
                &file.identity,
                None,
                Some(&token)
            ),
            Err(EngineError::Canceled)
        );
        assert_eq!(std::fs::read(&source).expect("restored"), b"original");
        assert!(!quarantine.exists());
        std::fs::rename(&source, &quarantine).expect("stage");
        let staged = stage(&quarantine);
        assert_eq!(
            checked::inspect_staged(
                &staged,
                &staged.required_metadata().expect("file"),
                &file.identity,
                &token
            ),
            Err(EngineError::Canceled)
        );
        assert_eq!(
            std::fs::read(&quarantine).expect("still staged"),
            b"original"
        );
        std::fs::rename(&quarantine, &source).expect("return source");
        assert_eq!(
            remove_entry(&source, &quarantine, &file.identity).expect("remove"),
            RemovalOutcome::Removed
        );
        assert!(!source.exists() && !quarantine.exists());
    }

    #[cfg(unix)]
    #[test]
    fn restoration_requires_the_open_directory_at_the_reviewed_path() {
        let dir = upload_dir();
        let root = dir.path();
        let original = root.join("original");
        let renamed = root.join("renamed");
        let staged = root.join("staged");
        let source = original.join("input.bin");
        std::fs::create_dir(&original).expect("source directory");
        std::fs::write(&staged, b"replacement").expect("stage");
        let parent = restore_parent(&source).expect("pin directory");
        let expected = Some(OsIdentity::directory(&parent).expect("original directory"));
        std::fs::rename(&original, &renamed).expect("move directory");
        assert!(matches!(
            verified_parent(&source, expected),
            Err(EngineError::UnsafePath(_))
        ));
        std::fs::write(&original, b"new file").expect("replace parent with a file");
        assert!(
            recovery_parent(&source, expected)
                .expect("check file")
                .is_none()
        );
        assert_eq!(
            std::fs::read(&original).expect("untouched file"),
            b"new file"
        );
        std::fs::remove_file(&original).expect("clear the file");
        std::fs::create_dir(&original).expect("different directory");
        assert!(
            recovery_parent(&source, expected)
                .expect("check replacement")
                .is_none()
        );
        assert_eq!(
            restore_into(&parent, &stage(&staged), &source),
            Ok(RemovalOutcome::BlockedParent)
        );
        assert!(!source.exists() && !renamed.join("input.bin").exists());
        assert_eq!(
            std::fs::read(&staged).expect("still staged"),
            b"replacement"
        );
        std::fs::remove_dir(&original).expect("remove empty replacement");
        std::fs::rename(&renamed, &original).expect("return directory");
        restore_into(&parent, &stage(&staged), &source).expect("restore");
        assert_eq!(std::fs::read(source).expect("read"), b"replacement");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn checked_removal_returns_a_symlink_swapped_during_rename() {
        let dir = upload_dir();
        let root = dir.path();
        let source = root.join("input.bin");
        let staged = root.join("private");
        std::fs::write(&source, b"original").expect("original");
        let file = discover(&source);
        std::os::unix::fs::symlink("missing", &staged).expect("staged link");
        let meta = staged.symlink_metadata().expect("link metadata");
        let token = CancelToken::new();
        let entry = FileIdentity::from_path(&staged, &meta);
        let recover = || recovery_action(&source, &stage(&staged), &file.identity, true, &token);
        let slot = stage(&staged);
        assert_eq!(
            checked::inspect_staged(
                &slot,
                &slot.required_metadata().expect("link"),
                &file.identity,
                &token
            ),
            Ok(RemovalOutcome::Staged {
                restore: Some(entry)
            })
        );
        let parent = restore_parent(&source).expect("parent");
        let outcome = restore_into(&parent, &stage(&staged), &source).expect("no-replace move");
        assert_eq!(recover(), Ok(Recovery::BlockedRestore));
        assert_eq!(std::fs::read(&source).expect("occupied"), b"original");
        std::fs::rename(&source, root.join("moved")).expect("vacate");
        assert_eq!(outcome, RemovalOutcome::BlockedRestore);
        assert!(recover_entry(&source, &staged, &file.identity).is_err());
        assert_eq!(
            recover().expect("review interrupted move"),
            Recovery::Restore(entry)
        );
        restore_into(&parent, &stage(&staged), &source).expect("restore the staged entry");
        assert_eq!(
            source.read_link().expect("restored link"),
            Path::new("missing")
        );
        assert!(!staged.is_symlink());
    }

    #[test]
    fn removal_restores_a_replacement() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write original");
        let file = discover(&source);
        std::fs::write(&source, b"replacement").expect("write replacement");
        assert_eq!(
            remove_entry(&source, &quarantine, &file.identity).expect("restore"),
            RemovalOutcome::Restored
        );
        assert_eq!(std::fs::read(&source).expect("read source"), b"replacement");
        assert!(!quarantine.exists());
    }

    #[test]
    fn removal_restores_same_length_edit_with_restored_mtime() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"first").expect("write first");
        let file = discover(&source);
        let legacy_parent = || {
            Journal::legacy_parent(file.identity, &source, &CancelToken::new())
                .expect("inspect source")
        };
        assert_eq!(legacy_parent(), parent_id(&source));
        let saved = std::fs::FileTimes::new().set_modified(
            std::fs::metadata(&source)
                .expect("meta")
                .modified()
                .expect("mtime"),
        );
        std::fs::write(&source, b"other").expect("rewrite in place");
        std::fs::File::options()
            .write(true)
            .open(&source)
            .expect("open")
            .set_times(saved)
            .expect("restore mtime");
        assert_eq!(legacy_parent(), None);
        assert_eq!(
            remove_entry(&source, &quarantine, &file.identity).expect("restore"),
            RemovalOutcome::Restored
        );
        assert_eq!(std::fs::read(&source).expect("read source"), b"other");
        assert!(!quarantine.exists());
    }

    #[test]
    fn cleanup_failure_restores_bytes_without_overwriting_a_new_source() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&quarantine, b"original").expect("quarantine");
        std::fs::write(&source, b"replacement").expect("new source");
        let parent = restore_parent(&source).expect("parent");
        let rollback = || {
            restore_after_error(
                &parent,
                &source,
                &stage(&quarantine),
                EngineError::Io("read failed".into()),
            )
        };
        let message = rollback().to_string();
        assert!(message.contains("read failed") && message.contains("also failed"));
        assert_eq!(std::fs::read(&source).expect("new source"), b"replacement");
        assert_eq!(std::fs::read(&quarantine).expect("old source"), b"original");

        std::fs::remove_file(&source).expect("free original name");
        assert!(matches!(rollback(), EngineError::Io(msg) if msg == "read failed"));
        assert_eq!(std::fs::read(&source).expect("restored"), b"original");
        assert!(!quarantine.exists());
    }

    #[test]
    fn recovery_completes_a_journal_written_before_rename() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        recover_entry(&source, &quarantine, &file.identity).expect("recover");
        assert!(!source.exists() && !quarantine.exists());
    }

    #[test]
    fn recovery_cleans_a_windows_placeholder_before_rename() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        std::fs::write(&quarantine, b"").expect("write placeholder");
        let file = discover(&source);
        recover_entry(&source, &quarantine, &file.identity).expect("recover");
        assert!(!source.exists() && !quarantine.exists());
    }

    #[test]
    fn missing_source_does_not_get_replaced_by_an_empty_placeholder() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        std::fs::write(&quarantine, b"").expect("placeholder");
        let file = discover(&source);
        let token = CancelToken::new();
        let inspect = || {
            recovery_action(
                &file.canon_path,
                &stage(&quarantine),
                &file.identity,
                true,
                &token,
            )
        };
        assert!(matches!(
            inspect(),
            Ok(Recovery::Source { matched: true, .. })
        ));
        let moved = dir.path().join("moved.bin");
        std::fs::rename(&source, &moved).expect("move");
        assert!(matches!(inspect(), Err(EngineError::UnsafePath(_))));
        assert!(quarantine.exists() && !source.exists());
        recover_entry(&source, &quarantine, &file.identity).expect("recover");
        assert!(!source.exists() && !quarantine.exists());

        std::fs::rename(&moved, &quarantine).expect("stage");
        std::fs::write(&quarantine, b"").expect("truncate");
        assert!(
            matches!(inspect(), Ok(Recovery::Restore(id)) if id.size == 0 && id.sha256.is_some())
        );
    }

    #[test]
    fn recovery_legacy_journal_preserves_bytes() {
        for moved in [false, true] {
            let dir = upload_dir();
            let source = dir.path().join("source.bin");
            let q = dir.path().join("q");
            std::fs::write(&source, b"unsent").expect("write");
            let mut legacy = discover(&source).identity;
            // Journals persisted before content digests existed carry no fingerprint.
            legacy.sha256 = None;
            if moved {
                std::fs::rename(&source, &q).expect("simulate interrupted rename");
            }
            recover_entry(&source, &q, &legacy).expect("recover");
            assert_eq!(std::fs::read(&source).expect("source kept"), b"unsent");
            assert!(!q.exists());
        }
    }

    #[test]
    fn failed_alias_cleanup_preserves_the_restoration_receipt() {
        let mut recovery = UploadRecovery::default();
        let error = EngineError::Io("alias still linked".into());
        let result = RemovalOutcome::RestoredWithAlias(error.clone()).record_restore(
            Path::new("source"),
            Path::new("staged"),
            &mut recovery,
        );
        assert_eq!(result, Err(error));
        assert_eq!(recovery.restorations["staged"], "source");
    }

    #[test]
    fn recovery_finishes_an_interrupted_removal() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        std::fs::rename(&source, &quarantine).expect("simulate interrupted rename");
        let staged = stage(&quarantine);
        let original_entry = || {
            file.identity
                .unique_entry_at(&staged.dir, staged.name())
                .expect("staged identity")
        };
        std::fs::hard_link(&quarantine, &source).expect("second name");
        assert!(!original_entry());
        let private = upload_dir();
        let cancel = CancelToken::new();
        cancel.cancel();
        for parent in [None, parent_id(&source)] {
            assert_eq!(
                recover_ordinary(
                    &source,
                    &quarantine,
                    private.path(),
                    &file.identity,
                    parent,
                    &cancel
                ),
                Err(EngineError::Canceled)
            );
            assert!(source.exists() && quarantine.exists());
        }
        std::fs::remove_file(&source).expect("remove second name");
        assert!(original_entry());
        let action = recovery_action(&source, &staged, &file.identity, false, &CancelToken::new())
            .expect("verify");
        let original = dir.path().join("saved.bin");
        std::fs::rename(&quarantine, &original).expect("move verified file");
        std::fs::write(&quarantine, b"keep").expect("replacement");
        assert!(!original_entry());
        assert!(
            action
                .apply(&source, &staged, &file.identity, parent_id(&source), None)
                .is_err()
        );
        assert_eq!(std::fs::read(&quarantine).expect("preserved"), b"keep");
        std::fs::rename(&quarantine, dir.path().join("kept.bin")).expect("move replacement");
        std::fs::rename(original, &quarantine).expect("return verified file");
        recover_entry(&source, &quarantine, &file.identity).expect("recover");
        assert!(!original_entry());
        assert!(!source.exists() && !quarantine.exists());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn ordinary_recovery_returns_a_directory_without_replacing_a_new_source() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let staged = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"new source").expect("write");
        let file = discover(&source);
        std::fs::create_dir(&staged).expect("stage directory");
        std::fs::write(staged.join("child"), b"kept").expect("child");
        assert!(recover_entry(&source, &staged, &file.identity).is_err());
        assert_eq!(std::fs::read(&source).expect("occupied"), b"new source");
        std::fs::rename(&source, dir.path().join("moved")).expect("vacate");
        let pending = recover_entry(&source, &staged, &file.identity).expect("inspect");
        let RemovalOutcome::PendingRestore(path, identity) = pending else {
            panic!("restore needs a journal entry");
        };
        assert_eq!(path, staged);
        assert!(!source.exists());
        assert_eq!(
            checked::restored_source(identity, &source, &stage(&path), &CancelToken::new()),
            Ok(Recovery::Restore(identity))
        );
        let parent = restore_parent(&source).expect("open parent");
        assert_eq!(
            restore_into(&parent, &stage(&path), &source),
            Ok(RemovalOutcome::Restored)
        );
        assert_eq!(std::fs::read(source.join("child")).expect("child"), b"kept");
        assert!(!staged.exists());
    }

    #[cfg(windows)]
    #[test]
    fn restoring_a_readonly_file_preserves_its_attributes_and_other_links() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let dir = upload_dir();
        let root = dir.path();
        let source = root.join("source.bin");
        let staged = root.join("quarantine.tmp");
        std::fs::write(&staged, b"original").expect("write");
        let mut permissions = staged.metadata().expect("metadata").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&staged, permissions).expect("set readonly");
        let parent = restore_parent(&source).expect("parent");
        assert_eq!(
            restore_into(&parent, &stage(&staged), &source).expect("restore"),
            RemovalOutcome::Restored
        );
        assert!(!staged.exists());
        assert!(
            source
                .metadata()
                .expect("restored")
                .permissions()
                .readonly()
        );

        // Deny delete sharing on the alias itself. A reader of a different
        // hard link need not prevent this name from being unlinked.
        std::fs::hard_link(&source, &staged).expect("alias");
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&staged)
            .expect("block deletion");
        assert!(remove_windows_file(&reader).is_err());
        drop(reader);
        assert!(staged.metadata().expect("blocked").permissions().readonly());

        // Reusing the old name must not target its new file.
        let file = crate::disk::open_regular_file(&staged, "alias").expect("open alias");
        let moved = root.join("moved.tmp");
        std::fs::rename(&staged, &moved).expect("move alias");
        std::fs::write(&staged, b"keep").expect("replacement");
        remove_windows_file(&file).expect("unlink alias");
        drop(file);
        assert!(!moved.exists() && source.metadata().expect("source").permissions().readonly());
        assert_eq!(std::fs::read(&staged).expect("read"), b"keep");
    }

    #[cfg(windows)]
    #[test]
    fn removal_and_recovery_clear_windows_readonly_attributes() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let mut permissions = std::fs::metadata(&source).expect("metadata").permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&source, permissions).expect("set readonly");
        let file = discover(&source);
        assert_eq!(
            remove_entry(&source, &quarantine, &file.identity).expect("remove"),
            RemovalOutcome::Removed
        );

        let recovery_source = dir.path().join("recovery.bin");
        let recovery_quarantine = dir.path().join("recovery-quarantine.tmp");
        std::fs::write(&recovery_source, b"original").expect("write recovery");
        let recovery_file = discover(&recovery_source);
        std::fs::rename(&recovery_source, &recovery_quarantine).expect("rename recovery");
        let mut permissions = std::fs::metadata(&recovery_quarantine)
            .expect("quarantine metadata")
            .permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&recovery_quarantine, permissions)
            .expect("set quarantine readonly");
        recover_entry(
            &recovery_source,
            &recovery_quarantine,
            &recovery_file.identity,
        )
        .expect("recover readonly quarantine");
        assert!(!recovery_source.exists() && !recovery_quarantine.exists());
    }

    #[test]
    fn recovery_preserves_a_new_file_at_the_source_path() {
        let dir = upload_dir();
        let source = dir.path().join("source.bin");
        let quarantine = dir.path().join("quarantine.tmp");
        std::fs::write(&source, b"original").expect("write");
        let file = discover(&source);
        std::fs::rename(&source, &quarantine).expect("simulate interrupted rename");
        std::fs::write(&source, b"replacement").expect("write replacement");
        recover_entry(&source, &quarantine, &file.identity).expect("recover");
        assert_eq!(std::fs::read(&source).expect("read source"), b"replacement");
        assert!(!quarantine.exists());
    }
}
