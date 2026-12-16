use std::cmp::Reverse;
use std::fs;
use std::path::{Path, PathBuf};

use crate::config::home_dir;

/// Operating system selector for testable `tdata` path discovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    MacOs,
    Linux,
    Windows,
    Other,
}

impl TargetOs {
    /// Returns the compile-time host OS.
    const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "windows") {
            Self::Windows
        } else {
            Self::Other
        }
    }
}

/// Discovers candidate Telegram Desktop `tdata` directories for the current OS.
pub fn discover_tdata_paths() -> Vec<PathBuf> {
    let home = home_dir();
    let env_path = |name| {
        std::env::var_os(name)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    };
    discover_tdata_paths_for(
        TargetOs::current(),
        home.as_deref(),
        env_path("APPDATA").as_deref(),
        env_path("XDG_DATA_HOME").as_deref(),
    )
}

/// Cross-platform `tdata` directory discovery (fixes Go `tpath_linux.go:32` literal `~` snap glob bug).
pub fn discover_tdata_paths_for(
    os: TargetOs,
    home: Option<&Path>,
    appdata: Option<&Path>,
    xdg_data_home: Option<&Path>,
) -> Vec<PathBuf> {
    match os {
        TargetOs::MacOs => home
            .map(|h| vec![h.join("Library/Application Support/Telegram Desktop/tdata")])
            .unwrap_or_default(),
        TargetOs::Linux => {
            let mut paths = Vec::new();
            if let Some(h) = home {
                // Keep legacy priority first without short-circuiting modern/Snap/Flatpak/XDG
                // fallbacks when a stale or symlinked `.TelegramDesktop/tdata` lacks `key_data*`.
                paths.push(h.join(".TelegramDesktop/tdata"));
                paths.push(h.join(".local/share/Telegram Desktop/tdata"));
                paths.push(h.join(".local/share/KotatogramDesktop/tdata"));
                paths.push(h.join(".local/share/64Gram/tdata"));
                paths.push(h.join(".local/share/TelegramDesktop/tdata"));

                append_snap_paths(&mut paths, &h.join("snap/telegram-desktop"));

                // Flatpak candidate
                paths.push(h.join(".var/app/org.telegram.desktop/data/TelegramDesktop/tdata"));
            }
            if let Some(xdg) = xdg_data_home {
                let candidate = xdg.join("TelegramDesktop/tdata");
                if !paths.contains(&candidate) {
                    paths.push(candidate);
                }
            }
            paths
        }
        TargetOs::Windows => {
            let Some(app) = appdata else {
                return Vec::new();
            };
            vec![
                app.join("Telegram Desktop").join("tdata"),
                app.join("Telegram Desktop UWP").join("tdata"),
            ]
        }
        TargetOs::Other => Vec::new(),
    }
}

// Rank only real directories already found under the Snap root. A symlink target
// outside it cannot equal one directory name and is never used as a candidate path.
fn append_snap_paths(paths: &mut Vec<PathBuf>, base: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let current = fs::read_link(base.join("current")).ok();
    let mut revisions = Vec::new();
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let name = entry.file_name();
            let number = name.to_str().and_then(|s| s.parse::<u64>().ok());
            let is_current = current.as_deref() == Some(Path::new(&name));
            revisions.push((!is_current, Reverse(number), name));
        }
    }
    // Current first, numeric revisions newest first, then names such as "common".
    revisions.sort_unstable();
    paths.extend(
        revisions
            .into_iter()
            .map(|(_, _, name)| base.join(name).join(".local/share/TelegramDesktop/tdata")),
    );
}
