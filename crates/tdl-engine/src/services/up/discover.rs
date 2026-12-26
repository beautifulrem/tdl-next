use std::collections::HashSet;
use std::path::{Path, PathBuf};

use lofty::{config::ParseOptions, file::AudioFile, probe::Probe};
use tdl_protocol::{AudioMeta, VideoMeta};

use crate::CancelToken;
use crate::error::EngineError;
use crate::mp4;
use crate::scheduler::UploadChecks;
use crate::services::file_identity::FileIdentity;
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
    pub(super) checks: Option<UploadChecks>,
    pub(super) upload_name: String,
    pub(super) mime_type: &'static str,
}

#[derive(Debug, Clone)]
pub(super) struct PreparedUploadItem {
    pub(super) file: UploadFile,
    pub(super) thumb: Option<UploadFile>,
    pub(super) stem: String,
    pub(super) kind: UploadKind,
}

/// Names the files of one message for an error, an album by its first file.
pub(super) fn batch_name(batch: &[PreparedUploadItem]) -> String {
    let [first, rest @ ..] = batch else {
        return String::new();
    };
    let name = format!("'{}'", first.file.path.display());
    if rest.is_empty() {
        name
    } else {
        format!("{name} and {} more", rest.len())
    }
}

pub(super) fn collect_upload_files(
    paths: &[PathBuf],
    extensions: &ExtensionFilter,
    cancel: &CancelToken,
) -> Result<Vec<DiscoveredFile>, EngineError> {
    let mut collected: Vec<PathBuf> = Vec::new();
    for p in paths {
        walk_upload_path_depth(p, &mut collected, 0, cancel)?;
    }

    collected.sort();
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();

    for path in collected {
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        if should_skip_discovered_path(&path, extensions) {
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
        out.push(DiscoveredFile {
            identity: FileIdentity::from_path(&path, &meta),
            path,
            canon_path: canon,
        });
    }

    Ok(out)
}

/// Refuses sources inside the data directory, which holds the session keys and the database.
pub(super) fn reject_data_dir_sources(
    files: &[DiscoveredFile],
    data_dir: &Path,
) -> Result<(), EngineError> {
    let data_dir = std::fs::canonicalize(data_dir)
        .map_err(|e| EngineError::from_io_with_path(data_dir.display().to_string(), e))?;
    match files.iter().find(|f| f.canon_path.starts_with(&data_dir)) {
        Some(file) => Err(EngineError::UnsafePath(format!(
            "upload source '{}' is inside the tdln data directory",
            file.path.display()
        ))),
        None => Ok(()),
    }
}

/// Refuses sources outside the folders of `TDLN_ALLOWED_DIRS`.
pub(super) fn reject_sources_outside(
    files: &[DiscoveredFile],
    allowed: &[PathBuf],
) -> Result<(), EngineError> {
    let roots = crate::services::real_dirs(allowed);
    let inside = |file: &&DiscoveredFile| roots.iter().any(|r| file.canon_path.starts_with(r));
    match files.iter().find(|file| !inside(file)) {
        Some(file) => Err(EngineError::Policy(format!(
            "upload source '{}' is not inside TDLN_ALLOWED_DIRS",
            file.path.display()
        ))),
        None => Ok(()),
    }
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

fn walk_upload_path_depth(
    path: &Path,
    out: &mut Vec<PathBuf>,
    depth: usize,
    cancel: &CancelToken,
) -> Result<(), EngineError> {
    if cancel.is_cancelled() {
        return Err(EngineError::Canceled);
    }
    if depth > MAX_UPLOAD_WALK_DEPTH {
        return Err(EngineError::UnsafePath(format!(
            "upload directory nesting exceeded limit ({MAX_UPLOAD_WALK_DEPTH}) at '{}'",
            path.display()
        )));
    }
    let path = crate::disk::strip_trailing_for_lstat(path);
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
        // Internal staging artifacts (`.tdln.<id>.part`, `.tdln-rm-<id>.tmp`) are skipped
        // only during recursive traversal — an explicitly listed path is still uploaded.
        if depth > 0
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
            && let Some(id) = name
                .strip_prefix(".tdln.")
                .and_then(|n| n.strip_suffix(".part"))
                .or_else(|| {
                    name.strip_prefix(".tdln-rm-")
                        .and_then(|n| n.strip_suffix(".tmp"))
                })
            && id.len() == 32
            && id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Ok(());
        }
        out.push(path.to_path_buf());
        return Ok(());
    }
    if meta.is_dir() {
        // The combined list is sorted once, after all roots have been visited.
        let entries =
            std::fs::read_dir(path).map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| EngineError::from_io_with_path(&p_str, e))?;
            walk_upload_path_depth(&entry.path(), out, depth + 1, cancel)?;
        }
        return Ok(());
    }
    Err(EngineError::UnsafePath(format!(
        "upload path '{}' is neither a file nor directory",
        path.display()
    )))
}

fn find_and_validate_thumb(file_path: &Path) -> Result<Option<UploadFile>, EngineError> {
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
    let thumb_canon_path = std::fs::canonicalize(&thumb_path)
        .map_err(|e| EngineError::from_io_with_path(thumb_path.display().to_string(), e))?;
    if meta.len() == 0 {
        return Err(EngineError::InvalidInput(format!(
            "invalid empty thumbnail file '{}'",
            thumb_path.display()
        )));
    }
    let prefix = mime::sniff_file_prefix(&thumb_path)?;
    let (detected_mime, _) = mime::detect_mime_and_ext(&prefix, None);
    if !detected_mime.starts_with("image/") {
        return Err(EngineError::InvalidInput(format!(
            "invalid thumbnail file '{}': expected image magic bytes, detected {detected_mime}",
            thumb_path.display()
        )));
    }
    Ok(Some(UploadFile {
        upload_name: thumb_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("thumb.jpg")
            .to_owned(),
        identity: FileIdentity::from_path(&thumb_path, &meta),
        checks: None,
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

pub(super) fn prepare_upload_item(
    file: DiscoveredFile,
    photo: bool,
) -> Result<PreparedUploadItem, EngineError> {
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
    let prefix = mime::sniff_file_prefix(&file.path)?;
    let (mime_type, _) = mime::detect_mime_and_ext(&prefix, Some(upload_name));

    let kind = if photo && mime_type.starts_with("image/") && mime_type != "image/webp" {
        if file.identity.size > 10 * 1024 * 1024 {
            return Err(EngineError::InvalidInput(format!(
                "{upload_name}: Telegram rejects photos larger than 10 MiB; drop --photo to send it as a document"
            )));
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
            title: Some(stem.clone()),
            performer: None,
            voice: false,
        })
    } else {
        UploadKind::Document
    };

    // MTProto `InputMediaUploadedPhoto` has no thumb field, so only non-photo items pair `.thumb`.
    let thumb = if kind.is_photo() {
        None
    } else {
        find_and_validate_thumb(&file.path)?
    };

    Ok(PreparedUploadItem {
        file: UploadFile {
            upload_name: upload_name.to_owned(),
            path: file.path,
            canon_path: file.canon_path,
            identity: file.identity,
            mime_type,
            checks: None,
        },
        thumb,
        stem,
        kind,
    })
}

pub(super) fn group_upload_batches(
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
            && batch[0].kind.can_group_with(&item.kind)
        {
            batch.push(item);
        } else {
            batches.push(vec![item]);
        }
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canceled_discovery_stops_before_inspecting_the_next_path() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let dir = tempfile::tempdir().expect("tempdir");
        let result = collect_upload_files(
            &[dir.path().join("missing")],
            &ExtensionFilter::All,
            &cancel,
        );
        assert!(matches!(result, Err(EngineError::Canceled)), "{result:?}");
    }

    #[test]
    fn preparation_reads_the_source_after_discovery() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("upload.bin");
        std::fs::write(&path, b"document").expect("source");
        let file = collect_upload_files(
            std::slice::from_ref(&path),
            &ExtensionFilter::All,
            &CancelToken::new(),
        )
        .expect("discover")
        .pop()
        .expect("file");
        std::fs::remove_file(&path).expect("source removed while resolving target");
        assert!(prepare_upload_item(file, false).is_err());
    }

    #[test]
    fn sources_inside_the_data_directory_are_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(data_dir.join("nested")).expect("data dir");
        std::fs::write(data_dir.join("nested/vault.key"), b"key").expect("write");
        std::fs::write(tmp.path().join("clip.bin"), b"clip").expect("write");
        let discover = |path: PathBuf| {
            collect_upload_files(&[path], &ExtensionFilter::All, &CancelToken::new())
                .expect("collect")
        };

        let outside = discover(tmp.path().join("clip.bin"));
        reject_data_dir_sources(&outside, &data_dir).expect("a file outside is accepted");
        // Naming the file through a parent folder or a `..` detour changes nothing.
        for inside in [tmp.path().to_path_buf(), data_dir.join("nested/../nested")] {
            let err = reject_data_dir_sources(&discover(inside), &data_dir)
                .expect_err("a file inside is refused");
            assert!(matches!(err, EngineError::UnsafePath(_)), "{err:?}");
        }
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
        let collected = collect_upload_files(
            &[tmp.path().to_path_buf()],
            &ExtensionFilter::All,
            &CancelToken::new(),
        )
        .expect("collect dir");
        assert_eq!(collected.len(), 1);
        assert_eq!(
            collected[0].path.file_name().and_then(|n| n.to_str()),
            Some("movie.part")
        );
        // An explicitly named .part file is still uploaded.
        let explicit = collect_upload_files(
            &[tmp.path().join("movie.part")],
            &ExtensionFilter::All,
            &CancelToken::new(),
        )
        .expect("collect explicit");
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
            let err = collect_upload_files(
                std::slice::from_ref(&bad),
                &ExtensionFilter::All,
                &CancelToken::new(),
            )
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
                &CancelToken::new(),
            )
            .expect("discovery must skip non-UTF-8 .thumb and excluded files");
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].path, keep);
        }
    }
}
