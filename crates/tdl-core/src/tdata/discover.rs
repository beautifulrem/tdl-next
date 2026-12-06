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
    let appdata = std::env::var_os("APPDATA")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let xdg = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    discover_tdata_paths_for(
        TargetOs::current(),
        home.as_deref(),
        appdata.as_deref(),
        xdg.as_deref(),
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
                let legacy_tdata = h.join(".TelegramDesktop/tdata");
                if has_any_settings_file(&legacy_tdata) {
                    return vec![legacy_tdata];
                }
                paths.push(h.join(".local/share/Telegram Desktop/tdata"));
                paths.push(h.join(".local/share/KotatogramDesktop/tdata"));
                paths.push(h.join(".local/share/64Gram/tdata"));
                paths.push(h.join(".local/share/TelegramDesktop/tdata"));

                // Fix Go `tpath_linux.go:32`: expand `<home>/snap/telegram-desktop/*/...` cleanly
                let snap_base = h.join("snap/telegram-desktop");
                if let Ok(entries) = fs::read_dir(&snap_base) {
                    let mut snap_entries: Vec<PathBuf> = entries
                        .flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|e| e.path().join(".local/share/TelegramDesktop/tdata"))
                        .collect();
                    snap_entries.sort();
                    paths.extend(snap_entries);
                }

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

fn has_any_settings_file(tdata_dir: &Path) -> bool {
    ['0', '1', 's']
        .iter()
        .any(|suf| tdata_dir.join(format!("settings{suf}")).is_file())
}
