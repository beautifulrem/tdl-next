use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tdl_core::{
    CompiledExpr, ExprEnvKind, ExprEvaluator, ExprInputMode, Namespace, TransferId, UploadEnv,
    resolve_expr_input,
};
use tdl_protocol::{
    AudioMeta, MessageEntityData, PeerRefData, ProtocolError, SendMediaRequest, VideoMeta,
};

use crate::cancel::CancelToken;
use crate::engine::EngineHandle;
use crate::error::EngineError;
use crate::mp4;
use crate::scheduler::{KernelUploadRequest, now_unix_ms};
use crate::services::{
    compile_destination_expr, deterministic_transfer_id, html, matches_ext_filters, mime,
    normalize_ext_filters, peer_kind_tag, resolve_peer_str, retry_on_flood, retry_on_flood_raw,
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
    pub to_expr: Option<String>,
    pub caption_expr: Option<String>,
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
    size: u64,
    mtime_secs: i64,
    thumb_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct PreparedUploadItem {
    file: DiscoveredFile,
    upload_name: String,
    stem: String,
    mime_type: String,
    kind: UploadKind,
    audio_meta: Option<AudioMeta>,
    target: PeerRefData,
    topic_id: Option<i32>,
    caption: String,
    caption_entities: Vec<MessageEntityData>,
}

#[derive(Debug, Serialize, Deserialize)]
struct UploadIdemRecord {
    completed: bool,
    sent_message_ids: Vec<i32>,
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
    if opts.topic_id.is_some_and(|t| t != 0) && opts.chat.is_none() {
        return Err(EngineError::InvalidInput(
            "--chat should be set when --topic is set".to_string(),
        ));
    }
    if opts.chat.is_some() && opts.to_expr.is_some() {
        return Err(EngineError::InvalidInput(
            "conflicting flags: --chat and --to cannot be set at the same time".to_string(),
        ));
    }
    let include_exts = normalize_ext_filters(&opts.include_exts);
    let exclude_exts = normalize_ext_filters(&opts.exclude_exts);
    if !include_exts.is_empty() && !exclude_exts.is_empty() {
        return Err(EngineError::InvalidInput(
            "conflicting flags: --include and --exclude cannot be used together".to_string(),
        ));
    }

    let discovered = collect_upload_files(&opts.paths, &include_exts, &exclude_exts)?;
    if discovered.is_empty() {
        return Err(EngineError::InvalidInput(
            "no eligible files found to upload".to_string(),
        ));
    }

    let known_peers = build_known_peer_set(engine, &opts.namespace, &cancel).await?;
    let mut peer_cache: HashMap<String, PeerRefData> = HashMap::new();
    let compiled_to = compile_destination_expr(
        engine,
        opts.to_expr.as_deref(),
        ExprEnvKind::UploadEnv,
        &known_peers,
        &mut peer_cache,
        &cancel,
    )
    .await?;
    let compiled_caption: Option<CompiledExpr> = match opts.caption_expr.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let resolved = resolve_expr_input(raw, ExprInputMode::Caption, |_| false)?
                .unwrap_or_else(|| r#""""#.to_string());
            Some(ExprEvaluator::compile(&resolved)?)
        }
        _ => None,
    };

    let fixed_chat_peer: Option<PeerRefData> = match opts.chat.as_deref() {
        Some(c) => Some(resolve_peer_str(engine, c, &cancel).await?),
        None => None,
    };

    let mut prepared = Vec::with_capacity(discovered.len());
    let mut routing_ctx = UploadRoutingCtx {
        opts: &opts,
        fixed_chat_peer: fixed_chat_peer.as_ref(),
        compiled_to: compiled_to.as_ref(),
        compiled_caption: compiled_caption.as_ref(),
        peer_cache: &mut peer_cache,
        cancel: &cancel,
    };
    for file in discovered {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let item = prepare_upload_item(engine, file, &mut routing_ctx).await?;
        prepared.push(item);
    }

    let batches = group_upload_batches(prepared, opts.group);
    let mut thumb_ref_counts: HashMap<PathBuf, usize> = HashMap::new();
    if opts.remove {
        for batch in &batches {
            for item in batch {
                if let Some(ref thumb) = item.file.thumb_path {
                    let key = thumb_ref_key(thumb);
                    *thumb_ref_counts.entry(key).or_insert(0) += 1;
                }
            }
        }
    }
    let mut confirmed_thumbs_this_run: HashSet<PathBuf> = HashSet::new();
    let mut summary = UploadSummary::default();

    for mut batch in batches {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        let in_album = batch.len() > 1;
        if in_album {
            for elem in batch.iter_mut().skip(1) {
                elem.caption.clear();
                elem.caption_entities.clear();
            }
        }

        let idem_key = compute_upload_idem_key(&opts.namespace, &batch);
        if !opts.restart
            && let Some(raw) = engine.storage().get_app_metadata(&idem_key).await?
            && let Ok(rec) = serde_json::from_str::<UploadIdemRecord>(&raw)
            && rec.completed
        {
            if opts.remove {
                for item in &batch {
                    if let Some(ref thumb) = item.file.thumb_path {
                        let key = thumb_ref_key(thumb);
                        if let Some(rem) = thumb_ref_counts.get_mut(&key) {
                            *rem = rem.saturating_sub(1);
                            if *rem == 0
                                && confirmed_thumbs_this_run.contains(&key)
                                && thumb.exists()
                            {
                                std::fs::remove_file(thumb).map_err(|e| {
                                    EngineError::from_io_with_path(thumb.display().to_string(), e)
                                })?;
                                summary.removed_files.push(thumb.clone());
                            }
                        }
                    }
                }
            }
            summary.skipped_idempotent += batch.len();
            continue;
        }

        let target = batch[0].target.clone();
        let topic_id = batch[0].topic_id.filter(|&t| t > 0);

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
                        caption: item.caption.clone(),
                        restart,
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
                let thumb_prefix = mime::sniff_file_prefix(thumb_path)?;
                let (thumb_mime, _) = mime::detect_mime_and_ext(&thumb_prefix, Some(&thumb_name));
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
                        },
                        cancel.child_token(),
                    )
                    .await?;
                handle.descriptor.thumb = Some(Box::new(thumb_handle.descriptor));
            }

            handle.descriptor.caption = item.caption.clone();
            handle.descriptor.caption_entities = item.caption_entities.clone();
            match item.kind {
                UploadKind::Photo => {
                    handle.descriptor.is_photo = true;
                }
                UploadKind::Video(vm) => {
                    handle.descriptor.video_meta = Some(vm);
                    handle.descriptor.nosound_video = in_album;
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
            target: target.clone(),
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
                target: target.clone(),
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
                    let key = thumb_ref_key(thumb);
                    confirmed_thumbs_this_run.insert(key.clone());
                    let should_remove = if let Some(rem) = thumb_ref_counts.get_mut(&key) {
                        *rem = rem.saturating_sub(1);
                        *rem == 0
                    } else {
                        true
                    };
                    if should_remove && thumb.exists() {
                        std::fs::remove_file(thumb).map_err(|e| {
                            EngineError::from_io_with_path(thumb.display().to_string(), e)
                        })?;
                        summary.removed_files.push(thumb.clone());
                    }
                }
            }
        }
    }

    Ok(summary)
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
        if !seen_canon.insert(canon) {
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
        let mtime_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let thumb_path = find_and_validate_thumb(&path)?;
        out.push(DiscoveredFile {
            path,
            size,
            mtime_secs,
            thumb_path,
        });
    }

    Ok(out)
}

fn walk_upload_path(path: &Path, out: &mut Vec<PathBuf>) -> Result<(), EngineError> {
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
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| EngineError::from_io_with_path(&p_str, e))?
            .into_iter()
            .map(|e| e.path())
            .collect();
        entries.sort();
        for entry in entries {
            walk_upload_path(&entry, out)?;
        }
        return Ok(());
    }
    Err(EngineError::UnsafePath(format!(
        "upload path '{}' is neither a file nor directory",
        path.display()
    )))
}

fn find_and_validate_thumb(file_path: &Path) -> Result<Option<PathBuf>, EngineError> {
    let stem_thumb = if file_path.extension().is_some() {
        file_path.with_extension("thumb")
    } else {
        PathBuf::from(format!("{}.thumb", file_path.display()))
    };
    let full_thumb = PathBuf::from(format!("{}.thumb", file_path.display()));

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
    Ok(Some(thumb_path))
}

async fn build_known_peer_set(
    engine: &EngineHandle,
    ns: &Namespace,
    cancel: &CancelToken,
) -> Result<HashSet<String>, EngineError> {
    let mut peers = HashSet::new();
    match retry_on_flood_raw(engine, cancel, || engine.backend().list_dialogs()).await? {
        Ok(dialogs) => {
            for d in dialogs {
                peers.insert(d.peer.id.to_string());
                if let Some(u) = d.username
                    && !u.is_empty()
                {
                    peers.insert(u.clone());
                    peers.insert(format!("@{u}"));
                }
            }
        }
        Err(err)
            if matches!(
                err,
                ProtocolError::FloodWait { .. } | ProtocolError::DcFloodWait { .. }
            ) =>
        {
            return Err(EngineError::from(err));
        }
        Err(_) => {}
    }
    if let Ok(cached) = engine.storage().list_peers(ns).await {
        for p in cached {
            peers.insert(p.id.to_string());
            if let Some(u) = p.username
                && !u.is_empty()
            {
                peers.insert(u.clone());
                peers.insert(format!("@{u}"));
            }
        }
    }
    Ok(peers)
}

struct UploadRoutingCtx<'a> {
    opts: &'a UploadOptions,
    fixed_chat_peer: Option<&'a PeerRefData>,
    compiled_to: Option<&'a CompiledExpr>,
    compiled_caption: Option<&'a CompiledExpr>,
    peer_cache: &'a mut HashMap<String, PeerRefData>,
    cancel: &'a CancelToken,
}

async fn prepare_upload_item(
    engine: &EngineHandle,
    file: DiscoveredFile,
    ctx: &mut UploadRoutingCtx<'_>,
) -> Result<PreparedUploadItem, EngineError> {
    let opts = ctx.opts;
    let fixed_chat_peer = ctx.fixed_chat_peer;
    let compiled_to = ctx.compiled_to;
    let compiled_caption = ctx.compiled_caption;
    let peer_cache = &mut *ctx.peer_cache;
    let cancel = ctx.cancel;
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

    let (kind, audio_meta) =
        if opts.photo && mime::is_image_mime(&mime_type) && mime_type != "image/webp" {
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

    let env = UploadEnv {
        file_path: file.path.display().to_string(),
        file_name: stem.clone(),
        file_ext: dot_ext,
        thumb_path: file
            .thumb_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
        mime: mime_type.clone(),
    };

    let (target, topic_id) = if let Some(peer) = fixed_chat_peer {
        (peer.clone(), opts.topic_id.filter(|&t| t > 0))
    } else if let Some(to_prog) = compiled_to {
        let route = to_prog.eval_route_target_env(&env)?;
        let peer_key = route.peer.trim().to_string();
        let peer = if let Some(cached) = peer_cache.get(&peer_key) {
            cached.clone()
        } else {
            let resolved = resolve_peer_str(engine, &peer_key, cancel).await?;
            peer_cache.insert(peer_key, resolved.clone());
            resolved
        };
        (peer, route.thread.filter(|&t| t > 0))
    } else {
        let peer = if let Some(cached) = peer_cache.get("") {
            cached.clone()
        } else {
            let resolved = resolve_peer_str(engine, "", cancel).await?;
            peer_cache.insert(String::new(), resolved.clone());
            resolved
        };
        (peer, None)
    };

    let (caption, caption_entities) = if let Some(cap_prog) = compiled_caption {
        let html_str = cap_prog.eval_string_env(&env)?;
        html::parse_telegram_html(&html_str)?
    } else {
        (String::new(), Vec::new())
    };

    Ok(PreparedUploadItem {
        file,
        upload_name,
        stem,
        mime_type,
        kind,
        audio_meta,
        target,
        topic_id,
        caption,
        caption_entities,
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
    let mut current: Vec<PreparedUploadItem> = Vec::new();

    for item in items {
        let can_append = if let Some(first) = current.first() {
            current.len() < MAX_GROUP_SIZE
                && first.target.kind == item.target.kind
                && first.target.id == item.target.id
                && first.topic_id == item.topic_id
                && first.kind.can_group_with(item.kind)
        } else {
            false
        };

        if current.is_empty() || can_append {
            current.push(item);
        } else {
            batches.push(current);
            current = vec![item];
        }
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

fn compute_upload_idem_key(ns: &Namespace, batch: &[PreparedUploadItem]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ns.as_str().as_bytes());
    hasher.update([0u8]);
    for item in batch {
        hasher.update(item.file.path.to_string_lossy().as_bytes());
        hasher.update(item.file.size.to_le_bytes());
        hasher.update(item.file.mtime_secs.to_le_bytes());
        hasher.update([peer_kind_tag(item.target.kind)]);
        hasher.update(item.target.id.to_le_bytes());
        hasher.update(item.topic_id.unwrap_or(0).to_le_bytes());
        hasher.update([u8::from(item.kind.is_photo())]);
        hasher.update(item.stem.as_bytes());
        hasher.update(item.caption.as_bytes());
        if let Some(ref tp) = item.file.thumb_path {
            hasher.update(tp.to_string_lossy().as_bytes());
        }
        hasher.update([0xffu8]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    format!("upload_idem:{}:{hex}", ns.as_str())
}
