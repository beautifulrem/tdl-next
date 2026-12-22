use std::borrow::Borrow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use lofty::{config::ParseOptions, file::AudioFile, probe::Probe};
use tdl_protocol::{AudioMeta, VideoMeta};

use crate::error::EngineError;
use crate::mp4;
use crate::scheduler::UploadChecks;
use crate::services::file_identity::{FileIdentity, OsIdentity};
use crate::services::{ExtensionFilter, MAX_GROUP_SIZE, mime};

const MAX_UPLOAD_WALK_DEPTH: usize = 64;

#[derive(Debug, Clone)]
pub(super) enum UploadKind {
    Photo,
    Video(VideoMeta),
    Audio(AudioMeta),
    Document,
}

impl UploadKind {
    pub(super) fn is_photo(&self) -> bool {
        matches!(self, Self::Photo)
    }

    fn can_group_with(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Photo, Self::Photo | Self::Video(_))
                | (Self::Video(_), Self::Photo | Self::Video(_))
                | (Self::Audio(_), Self::Audio(_))
                | (Self::Document, Self::Document)
        )
    }
}

#[derive(Debug)]
pub(super) struct DiscoveredFile {
    pub(super) path: PathBuf,
    pub(super) canon_path: PathBuf,
    pub(super) identity: FileIdentity,
}

#[derive(Debug, Clone)]
pub(super) struct UploadFile {
    pub(super) path: PathBuf,
    pub(super) canon_path: PathBuf,
    pub(super) identity: FileIdentity,
    pub(super) removal_parent: Option<OsIdentity>,
    pub(super) checks: Option<UploadChecks>,
    pub(super) task_id: Option<tdl_core::TransferId>,
    pub(super) upload_name: String,
    pub(super) mime_type: &'static str,
}

#[derive(Debug, Clone)]
pub(super) struct PreparedUploadItem {
    pub(super) file: UploadFile,
    pub(super) thumb: Option<UploadFile>,
    pub(super) cleanup_pending: bool,
    pub(super) receipt_required: bool,
    pub(super) prior_members: Option<Arc<HashSet<String>>>,
    pub(super) stem: String,
    pub(super) kind: UploadKind,
}

pub(super) fn is_handled(path: &Path, handled: &HashSet<PathBuf>) -> bool {
    !handled.is_empty() && path.ancestors().any(|p| handled.contains(p))
}

pub(super) fn collect_upload_files(
    paths: &[PathBuf],
    extensions: &ExtensionFilter,
    preflight: bool,
    handled: &HashSet<PathBuf>,
) -> Result<Vec<DiscoveredFile>, EngineError> {
    let mut collected: Vec<PathBuf> = Vec::new();
    for p in paths {
        walk_upload_path_depth(p, &mut collected, 0, preflight, handled)?;
    }

    collected.sort();
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();

    for path in collected {
        if should_skip_discovered_path(&path, extensions) {
            continue;
        }

        let io_error = |e| discovery_error(&path, preflight, e);
        let canon = std::fs::canonicalize(&path).map_err(io_error)?;
        if is_handled(&canon, handled) || !seen_canon.insert(canon.clone()) {
            continue;
        }

        let meta = std::fs::symlink_metadata(&path).map_err(io_error)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(input_error(
                &path,
                preflight,
                EngineError::UnsafePath,
                format!(
                    "upload source '{}' must be a regular non-symlink file",
                    path.display()
                ),
            ));
        }
        if meta.len() == 0 {
            return Err(input_error(
                &path,
                preflight,
                EngineError::InvalidInput,
                format!("cannot upload empty 0-byte file '{}'", path.display()),
            ));
        }
        out.push(DiscoveredFile {
            identity: FileIdentity::from_path(&path, &meta),
            path,
            canon_path: canon,
        });
    }

    Ok(out)
}

fn should_skip_discovered_path(path: &Path, extensions: &ExtensionFilter) -> bool {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("thumb"))
        || !extensions.matches(&name)
}

fn discovery_error(path: &Path, preflight: bool, error: std::io::Error) -> EngineError {
    let path = path.display().to_string();
    if preflight && error.kind() == std::io::ErrorKind::NotFound {
        return EngineError::PlanChanged {
            phase: "preflight",
            changes: serde_json::json!([{"field":"dry_run_items","source_path":path,"missing":true}]),
        };
    }
    EngineError::from_io_with_path(path, error)
}

fn input_error(
    path: &Path,
    preflight: bool,
    ordinary: fn(String) -> EngineError,
    message: String,
) -> EngineError {
    if !preflight {
        return ordinary(message);
    }
    EngineError::PlanChanged {
        phase: "preflight",
        changes: serde_json::json!([{
            "field": "dry_run_items", "source_path": path.display().to_string(), "reason": message
        }]),
    }
}

fn walk_upload_path_depth(
    path: &Path,
    out: &mut Vec<PathBuf>,
    depth: usize,
    preflight: bool,
    handled: &HashSet<PathBuf>,
) -> Result<(), EngineError> {
    if depth > MAX_UPLOAD_WALK_DEPTH {
        return Err(input_error(
            path,
            preflight,
            EngineError::UnsafePath,
            format!(
                "upload directory nesting exceeded limit ({MAX_UPLOAD_WALK_DEPTH}) at '{}'",
                path.display()
            ),
        ));
    }
    let path = crate::disk::strip_trailing_for_lstat(path);
    let io_error = |e| discovery_error(path, preflight, e);
    let meta = std::fs::symlink_metadata(path).map_err(io_error)?;
    if meta.file_type().is_symlink() {
        return Err(input_error(
            path,
            preflight,
            EngineError::UnsafePath,
            format!("upload path '{}' must not be a symlink", path.display()),
        ));
    }
    // Only skip internal staging names during recursive traversal.
    if depth > 0
        && let Some(name) = path.file_name().and_then(|n| n.to_str())
        && is_staging_entry(name, &meta)
    {
        return Ok(());
    }
    if meta.is_file() {
        out.push(path.to_path_buf());
        return Ok(());
    }
    if meta.is_dir() {
        // A restored directory is outside this retry. Its contents may
        // include entries that would fail validation for a fresh upload.
        if !handled.is_empty() && is_handled(&path.canonicalize().map_err(io_error)?, handled) {
            return Ok(());
        }
        let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
            .map_err(io_error)?
            .map(|entry| entry.map(|e| e.path()))
            .collect::<Result<_, _>>()
            .map_err(io_error)?;
        entries.sort();
        for entry in entries {
            walk_upload_path_depth(&entry, out, depth + 1, preflight, handled)?;
        }
        return Ok(());
    }
    Err(input_error(
        path,
        preflight,
        EngineError::UnsafePath,
        format!(
            "upload path '{}' is neither a file nor directory",
            path.display()
        ),
    ))
}

fn is_staging_entry(name: &str, meta: &std::fs::Metadata) -> bool {
    let id = if meta.is_dir() {
        name.strip_prefix(".tdln-rm-")
            .and_then(|n| n.strip_suffix(".stage"))
    } else if meta.is_file() {
        name.strip_prefix(".tdln.")
            .and_then(|n| n.strip_suffix(".part"))
            .or_else(|| {
                name.strip_prefix(".tdln-rm-")
                    .and_then(|n| n.strip_suffix(".tmp"))
            })
    } else {
        None
    };
    id.is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

pub(super) fn thumbnail_paths(file: &Path) -> [PathBuf; 2] {
    [
        file.with_extension("thumb"),
        file.with_added_extension("thumb"),
    ]
}

fn find_and_validate_thumb(
    file_path: &Path,
    preflight: bool,
) -> Result<Option<UploadFile>, EngineError> {
    let [stem_thumb, full_thumb] = thumbnail_paths(file_path);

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
        return Err(input_error(
            &thumb_path,
            preflight,
            EngineError::UnsafePath,
            format!(
                "thumbnail '{}' must be a regular non-symlink file",
                thumb_path.display()
            ),
        ));
    }
    let thumb_canon_path = std::fs::canonicalize(&thumb_path)
        .map_err(|e| discovery_error(&thumb_path, preflight, e))?;
    if meta.len() == 0 {
        return Err(input_error(
            &thumb_path,
            preflight,
            EngineError::InvalidInput,
            format!("invalid empty thumbnail file '{}'", thumb_path.display()),
        ));
    }
    let prefix = mime::sniff_file_prefix(&thumb_path)?;
    let (detected_mime, _) = mime::detect_mime_and_ext(&prefix, None);
    if !detected_mime.starts_with("image/") {
        return Err(input_error(
            &thumb_path,
            preflight,
            EngineError::InvalidInput,
            format!(
                "invalid thumbnail file '{}': expected image magic bytes, detected {detected_mime}",
                thumb_path.display()
            ),
        ));
    }
    Ok(Some(UploadFile {
        upload_name: thumb_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("thumb.jpg")
            .to_owned(),
        identity: FileIdentity::from_path(&thumb_path, &meta),
        removal_parent: None,
        checks: None,
        task_id: None,
        path: thumb_path,
        canon_path: thumb_canon_path,
        mime_type: detected_mime,
    }))
}

fn audio_duration_secs(path: &Path) -> Result<Option<i32>, EngineError> {
    let file = crate::disk::open_regular_file(path, "audio source")?;
    let probe = Probe::new(std::io::BufReader::new(file))
        .options(ParseOptions::new().read_tags(false).read_cover_art(false))
        .guess_file_type()?;
    // Unsupported or incomplete audio can still be sent as a document.
    let Ok(audio) = probe.read() else {
        return Ok(None);
    };
    let duration = audio.properties().duration();
    Ok((!duration.is_zero()).then(|| duration.as_secs_f64().round().max(1.0) as i32))
}

// Receipt lookup can reconstruct a document from a cleanup journal after
// its bytes have gone. Only live inputs proceed to media and thumb detection.
pub(super) fn document(file: DiscoveredFile) -> Result<PreparedUploadItem, EngineError> {
    let upload_name = file
        .path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| EngineError::UnsafePath("upload file name must be valid UTF-8".into()))?;
    let stem = file
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(upload_name)
        .to_owned();
    Ok(PreparedUploadItem {
        file: UploadFile {
            upload_name: upload_name.to_owned(),
            path: file.path,
            canon_path: file.canon_path,
            identity: file.identity,
            removal_parent: None,
            mime_type: "application/octet-stream",
            checks: None,
            task_id: None,
        },
        thumb: None,
        cleanup_pending: false,
        receipt_required: false,
        prior_members: None,
        stem,
        kind: UploadKind::Document,
    })
}

pub(super) fn prepare_upload_item(
    file: DiscoveredFile,
    photo: bool,
    preflight: bool,
) -> Result<PreparedUploadItem, EngineError> {
    let mut item = document(file)?;
    let file = &item.file;
    let upload_name = &file.upload_name;
    let prefix = mime::sniff_file_prefix(&file.path)?;
    let (mime_type, _) = mime::detect_mime_and_ext(&prefix, Some(upload_name));

    item.kind = if photo && mime_type.starts_with("image/") && mime_type != "image/webp" {
        if file.identity.size > 10 * 1024 * 1024 {
            return Err(input_error(
                &file.path,
                preflight,
                EngineError::InvalidInput,
                format!(
                    "{upload_name}: Telegram rejects photos larger than 10 MiB; drop --photo to send it as a document"
                ),
            ));
        }
        UploadKind::Photo
    } else if mime_type.starts_with("video/") {
        match mp4::parse_mp4_info_path(&file.path) {
            Ok(info) => UploadKind::Video(VideoMeta {
                duration_ms: info.duration_ms,
                width: info.width,
                height: info.height,
                supports_streaming: info.supports_streaming,
                round_message: false,
            }),
            Err(EngineError::InvalidInput(_)) => UploadKind::Document,
            Err(err) => return Err(err),
        }
    } else if mime_type.starts_with("audio/")
        && let Some(duration_secs) = audio_duration_secs(&file.path)?
    {
        UploadKind::Audio(AudioMeta {
            duration_secs,
            title: Some(item.stem.clone()),
            performer: None,
            voice: false,
        })
    } else {
        UploadKind::Document
    };

    // MTProto `InputMediaUploadedPhoto` has no thumb field, so only non-photo items pair `.thumb`.
    if !item.kind.is_photo() {
        item.thumb = find_and_validate_thumb(&file.path, preflight)?;
    }
    item.file.mime_type = mime_type;
    Ok(item)
}

pub(super) fn group_upload_batches<T: Borrow<PreparedUploadItem>>(
    items: Vec<T>,
    group: bool,
) -> Vec<Vec<T>> {
    if !group {
        return items.into_iter().map(|it| vec![it]).collect();
    }
    let mut batches: Vec<Vec<T>> = Vec::new();
    for item in items {
        if let Some(batch) = batches.last_mut()
            && batch.len() < MAX_GROUP_SIZE
            && batch[0].borrow().kind.can_group_with(&item.borrow().kind)
        {
            batch.push(item);
        } else {
            batches.push(vec![item]);
        }
    }
    batches
}

// A held item of an incompatible type separated the original albums.
// Check both lists because that item may have its own receipt.
pub(super) fn pending_group_start(
    items: &[PreparedUploadItem],
    recorded: &[Vec<PreparedUploadItem>],
    pending: &PreparedUploadItem,
) -> PathBuf {
    let start = items
        .iter()
        .chain(recorded.iter().flatten())
        .filter(|i| i.cleanup_pending && !i.kind.can_group_with(&pending.kind))
        .map(|i| &i.file.path)
        .max()
        .map_or(0, |path| items.partition_point(|i| &i.file.path <= path));
    // Removing a held member from an older batch must not shift the
    // cutoff into a complete album that had no held members of its own.
    if let Some(album) = items[start..].last_chunk::<MAX_GROUP_SIZE>()
        && album.iter().all(|i| !i.cleanup_pending)
    {
        return pending.file.path.clone();
    }
    let prefix = items[start..]
        .iter()
        .filter(|i| !i.cleanup_pending)
        .chain(std::iter::once(pending))
        .collect();
    let last = group_upload_batches(prefix, true)
        .pop()
        .expect("pending album");
    last[0].file.path.clone()
}

#[cfg(test)]
pub(super) fn test_files(paths: &[PathBuf]) -> Result<Vec<DiscoveredFile>, EngineError> {
    collect_upload_files(paths, &ExtensionFilter::All, false, &HashSet::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preparation_reads_the_source_after_discovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("upload.bin");
        std::fs::write(&path, b"document").expect("source");
        let file = test_files(std::slice::from_ref(&path))
            .expect("discover")
            .pop()
            .expect("file");
        std::fs::remove_file(&path).expect("source removed while resolving target");
        assert!(prepare_upload_item(file, false, false).is_err());
    }

    #[test]
    fn recursive_upload_excludes_internal_staging() {
        let tmp = tempfile::tempdir().expect("tempdir");
        for name in [
            ".tdln.0123456789abcdef0123456789abcdef.part",
            ".tdln-rm-0123456789abcdef0123456789abcdef.tmp",
            "movie.part",
        ] {
            std::fs::write(tmp.path().join(name), b"data").expect("write");
        }
        let collected = test_files(&[tmp.path().to_path_buf()]).expect("collect dir");
        assert_eq!(collected.len(), 1);
        assert_eq!(
            collected[0].path.file_name().and_then(|n| n.to_str()),
            Some("movie.part")
        );
        // An explicitly named .part file is still uploaded.
        let explicit = test_files(&[tmp.path().join("movie.part")]).expect("collect explicit");
        assert_eq!(explicit.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn collect_upload_files_rejects_symlinks_with_trailing_slash_or_dot() {
        use std::os::unix::fs::symlink;

        let tmp = tempfile::tempdir().expect("tempdir");
        let real_dir = tmp.path().join("real_dir");
        std::fs::create_dir_all(&real_dir).expect("mkdir");
        let real_file = real_dir.join("secret.bin");
        std::fs::write(&real_file, b"secret").expect("write");

        let link_dir = tmp.path().join("link_dir");
        let link_file = tmp.path().join("link_file");
        symlink(&real_dir, &link_dir).expect("symlink dir");
        symlink(&real_file, &link_file).expect("symlink file");

        for bad in [
            PathBuf::from(format!("{}/", link_dir.display())),
            link_dir.join("."),
            PathBuf::from(format!("{}/", link_file.display())),
        ] {
            let err = test_files(std::slice::from_ref(&bad))
                .expect_err("symlink with trailing slash/dot must be rejected");
            assert!(
                matches!(err, EngineError::UnsafePath(_)),
                "expected UnsafePath for {}, got {err:?}",
                bad.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn collect_upload_files_skips_non_utf8_thumb_and_excluded_files() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let exclude_tmp = ExtensionFilter::new(&[], &[".tmp".into()]).expect("exclude tmp");
        let include_bin = ExtensionFilter::new(&[".bin".into()], &[]).expect("include bin");
        let thumb_path = PathBuf::from(OsString::from_vec(b"/dir/clip_\xff.THUMB".to_vec()));
        let excluded_path = PathBuf::from(OsString::from_vec(b"/dir/scratch_\xff.tmp".to_vec()));
        let kept_path = PathBuf::from(OsString::from_vec(b"/dir/keep_\xff.bin".to_vec()));

        assert!(should_skip_discovered_path(
            &thumb_path,
            &ExtensionFilter::All
        ));
        assert!(should_skip_discovered_path(&excluded_path, &exclude_tmp));
        assert!(!should_skip_discovered_path(&kept_path, &exclude_tmp));
        assert!(!should_skip_discovered_path(&kept_path, &include_bin));
        assert!(should_skip_discovered_path(&excluded_path, &include_bin));

        // Also exercise full directory traversal on filesystems that allow non-UTF-8 filenames
        // (e.g. Linux ext4/tmpfs; APFS on macOS rejects invalid UTF-8 with EILSEQ).
        let tmp = tempfile::tempdir().expect("tempdir");
        let keep = tmp.path().join("keep.bin");
        std::fs::write(&keep, b"ok").expect("write keep");

        let non_utf8_thumb = tmp
            .path()
            .join(OsString::from_vec(b"clip_\xff.THUMB".to_vec()));
        let non_utf8_excluded = tmp
            .path()
            .join(OsString::from_vec(b"scratch_\xff.tmp".to_vec()));
        if std::fs::write(&non_utf8_thumb, b"thumb").is_ok()
            && std::fs::write(&non_utf8_excluded, b"").is_ok()
        {
            let found = collect_upload_files(
                &[tmp.path().to_path_buf()],
                &exclude_tmp,
                false,
                &HashSet::new(),
            )
            .expect("discovery must skip non-UTF-8 .thumb and excluded files");
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].path, keep);
        }
    }
}
