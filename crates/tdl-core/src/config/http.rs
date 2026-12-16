use std::io::Read as _;
use std::path::Path;

use super::{AppConfig, CoreError, ProxyConfig};

/// Maximum custom CA PEM bundle size accepted by config, update, and doctor probes.
pub(super) const MAX_CUSTOM_CA_PEM_BYTES: usize = 1024 * 1024;

/// Reads a custom CA PEM bundle from a regular file, rejecting special files and oversized inputs.
pub fn read_bounded_ca_pem(path: &Path) -> std::io::Result<Vec<u8>> {
    let canonical = std::fs::canonicalize(path)?;
    let meta = std::fs::symlink_metadata(&canonical)?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "custom CA PEM must be a regular file",
        ));
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        #[cfg(target_os = "linux")]
        let flags = 0x0002_0000 | 0x0000_0800; // O_NOFOLLOW | O_NONBLOCK
        #[cfg(target_os = "macos")]
        let flags = 0x0000_0100 | 0x0000_0004; // O_NOFOLLOW | O_NONBLOCK
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let flags = 0;
        options.custom_flags(flags);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options.open(&canonical)?;
    let fd_meta = file.metadata()?;
    if !fd_meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "custom CA PEM must be a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (meta.dev(), meta.ino()) != (fd_meta.dev(), fd_meta.ino()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "custom CA PEM changed while opening",
            ));
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if fd_meta.file_attributes() & 0x0000_0400 != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "custom CA PEM must not be a reparse point",
            ));
        }
    }
    let mut buf = Vec::new();
    file.take((MAX_CUSTOM_CA_PEM_BYTES as u64) + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_CUSTOM_CA_PEM_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("custom CA PEM exceeds {MAX_CUSTOM_CA_PEM_BYTES} byte limit"),
        ));
    }
    Ok(buf)
}

/// Strips any embedded `user:pass@` userinfo from a URL before logging or returning errors.
pub fn redact_url_credentials(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut parsed) if !parsed.username().is_empty() || parsed.password().is_some() => {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        Ok(parsed) if parsed.host_str().is_some() => raw.to_string(),
        Ok(_) | Err(_) => {
            let trimmed = raw.trim_start_matches(|c: char| c <= '\u{0020}' || c.is_whitespace());
            let trimmed_offset = raw.len() - trimmed.len();
            if let Some(colon) = trimmed.find(':') {
                let norm_scheme: String = trimmed[..colon]
                    .bytes()
                    .filter(|&b| !matches!(b, b'\t' | b'\n' | b'\r'))
                    .map(|b| (b as char).to_ascii_lowercase())
                    .collect();
                let valid_scheme = norm_scheme
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphabetic)
                    && norm_scheme
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
                if valid_scheme && norm_scheme != "file" {
                    let is_special_non_file = matches!(
                        norm_scheme.as_str(),
                        "http" | "https" | "ws" | "wss" | "ftp"
                    );
                    let after_colon = &trimmed[colon + 1..];
                    let mut slash_len = 0;
                    let mut saw_slash = false;
                    for &b in after_colon.as_bytes() {
                        match b {
                            b'/' | b'\\' => {
                                saw_slash = true;
                                slash_len += 1;
                            }
                            b'\t' | b'\n' | b'\r' => slash_len += 1,
                            _ => break,
                        }
                    }
                    if saw_slash || is_special_non_file {
                        let auth_start = trimmed_offset + colon + 1 + slash_len;
                        let rest = &raw[auth_start..];
                        let auth_end = if is_special_non_file {
                            rest.find(['/', '\\', '?', '#'])
                        } else {
                            rest.find(['/', '?', '#'])
                        }
                        .unwrap_or(rest.len());
                        if let Some(at_pos) = rest[..auth_end].rfind('@') {
                            let mut out = String::with_capacity(raw.len() - at_pos - 1);
                            out.push_str(&raw[..auth_start]);
                            out.push_str(&rest[at_pos + 1..]);
                            return out;
                        }
                    }
                }
            }
            raw.to_string()
        }
    }
}

pub(super) fn load_ca(path: &Path, source: &str) -> Result<Vec<u8>, CoreError> {
    read_bounded_ca_pem(path).map_err(|e| {
        CoreError::InvalidConfig(format!("failed to read {source} '{}': {e}", path.display()))
    })
}

impl AppConfig {
    /// Replaces the proxy only after CA loading and validation succeed.
    pub fn set_proxy(&mut self, proxy: ProxyConfig) -> Result<(), CoreError> {
        let mut next = Self {
            proxy,
            ..self.clone()
        };
        next.sync_proxy_ca()?;
        next.validate()?;
        *self = next;
        Ok(())
    }

    /// Propagates `custom_ca_pem_path` onto `ProxyConfig::HttpConnect` without altering `tls_verify`.
    pub fn sync_proxy_ca(&mut self) -> Result<(), CoreError> {
        if let ProxyConfig::HttpConnect { custom_ca_pem, .. } = &mut self.proxy {
            *custom_ca_pem = self
                .custom_ca_pem_path
                .as_deref()
                .map(|path| load_ca(path, "custom CA PEM"))
                .transpose()?;
        }
        Ok(())
    }
}
