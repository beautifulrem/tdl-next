use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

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
                // Keep legacy priority first without short-circuiting modern/Snap/Flatpak/XDG
                // fallbacks when a stale or symlinked `.TelegramDesktop/tdata` lacks `key_data*`.
                paths.push(h.join(".TelegramDesktop/tdata"));
                paths.push(h.join(".local/share/Telegram Desktop/tdata"));
                paths.push(h.join(".local/share/KotatogramDesktop/tdata"));
                paths.push(h.join(".local/share/64Gram/tdata"));
                paths.push(h.join(".local/share/TelegramDesktop/tdata"));

                // Fix Go `tpath_linux.go:32`: expand `<home>/snap/telegram-desktop/*/...` cleanly.
                // Prefer the real directory referenced by a safe single-component `current`
                // symlink, then numeric revisions descending (`10000` > `6088` > `5913`), then
                // non-numeric directories such as `common`.
                let snap_base = h.join("snap/telegram-desktop");
                if let Ok(entries) = fs::read_dir(&snap_base) {
                    let current_rev =
                        fs::read_link(snap_base.join("current"))
                            .ok()
                            .and_then(|target| {
                                let mut comps = target.components();
                                match (comps.next(), comps.next()) {
                                    (Some(Component::Normal(name)), None) => {
                                        Some(name.to_os_string())
                                    }
                                    _ => None,
                                }
                            });
                    let mut snap_entries: Vec<(OsString, PathBuf)> = entries
                        .flatten()
                        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                        .map(|e| {
                            (
                                e.file_name(),
                                e.path().join(".local/share/TelegramDesktop/tdata"),
                            )
                        })
                        .collect();
                    snap_entries.sort_by(|(a_name, _), (b_name, _)| {
                        let rank = |name: &OsString| {
                            let is_current = current_rev.as_deref() == Some(name.as_os_str());
                            let numeric = name.to_str().and_then(|s| s.parse::<u64>().ok());
                            match (is_current, numeric) {
                                (true, _) => (0u8, 0u64),
                                (false, Some(rev)) => (1u8, u64::MAX - rev),
                                (false, None) => (2u8, 0u64),
                            }
                        };
                        rank(a_name)
                            .cmp(&rank(b_name))
                            .then_with(|| a_name.cmp(b_name))
                    });
                    paths.extend(snap_entries.into_iter().map(|(_, path)| path));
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
