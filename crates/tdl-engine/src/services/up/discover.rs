use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use lofty::{config::ParseOptions, file::AudioFile, probe::Probe};
use sha2::{Digest as _, Sha256};
use tdl_core::Namespace;
use tdl_protocol::{AudioMeta, PeerRefData, VideoMeta, encode_hex_lower};

use crate::CancelToken;
use crate::error::EngineError;
use crate::mp4;
use crate::scheduler::UploadChecks;
use crate::services::{matches_ext_filters, mime, peer_kind_tag};

const MAX_GROUP_SIZE: usize = 10;
const MAX_UPLOAD_WALK_DEPTH: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UploadKind {
    Photo,
    Video(VideoMeta),
    Audio,
    Document,
}

impl UploadKind {
    pub(super) fn is_photo(self) -> bool {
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
pub(super) struct ValidatedThumb {
    pub(super) path: PathBuf,
    pub(super) canon_path: PathBuf,
    pub(super) identity: FileIdentity,
    pub(super) checks: Option<UploadChecks>,
    pub(super) meta: (u64, i64, u32),
    pub(super) mime: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum OsIdentity {
    Pair((u64, u64)),
    Hash(u64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(in crate::services) struct FileIdentity {
    pub(super) os: Option<OsIdentity>,
    pub(super) size: u64,
    pub(super) mtime_secs: i64,
    pub(super) mtime_subsec_nanos: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) sha256: Option<[u8; 32]>,
}

impl FileIdentity {
    pub(in crate::services) fn from_path(_path: &Path, meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        let os = {
            use std::os::unix::fs::MetadataExt;
            Some(OsIdentity::Pair((meta.dev(), meta.ino())))
        };
        #[cfg(windows)]
        let os = same_file::Handle::from_path(_path).ok().map(|handle| {
            use std::hash::{Hash as _, Hasher as _};
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            handle.hash(&mut hasher);
            OsIdentity::Hash(hasher.finish())
        });
        #[cfg(not(any(unix, windows)))]
        let os = None;
        let (mtime_secs, mtime_subsec_nanos) = modified_parts(meta);
        Self {
            os,
            size: meta.len(),
            mtime_secs,
            mtime_subsec_nanos,
            sha256: None,
        }
    }

    /// Hashes the file's current contents into `sha256`, failing if the metadata captured in
    /// `self` no longer describes the file when the read finishes. When `part_size` is given,
    /// the same single pass also records a per-part digest so wire payloads can be verified
    /// before every send without a second read.
    pub(super) fn fingerprint(
        &mut self,
        path: &Path,
        cancel: Option<&CancelToken>,
        part_size: Option<i32>,
    ) -> Result<Option<UploadChecks>, EngineError> {
        let mut checks = part_size.map(|part_size| UploadChecks {
            size: self.size,
            part_size,
            hashes: Vec::new(),
        });
        let mut f = crate::disk::open_regular_file(path, "upload input")?;
        let mut h = Sha256::new();
        let mut buf = vec![0_u8; part_size.unwrap_or(128 * 1024) as usize];
        let mut remaining = self.size;
        while remaining > 0 {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(EngineError::Canceled);
            }
            let n = remaining.min(buf.len() as u64) as usize;
            f.read_exact(&mut buf[..n])
                .map_err(|e| EngineError::from_io_with_path(path.display().to_string(), e))?;
            h.update(&buf[..n]);
            if let Some(c) = checks.as_mut() {
                c.hashes.push(Sha256::digest(&buf[..n]).into());
            }
            remaining -= n as u64;
        }
        let meta = f.metadata()?;
        if Self::from_path(path, &meta)
            != (Self {
                sha256: None,
                ..*self
            })
        {
            return Err(EngineError::Integrity(format!(
                "upload input '{}' changed during inspection",
                path.display()
            )));
        }
        self.sha256 = Some(h.finalize().into());
        Ok(checks)
    }

    /// A changed identity is conclusive. Failed reads must leave removal
    /// pending so recovery can retry without losing the delivery record.
    pub(super) fn matches(
        &self,
        path: &Path,
        meta: &std::fs::Metadata,
    ) -> Result<bool, EngineError> {
        if self.sha256.is_none() {
            return Ok(false);
        }
        let mut current = Self::from_path(path, meta);
        if self.os.is_some() && current.os.is_none() {
            return Err(EngineError::Io(format!(
                "cannot verify upload file identity at '{}'",
                path.display()
            )));
        }
        if current
            != (Self {
                sha256: None,
                ..*self
            })
        {
            return Ok(false);
        }
        current.fingerprint(path, None, None)?;
        Ok(self == &current)
    }
}

fn modified_parts(meta: &std::fs::Metadata) -> (i64, u32) {
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .unwrap_or_default();
    (mtime.as_secs() as i64, mtime.subsec_nanos())
}

#[derive(Debug, Clone)]
pub(super) struct DiscoveredFile {
    pub(super) path: PathBuf,
    pub(super) canon_path: PathBuf,
    pub(super) size: u64,
    pub(super) mtime_secs: i64,
    pub(super) mtime_subsec_nanos: u32,
    pub(super) identity: FileIdentity,
    pub(super) checks: Option<UploadChecks>,
}

#[derive(Debug, Clone)]
pub(super) struct PreparedUploadItem {
    pub(super) file: DiscoveredFile,
    pub(super) thumb: Option<ValidatedThumb>,
    pub(super) upload_name: String,
    pub(super) stem: String,
    pub(super) mime_type: String,
    pub(super) kind: UploadKind,
    pub(super) audio_meta: Option<AudioMeta>,
}

pub(super) fn collect_upload_files(
    paths: &[PathBuf],
    include_exts: &[String],
    exclude_exts: &[String],
) -> Result<Vec<DiscoveredFile>, EngineError> {
    let mut collected: Vec<PathBuf> = Vec::new();
    for p in paths {
        walk_upload_path_depth(p, &mut collected, 0)?;
    }

    collected.sort();
    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut out = Vec::new();

    for path in collected {
        if should_skip_discovered_path(&path, include_exts, exclude_exts) {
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
        let (mtime_secs, mtime_subsec_nanos) = modified_parts(&meta);
        let identity = FileIdentity::from_path(&path, &meta);

        out.push(DiscoveredFile {
            path,
            canon_path: canon,
            size,
            mtime_secs,
            mtime_subsec_nanos,
            identity,
            checks: None,
        });
    }

    Ok(out)
}

fn should_skip_discovered_path(
    path: &Path,
    include_exts: &[String],
    exclude_exts: &[String],
) -> bool {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy())
        .unwrap_or_default();
    name.to_ascii_lowercase().ends_with(".thumb")
        || !matches_ext_filters(&name, include_exts, exclude_exts)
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
    Ok(Some(ValidatedThumb {
        identity: FileIdentity::from_path(&thumb_path, &meta),
        checks: None,
        path: thumb_path,
        canon_path: thumb_canon_path,
        meta: thumb_meta,
        mime: detected_mime,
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
                    supports_streaming: info.supports_streaming,
                    round_message: false,
                }),
                None,
            ),
            Err(EngineError::InvalidInput(_)) => (UploadKind::Document, None),
            Err(err) => return Err(err),
        }
    } else if mime::is_audio_mime(&mime_type)
        && let Some(duration_secs) = audio_duration_secs(&file.path)?
    {
        (
            UploadKind::Audio,
            Some(AudioMeta {
                duration_secs,
                title: Some(stem.clone()),
                performer: None,
                voice: false,
            }),
        )
    } else {
        (UploadKind::Document, None)
    };

    // MTProto `InputMediaUploadedPhoto` has no thumb field, so only non-photo items pair `.thumb`.
    let thumb = if kind.is_photo() {
        None
    } else {
        find_and_validate_thumb(&file.path)?
    };

    Ok(PreparedUploadItem {
        file,
        thumb,
        upload_name,
        stem,
        mime_type,
        kind,
        audio_meta,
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
            && batch[0].kind.can_group_with(item.kind)
        {
            batch.push(item);
        } else {
            batches.push(vec![item]);
        }
    }
    batches
}

pub(super) fn compute_upload_idem_key(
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
        hash_idem_path(&mut hasher, &item.file.canon_path);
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
        if let Some(ref thumb) = item.thumb {
            hasher.update([1u8]);
            hash_idem_path(&mut hasher, &thumb.canon_path);
            let (t_size, t_secs, t_nanos) = thumb.meta;
            hasher.update(t_size.to_le_bytes());
            hasher.update(t_secs.to_le_bytes());
            hasher.update(t_nanos.to_le_bytes());
        } else {
            hasher.update([0u8]);
        }
        hasher.update([0xffu8]);
    }
    let hex = encode_hex_lower(&hasher.finalize());
    format!("upload_idem:{}:{hex}", ns.as_str())
}

fn hash_idem_path(hasher: &mut Sha256, path: &Path) {
    let bytes = path.as_os_str().as_encoded_bytes();
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use tdl_protocol::PeerIdKind;

    #[test]
    fn file_identity_accepts_legacy_pair_records() {
        let legacy: FileIdentity = serde_json::from_value(serde_json::json!({
            "os": [1, 2],
            "size": 3,
            "mtime_secs": 4,
            "mtime_subsec_nanos": 5
        }))
        .expect("legacy identity");
        assert_eq!(legacy.os, Some(OsIdentity::Pair((1, 2))));
        let hashed: FileIdentity = serde_json::from_value(serde_json::json!({
            "os": 99,
            "size": 3,
            "mtime_secs": 4,
            "mtime_subsec_nanos": 5
        }))
        .expect("hashed identity");
        assert_eq!(hashed.os, Some(OsIdentity::Hash(99)));
    }

    #[test]
    fn upload_idem_key_uses_canonical_thumb_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sub = tmp.path().join("sub");
        std::fs::create_dir_all(&sub).expect("mkdir sub");

        let direct_file = tmp.path().join("clip.bin");
        let thumb_file = tmp.path().join("clip.thumb");
        std::fs::write(&direct_file, b"payload").expect("write clip");
        // Minimal valid JPEG SOI + EOI magic bytes so MIME sniff accepts it as image/jpeg.
        std::fs::write(
            &thumb_file,
            [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0xFF, 0xD9],
        )
        .expect("write thumb");

        let dotted_file = sub.join("..").join("clip.bin");
        let direct_items: Vec<_> = collect_upload_files(&[direct_file], &[], &[])
            .expect("collect direct")
            .into_iter()
            .map(|f| prepare_upload_item(f, false).expect("prepare direct"))
            .collect();
        let dotted_items: Vec<_> = collect_upload_files(&[dotted_file], &[], &[])
            .expect("collect dotted")
            .into_iter()
            .map(|f| prepare_upload_item(f, false).expect("prepare dotted"))
            .collect();

        let direct_thumb = direct_items[0].thumb.as_ref().expect("direct thumb");
        let dotted_thumb = dotted_items[0].thumb.as_ref().expect("dotted thumb");
        assert_ne!(direct_thumb.path, dotted_thumb.path);
        assert_eq!(direct_thumb.canon_path, dotted_thumb.canon_path);

        let ns = Namespace::default();
        let target = PeerRefData {
            kind: PeerIdKind::User,
            id: 42,
            access_hash: None,
        };
        let k1 = compute_upload_idem_key(&ns, &target, None, "cap", &direct_items);
        let k2 = compute_upload_idem_key(&ns, &target, None, "cap", &dotted_items);
        assert_eq!(k1, k2);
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
        let collected =
            collect_upload_files(&[tmp.path().to_path_buf()], &[], &[]).expect("collect dir");
        assert_eq!(collected.len(), 1);
        assert_eq!(
            collected[0].path.file_name().and_then(|n| n.to_str()),
            Some("movie.part")
        );
        // An explicitly named .part file is still uploaded.
        let explicit = collect_upload_files(&[tmp.path().join("movie.part")], &[], &[])
            .expect("collect explicit");
        assert_eq!(explicit.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn upload_idem_path_hash_distinguishes_non_utf8_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let first = PathBuf::from(OsString::from_vec(b"/dir_\xff/clip.bin".to_vec()));
        let second = PathBuf::from(OsString::from_vec(b"/dir_\xfe/clip.bin".to_vec()));
        let mut first_hash = Sha256::new();
        hash_idem_path(&mut first_hash, &first);
        let mut second_hash = Sha256::new();
        hash_idem_path(&mut second_hash, &second);
        assert_ne!(first_hash.finalize(), second_hash.finalize());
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
            let err = collect_upload_files(std::slice::from_ref(&bad), &[], &[])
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

        let exclude_tmp = [".tmp".to_string()];
        let include_bin = [".bin".to_string()];
        let thumb_path = PathBuf::from(OsString::from_vec(b"/dir/clip_\xff.THUMB".to_vec()));
        let excluded_path = PathBuf::from(OsString::from_vec(b"/dir/scratch_\xff.tmp".to_vec()));
        let kept_path = PathBuf::from(OsString::from_vec(b"/dir/keep_\xff.bin".to_vec()));

        assert!(should_skip_discovered_path(&thumb_path, &[], &[]));
        assert!(should_skip_discovered_path(
            &excluded_path,
            &[],
            &exclude_tmp
        ));
        assert!(!should_skip_discovered_path(&kept_path, &[], &exclude_tmp));
        assert!(!should_skip_discovered_path(&kept_path, &include_bin, &[]));
        assert!(should_skip_discovered_path(
            &excluded_path,
            &include_bin,
            &[]
        ));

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
            let found = collect_upload_files(&[tmp.path().to_path_buf()], &[], &exclude_tmp)
                .expect("discovery must skip non-UTF-8 .thumb and excluded files");
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].path, keep);
        }
    }
}
