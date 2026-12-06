use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tdl_core::{Namespace, TransferId};
use tdl_protocol::{AudioMeta, PeerRefData, SendMediaRequest, VideoMeta, encode_hex_lower};

use crate::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::mp4;
use crate::scheduler::{KernelUploadRequest, now_unix_ms};
use crate::services::{
    deterministic_transfer_id, ext_filters, html, matches_ext_filters, mime, peer_kind_tag,
    resolve_peer_str, retry_on_flood,
};

const MAX_GROUP_SIZE: usize = 10;

/// Headless options for `EngineHandle::submit_upload`.
#[derive(Debug, Clone, Default)]
pub struct UploadOptions {
    pub namespace: Namespace,
    pub paths: Vec<PathBuf>,
    pub include_exts: Vec<String>,
    pub exclude_exts: Vec<String>,
    pub chat: Option<String>,
    pub topic_id: Option<i32>,
    pub caption: Option<String>,
    pub photo: bool,
    pub group: bool,
    pub remove: bool,
    pub restart: bool,
}

/// Per-file result recorded after `send_media` confirms delivery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedItemResult {
    pub source_path: PathBuf,
    pub thumb_path: Option<PathBuf>,
    pub target: PeerRefData,
    pub sent_message_ids: Vec<i32>,
}

/// Summary returned by `EngineHandle::submit_upload`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UploadSummary {
    pub uploaded: Vec<UploadedItemResult>,
    pub skipped_idempotent: usize,
    pub removed_files: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UploadKind {
    Photo,
    Video(VideoMeta),
    Audio,
    Document,
}

impl UploadKind {
    fn is_photo(self) -> bool {
        matches!(self, Self::Photo)
    }

    fn can_group_with(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Photo, Self::Photo | Self::Video(_))
                | (Self::Video(_), Self::Photo | Self::Video(_))
                | (Self::Audio, Self::Audio)
                | (Self::Document, Self::Document)
        )
    }
}

#[derive(Debug, Clone)]
struct DiscoveredFile {
    path: PathBuf,
    canon_path: PathBuf,
    size: u64,
    mtime_secs: i64,
    mtime_subsec_nanos: u32,
    thumb_path: Option<PathBuf>,
    thumb_meta: Option<(u64, i64, u32)>,
    thumb_mime: Option<&'static str>,
}

#[derive(Debug, Clone)]
struct PreparedUploadItem {
    file: DiscoveredFile,
    upload_name: String,
    stem: String,
    mime_type: String,
    kind: UploadKind,
    audio_meta: Option<AudioMeta>,
}

#[derive(Debug, Serialize, Deserialize)]
struct UploadIdemRecord {
    completed: bool,
    sent_message_ids: Vec<i32>,
    // Older records only knew the timestamp at second resolution.
    #[serde(default)]
    mtime_subsec_nanos: Vec<u32>,
}

pub(crate) async fn submit_upload(
    engine: &EngineHandle,
    opts: UploadOptions,
    cancel: CancelToken,
) -> Result<UploadSummary, EngineError> {
    if opts.paths.is_empty() {
        return Err(EngineError::InvalidInput(
            "missing upload paths".to_string(),
        ));
    }
    if opts.topic_id.is_some_and(|t| t < 0) {
        return Err(EngineError::InvalidInput(
            "--topic must be positive".to_string(),
        ));
    }
    let topic_id = opts.topic_id.filter(|&t| t > 0);
    if topic_id.is_some() && opts.chat.is_none() {
        return Err(EngineError::InvalidInput(
            "--chat should be set when --topic is set".to_string(),
        ));
    }
    let (include_exts, exclude_exts) = ext_filters(&opts.include_exts, &opts.exclude_exts)?;

    let paths_for_scan = opts.paths;
    let discovered = tokio::task::spawn_blocking(move || {
        collect_upload_files(&paths_for_scan, &include_exts, &exclude_exts)
    })
    .await
    .map_err(|e| EngineError::Io(format!("upload file discovery task panicked: {e}")))??;
    if discovered.is_empty() {
        return Err(EngineError::InvalidInput(
            "no eligible files found to upload".to_string(),
        ));
    }

    let target_peer = resolve_peer_str(engine, opts.chat.as_deref().unwrap_or(""), &cancel).await?;
    let raw_caption = opts.caption.as_deref().unwrap_or("");
    let (caption, caption_entities) = if !raw_caption.trim().is_empty() {
        html::parse_telegram_html(raw_caption)?
    } else {
        (String::new(), Vec::new())
    };

    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    let photo = opts.photo;
    let prepared = tokio::task::spawn_blocking(move || {
        discovered
            .into_iter()
            .map(|file| prepare_upload_item(file, photo))
            .collect::<Result<Vec<_>, _>>()
    })
    .await
    .map_err(|e| EngineError::Io(format!("upload item preparation task panicked: {e}")))??;

    let batches = group_upload_batches(prepared, opts.group);
    let mut thumbs = ThumbRefs::default();
    if opts.remove {
        for batch in &batches {
            for item in batch {
                if let Some(ref thumb) = item.file.thumb_path {
                    *thumbs.counts.entry(thumb_ref_key(thumb)).or_insert(0) += 1;
                }
            }
        }
    }
    let mut summary = UploadSummary::default();

    for batch in batches {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let in_album = batch.len() > 1;

        let idem_key =
            compute_upload_idem_key(&opts.namespace, &target_peer, topic_id, raw_caption, &batch);
        if !opts.restart
            && let Some(raw) = engine.storage().get_app_metadata(&idem_key).await?
            && let Ok(rec) = serde_json::from_str::<UploadIdemRecord>(&raw)
            && rec.completed
            && (rec.mtime_subsec_nanos.is_empty()
                || rec
                    .mtime_subsec_nanos
                    .iter()
                    .copied()
                    .eq(batch.iter().map(|item| item.file.mtime_subsec_nanos)))
        {
            if opts.remove {
                for item in &batch {
                    if let Some(ref thumb) = item.file.thumb_path {
                        thumbs.release(thumb, false, &mut summary.removed_files)?;
                    }
                }
            }
            summary.skipped_idempotent += batch.len();
            continue;
        }

        let mut descriptors = Vec::with_capacity(batch.len());
        for (idx, item) in batch.iter().enumerate() {
            let det_id = deterministic_transfer_id(format!("{idem_key}|main|{idx}").as_bytes());
            let (task_id, restart) = resolve_upload_task_id(engine, det_id, opts.restart).await?;
            let mut handle = engine
                .run_upload(
                    KernelUploadRequest {
                        task_id: Some(task_id),
                        namespace: opts.namespace.clone(),
                        source_path: item.file.path.clone(),
                        upload_name: item.upload_name.clone(),
                        mime_type: item.mime_type.clone(),
                        is_photo: item.kind.is_photo(),
                        caption: if idx == 0 {
                            caption.clone()
                        } else {
                            String::new()
                        },
                        restart,
                        pause_on_cancel: true,
                    },
                    cancel.child_token(),
                )
                .await?;

            if let Some(ref thumb_path) = item.file.thumb_path {
                let thumb_name = thumb_path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("thumb.jpg")
                    .to_string();
                let thumb_mime = item.file.thumb_mime.unwrap_or("image/jpeg");
                let thumb_det_id =
                    deterministic_transfer_id(format!("{idem_key}|thumb|{idx}").as_bytes());
                let (thumb_tid, thumb_restart) =
                    resolve_upload_task_id(engine, thumb_det_id, opts.restart).await?;
                let thumb_handle = engine
                    .run_upload(
                        KernelUploadRequest {
                            task_id: Some(thumb_tid),
                            namespace: opts.namespace.clone(),
                            source_path: thumb_path.clone(),
                            upload_name: thumb_name,
                            mime_type: thumb_mime.to_string(),
                            is_photo: false,
                            caption: String::new(),
                            restart: thumb_restart,
                            pause_on_cancel: true,
                        },
                        cancel.child_token(),
                    )
                    .await?;
                handle.descriptor.thumb = Some(Box::new(thumb_handle.descriptor));
            }

            if idx == 0 {
                handle
                    .descriptor
                    .caption_entities
                    .clone_from(&caption_entities);
            }
            match item.kind {
                UploadKind::Photo => {}
                UploadKind::Video(vm) => {
                    handle.descriptor.video_meta = Some(vm);
                    handle.descriptor.nosound_video = false;
                }
                UploadKind::Audio => {
                    handle.descriptor.audio_meta = item.audio_meta.clone();
                }
                UploadKind::Document => {
                    handle.descriptor.force_file = in_album;
                }
            }
            descriptors.push(handle.descriptor);
        }

        let send_req = SendMediaRequest {
            target: target_peer.clone(),
            reply_to_msg_id: None,
            reply_to_topic_id: topic_id,
            silent: false,
            items: descriptors,
        };
        let sent_ids = retry_on_flood(engine, &cancel, || {
            engine.backend().send_media(send_req.clone())
        })
        .await?;

        // Persist idempotency completion ONLY after send_media succeeds.
        let rec_json = serde_json::to_string(&UploadIdemRecord {
            completed: true,
            sent_message_ids: sent_ids.clone(),
            mtime_subsec_nanos: batch
                .iter()
                .map(|item| item.file.mtime_subsec_nanos)
                .collect(),
        })
        .map_err(|e| EngineError::Io(e.to_string()))?;
        engine
            .storage()
            .save_app_metadata(&idem_key, &rec_json, now_unix_ms())
            .await?;

        for item in &batch {
            summary.uploaded.push(UploadedItemResult {
                source_path: item.file.path.clone(),
                thumb_path: item.file.thumb_path.clone(),
                target: target_peer.clone(),
                sent_message_ids: sent_ids.clone(),
            });
            // Strictly post-confirm removal of source file, and ref-counted removal of .thumb
            // sidecar only after the final batch referencing it confirms delivery.
            if opts.remove {
                std::fs::remove_file(&item.file.path).map_err(|e| {
                    EngineError::from_io_with_path(item.file.path.display().to_string(), e)
                })?;
                summary.removed_files.push(item.file.path.clone());
                if let Some(ref thumb) = item.file.thumb_path {
                    thumbs.release(thumb, true, &mut summary.removed_files)?;
                }
            }
        }
    }

    Ok(summary)
}

/// `--rm` bookkeeping for `.thumb` sidecars that several batches of one run may share.
#[derive(Default)]
struct ThumbRefs {
    /// Batches of the run still to release each thumb.
    counts: HashMap<PathBuf, usize>,
    /// Thumbs a batch of this run sent.
    sent_this_run: HashSet<PathBuf>,
}

impl ThumbRefs {
    /// Drops one batch's reference to `thumb` and deletes the file once no other batch of the
    /// run still needs it. A batch skipped because an earlier run sent it (`sent == false`)
    /// deletes it only if a batch of this run sent it, so a thumb nothing re-sent stays.
    fn release(
        &mut self,
        thumb: &Path,
        sent: bool,
        removed_files: &mut Vec<PathBuf>,
    ) -> Result<(), EngineError> {
        let key = thumb_ref_key(thumb);
        let remaining = self.counts.get_mut(&key).map(|rem| {
            *rem = rem.saturating_sub(1);
            *rem
        });
        let unused = if sent {
            self.sent_this_run.insert(key);
            remaining.is_none_or(|rem| rem == 0)
        } else {
            remaining == Some(0) && self.sent_this_run.contains(&key)
        };
        if unused && thumb.exists() {
            std::fs::remove_file(thumb)
                .map_err(|e| EngineError::from_io_with_path(thumb.display().to_string(), e))?;
            removed_files.push(thumb.to_path_buf());
        }
        Ok(())
    }
}

fn thumb_ref_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

async fn resolve_upload_task_id(
    engine: &EngineHandle,
    det_id: TransferId,
    restart: bool,
) -> Result<(TransferId, bool), EngineError> {
    if restart {
        return Ok((det_id, true));
    }
    if let Some(existing) = engine.storage().get_task(det_id).await?
        && existing.state.is_terminal()
    {
        return Ok((TransferId::new(), false));
    }
    Ok((det_id, false))
}

fn collect_upload_files(
    paths: &[PathBuf],
    include_exts: &[String],
    exclude_exts: &[String],
) -> Result<Vec<DiscoveredFile>, EngineError> {
    let mut collected: Vec<PathBuf> = Vec::new();
    for p in paths {
        walk_upload_path(p, &mut collected)?;
    }

    collected.sort();
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();

    for path in collected {
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        if name.to_ascii_lowercase().ends_with(".thumb") {
            continue;
        }
        if !matches_ext_filters(name, include_exts, exclude_exts) {
            continue;
        }

        let canon = std::fs::canonicalize(&path)
            .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))?;
        if !seen_canon.insert(canon.clone()) {
            continue;
        }

        let meta = std::fs::symlink_metadata(&path)
            .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(EngineError::UnsafePath(format!(
                "upload source '{}' must be a regular non-symlink file",
                path.display()
            )));
        }
        let size = meta.len();
        if size == 0 {
            return Err(EngineError::InvalidInput(format!(
                "cannot upload empty 0-byte file '{}'",
                path.display()
            )));
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .unwrap_or_default();

        let (thumb_path, thumb_meta, thumb_mime) = match find_and_validate_thumb(&path)? {
            Some((tp, tm, mime)) => (Some(tp), Some(tm), Some(mime)),
            None => (None, None, None),
        };
        out.push(DiscoveredFile {
            path,
            canon_path: canon,
            size,
            mtime_secs: mtime.as_secs() as i64,
            mtime_subsec_nanos: mtime.subsec_nanos(),
            thumb_path,
            thumb_meta,
            thumb_mime,
        });
    }

    Ok(out)
}

const MAX_UPLOAD_WALK_DEPTH: usize = 64;

fn walk_upload_path(path: &Path, out: &mut Vec<PathBuf>) -> Result<(), EngineError> {
    walk_upload_path_depth(path, out, 0)
}

fn walk_upload_path_depth(
    path: &Path,
    out: &mut Vec<PathBuf>,
    depth: usize,
) -> Result<(), EngineError> {
    if depth > MAX_UPLOAD_WALK_DEPTH {
        return Err(EngineError::UnsafePath(format!(
            "upload directory nesting exceeded limit ({MAX_UPLOAD_WALK_DEPTH}) at '{}'",
            path.display()
        )));
    }
    let p_str = path.display().to_string();
    let meta =
        std::fs::symlink_metadata(path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
    if meta.file_type().is_symlink() {
        return Err(EngineError::UnsafePath(format!(
            "upload path '{}' must not be a symlink",
            path.display()
        )));
    }
    if meta.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if meta.is_dir() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
            .map_err(|e| EngineError::from_io_with_path(&p_str, e))?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<Result<_, _>>()
            .map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
        entries.sort();
        for entry in entries {
            walk_upload_path_depth(&entry, out, depth + 1)?;
        }
        return Ok(());
    }
    Err(EngineError::UnsafePath(format!(
        "upload path '{}' is neither a file nor directory",
        path.display()
    )))
}

type ValidatedThumb = (PathBuf, (u64, i64, u32), &'static str);

fn find_and_validate_thumb(file_path: &Path) -> Result<Option<ValidatedThumb>, EngineError> {
    let stem_thumb = file_path.with_extension("thumb");
    let full_thumb = file_path.with_added_extension("thumb");

    let candidate = if let Ok(meta) = std::fs::symlink_metadata(&stem_thumb) {
        Some((stem_thumb, meta))
    } else if full_thumb != stem_thumb
        && let Ok(meta) = std::fs::symlink_metadata(&full_thumb)
    {
        Some((full_thumb, meta))
    } else {
        None
    };

    let Some((thumb_path, meta)) = candidate else {
        return Ok(None);
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(EngineError::UnsafePath(format!(
            "thumbnail '{}' must be a regular non-symlink file",
            thumb_path.display()
        )));
    }
    if meta.len() == 0 {
        return Err(EngineError::InvalidInput(format!(
            "invalid empty thumbnail file '{}'",
            thumb_path.display()
        )));
    }
    let prefix = mime::sniff_file_prefix(&thumb_path)?;
    let (detected_mime, _) = mime::detect_mime_and_ext(&prefix, None);
    if !mime::is_image_mime(detected_mime) {
        return Err(EngineError::InvalidInput(format!(
            "invalid thumbnail file '{}': expected image magic bytes, detected {detected_mime}",
            thumb_path.display()
        )));
    }
    let thumb_mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    let thumb_meta = (
        meta.len(),
        thumb_mtime.as_secs() as i64,
        thumb_mtime.subsec_nanos(),
    );
    Ok(Some((thumb_path, thumb_meta, detected_mime)))
}

fn prepare_upload_item(
    file: DiscoveredFile,
    photo: bool,
) -> Result<PreparedUploadItem, EngineError> {
    let upload_name = file
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| EngineError::UnsafePath("upload file name must be valid UTF-8".into()))?
        .to_string();
    let dot_ext = file
        .path
        .extension()
        .and_then(|s| s.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();
    let stem = upload_name
        .strip_suffix(&dot_ext)
        .unwrap_or(&upload_name)
        .to_string();

    let prefix = mime::sniff_file_prefix(&file.path)?;
    let (detected_mime, _) = mime::detect_mime_and_ext(&prefix, Some(&upload_name));
    let mime_type = detected_mime.to_string();

    let (kind, audio_meta) = if photo
        && mime::is_image_mime(&mime_type)
        && mime_type != "image/webp"
    {
        if file.size > 10 * 1024 * 1024 {
            return Err(EngineError::InvalidInput(format!(
                "{upload_name}: Telegram rejects photos larger than 10 MiB; drop --photo to send it as a document"
            )));
        }
        (UploadKind::Photo, None)
    } else if mime::is_video_mime(&mime_type) {
        match mp4::parse_mp4_info_path(&file.path) {
            Ok(info) => (
                UploadKind::Video(VideoMeta {
                    duration_ms: info.duration_ms,
                    width: info.width,
                    height: info.height,
                    supports_streaming: true,
                    round_message: false,
                }),
                None,
            ),
            Err(_) => (UploadKind::Document, None),
        }
    } else if mime::is_audio_mime(&mime_type) {
        (
            UploadKind::Audio,
            Some(AudioMeta {
                duration_secs: 0,
                title: Some(stem.clone()),
                performer: None,
                voice: false,
            }),
        )
    } else {
        (UploadKind::Document, None)
    };

    Ok(PreparedUploadItem {
        file,
        upload_name,
        stem,
        mime_type,
        kind,
        audio_meta,
    })
}

fn group_upload_batches(
    items: Vec<PreparedUploadItem>,
    group: bool,
) -> Vec<Vec<PreparedUploadItem>> {
    if !group {
        return items.into_iter().map(|it| vec![it]).collect();
    }
    let mut batches: Vec<Vec<PreparedUploadItem>> = Vec::new();
    for item in items {
        if let Some(batch) = batches.last_mut()
            && batch.len() < MAX_GROUP_SIZE
            && batch[0].kind.can_group_with(item.kind)
        {
            batch.push(item);
        } else {
            batches.push(vec![item]);
        }
    }
    batches
}

fn compute_upload_idem_key(
    ns: &Namespace,
    target: &PeerRefData,
    topic_id: Option<i32>,
    caption: &str,
    batch: &[PreparedUploadItem],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ns.as_str().as_bytes());
    hasher.update([0u8]);
    for (idx, item) in batch.iter().enumerate() {
        let path_bytes = item.file.canon_path.to_string_lossy();
        hasher.update((path_bytes.len() as u64).to_le_bytes());
        hasher.update(path_bytes.as_bytes());
        hasher.update(item.file.size.to_le_bytes());
        hasher.update(item.file.mtime_secs.to_le_bytes());
        hasher.update(item.file.mtime_subsec_nanos.to_le_bytes());
        hasher.update([peer_kind_tag(target.kind)]);
        hasher.update(target.id.to_le_bytes());
        hasher.update(topic_id.unwrap_or(0).to_le_bytes());
        hasher.update([u8::from(item.kind.is_photo())]);
        hasher.update((item.stem.len() as u64).to_le_bytes());
        hasher.update(item.stem.as_bytes());
        if idx == 0 {
            hasher.update((caption.len() as u64).to_le_bytes());
            hasher.update(caption.as_bytes());
        }
        if let Some(ref tp) = item.file.thumb_path {
            let tp_str = tp.to_string_lossy();
            hasher.update([1u8]);
            hasher.update((tp_str.len() as u64).to_le_bytes());
            hasher.update(tp_str.as_bytes());
            if let Some((t_size, t_secs, t_nanos)) = item.file.thumb_meta {
                hasher.update(t_size.to_le_bytes());
                hasher.update(t_secs.to_le_bytes());
                hasher.update(t_nanos.to_le_bytes());
            }
        } else {
            hasher.update([0u8]);
        }
        hasher.update([0xffu8]);
    }
    let hex = encode_hex_lower(&hasher.finalize());
    format!("upload_idem:{}:{hex}", ns.as_str())
}
