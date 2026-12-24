//! How a `tdln` binary was installed, and so how it gets updated.
//!
//! Only binaries that came from a release archive or the install scripts replace
//! themselves (`tdln update`). Package managers keep their own records of what they
//! installed, so those binaries are updated with the package manager's command, and a
//! container image is replaced by pulling a newer image.

use std::path::Path;

use serde::Serialize;

use super::{UPDATE_REPO_NAME, UPDATE_REPO_OWNER};

/// The variable that names the install channel. The npm launcher and the Docker images set
/// it; a packager may set it too. Unknown values fall back to detection from the path.
pub(super) const INSTALL_CHANNEL_ENV: &str = "TDLN_INSTALL_CHANNEL";

/// The npm package that ships `tdln`.
const NPM_PACKAGE: &str = "tdl-next";

/// The GHCR image that ships `tdln`.
const CONTAINER_IMAGE: &str = "ghcr.io/beautifulrem/tdl-next";

/// The winget package that ships `tdln`.
const WINGET_PACKAGE: &str = "beautifulrem.tdl-next";

/// A JavaScript package manager that installed the `tdl-next` npm package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeManager {
    Npm,
    Pnpm,
    Bun,
    Yarn,
}

impl NodeManager {
    fn name(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Bun => "bun",
            Self::Yarn => "yarn",
        }
    }
}

/// Where a package manager put the `tdl-next` package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeScope {
    /// `npm install -g` and the like.
    Global,
    /// A project's `node_modules`.
    Project,
    /// A one-off run from the package manager's cache (`npx`, `pnpm dlx`, `bunx`).
    OneOff,
}

/// How this `tdln` was installed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum InstallChannel {
    /// A release archive or the install script: `tdln update` replaces the binary in place.
    Standalone,
    /// The `tdl-next` npm package.
    Node {
        manager: NodeManager,
        scope: NodeScope,
    },
    /// `cargo install`.
    Cargo,
    /// A Homebrew formula.
    Homebrew { formula: String },
    /// A Scoop bucket.
    Scoop,
    /// The winget package.
    Winget,
    /// A container image.
    Container,
    /// A binary built in a source checkout (`target/release`).
    Source,
}

/// What to do about a newer release on a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateRoute {
    /// `tdln` replaces its own binary, as `tdln update` does.
    SelfUpdate,
    /// The channel's own command, which `tdln` shows but never runs.
    Command(String),
    /// Nothing to offer: a container is replaced by pulling a newer image, so it shows no
    /// update notices.
    Silent,
}

impl InstallChannel {
    /// A short description for notices: `npm (global)`, `cargo install`, ...
    pub fn label(&self) -> String {
        match self {
            Self::Standalone => "release binary".to_string(),
            Self::Node { manager, scope } => {
                let scope = match scope {
                    NodeScope::Global => "global",
                    NodeScope::Project => "project",
                    NodeScope::OneOff => "one-off run",
                };
                format!("{} ({scope})", manager.name())
            }
            Self::Cargo => "cargo install".to_string(),
            Self::Homebrew { .. } => "Homebrew".to_string(),
            Self::Scoop => "Scoop".to_string(),
            Self::Winget => "winget".to_string(),
            Self::Container => "container image".to_string(),
            Self::Source => "source build".to_string(),
        }
    }

    /// How to update to `version` (`0.1.7`, no leading `v`) on this channel.
    pub fn route(&self, version: &str) -> UpdateRoute {
        let version = super::strip_v_prefix(version);
        match self {
            Self::Standalone => UpdateRoute::SelfUpdate,
            Self::Node { .. } if is_prerelease(version) => UpdateRoute::Silent,
            Self::Node { manager, scope } => {
                UpdateRoute::Command(node_command(*manager, *scope, version))
            }
            Self::Cargo => UpdateRoute::Command(format!(
                "cargo install --locked --git https://github.com/{UPDATE_REPO_OWNER}/{UPDATE_REPO_NAME}.git --tag v{version} tdl-cli"
            )),
            Self::Homebrew { formula } => UpdateRoute::Command(format!("brew upgrade {formula}")),
            Self::Scoop => UpdateRoute::Command("scoop update tdln".to_string()),
            Self::Winget => {
                UpdateRoute::Command(format!("winget upgrade --exact --id {WINGET_PACKAGE}"))
            }
            Self::Container => UpdateRoute::Silent,
            Self::Source => UpdateRoute::Command(
                "git pull && cargo build --release --locked --bin tdln".to_string(),
            ),
        }
    }

    /// Whether `tdln update` may replace this binary in place: release binaries and source
    /// builds. Package managers and container images update through their own tools.
    pub fn self_updates(&self) -> bool {
        matches!(self, Self::Standalone | Self::Source)
    }

    /// The command that updates this channel, for channels `tdln update` must not touch:
    /// a package manager's install or a container image. `None` where `tdln update` works.
    /// With an explicit version, only suggest commands that select that release.
    pub fn managed_update_hint_for(&self, version: &str, pinned: bool) -> Option<String> {
        match self {
            Self::Standalone | Self::Source => None,
            Self::Homebrew { .. } | Self::Scoop | Self::Winget if pinned => None,
            Self::Container if pinned || is_prerelease(version) => Some(format!(
                "docker pull {CONTAINER_IMAGE}:v{}",
                super::strip_v_prefix(version)
            )),
            Self::Container => Some(format!("docker pull {CONTAINER_IMAGE}:latest")),
            other => match other.route(version) {
                UpdateRoute::Command(cmd) => Some(cmd),
                UpdateRoute::SelfUpdate | UpdateRoute::Silent => None,
            },
        }
    }
}

fn is_prerelease(version: &str) -> bool {
    semver::Version::parse(super::strip_v_prefix(version)).is_ok_and(|v| !v.pre.is_empty())
}

fn node_command(manager: NodeManager, scope: NodeScope, version: &str) -> String {
    let pkg = format!("{NPM_PACKAGE}@{version}");
    match (manager, scope) {
        (NodeManager::Npm, NodeScope::Global) => format!("npm install -g {pkg}"),
        (NodeManager::Npm, NodeScope::Project) => format!("npm install {pkg}"),
        (NodeManager::Npm, NodeScope::OneOff) => format!("npx {pkg}"),
        (NodeManager::Pnpm, NodeScope::Global) => format!("pnpm add -g {pkg}"),
        (NodeManager::Pnpm, NodeScope::Project) => format!("pnpm add {pkg}"),
        (NodeManager::Pnpm, NodeScope::OneOff) => format!("pnpm dlx {pkg}"),
        (NodeManager::Bun, NodeScope::Global) => format!("bun add -g {pkg}"),
        (NodeManager::Bun, NodeScope::Project) => format!("bun add {pkg}"),
        (NodeManager::Bun, NodeScope::OneOff) => format!("bunx {pkg}"),
        (NodeManager::Yarn, NodeScope::Global) => format!("yarn global add {pkg}"),
        (NodeManager::Yarn, NodeScope::Project) => format!("yarn add {pkg}"),
        (NodeManager::Yarn, NodeScope::OneOff) => format!("yarn dlx {pkg}"),
    }
}

/// Works out how the binary at `exe` (already canonicalized) was installed.
///
/// `TDLN_INSTALL_CHANNEL` decides when it holds a known value; otherwise the path does:
/// `node_modules` for npm and friends, a Homebrew `Cellar`, the folders where Scoop and
/// winget keep their packages, the Cargo bin directory, or a source checkout's
/// `target/{debug,release}`. Everything else is a standalone binary.
pub fn detect_install_channel<F>(exe: &Path, get_env: F) -> InstallChannel
where
    F: Fn(&str) -> Option<String>,
{
    let raw = exe.to_string_lossy().replace('\\', "/");
    let lower = raw.to_ascii_lowercase();

    if let Some(marker) = get_env(INSTALL_CHANNEL_ENV) {
        let marker = marker.trim().to_ascii_lowercase();
        let named_manager = match marker.as_str() {
            "node" => Some(None),
            "npm" => Some(Some(NodeManager::Npm)),
            "pnpm" => Some(Some(NodeManager::Pnpm)),
            "bun" => Some(Some(NodeManager::Bun)),
            "yarn" => Some(Some(NodeManager::Yarn)),
            _ => None,
        };
        if let Some(manager) = named_manager {
            let (path_manager, scope) = node_layout(&lower);
            return InstallChannel::Node {
                manager: manager.unwrap_or(path_manager),
                scope,
            };
        }
        match marker.as_str() {
            "standalone" | "archive" | "script" => return InstallChannel::Standalone,
            "cargo" => return InstallChannel::Cargo,
            "docker" | "container" | "oci" => return InstallChannel::Container,
            "source" => return InstallChannel::Source,
            "scoop" => return InstallChannel::Scoop,
            "winget" => return InstallChannel::Winget,
            "homebrew" | "brew" => {
                return InstallChannel::Homebrew {
                    formula: homebrew_formula(&raw).unwrap_or_else(|| "tdln".to_string()),
                };
            }
            _ => {}
        }
    }

    if lower.contains("/node_modules/") {
        let (manager, scope) = node_layout(&lower);
        return InstallChannel::Node { manager, scope };
    }
    if let Some(formula) = homebrew_formula(&raw) {
        return InstallChannel::Homebrew { formula };
    }
    // Both can keep their packages in a folder with any name.
    if let Some((_, rest)) = lower.split_once("/apps/tdln/")
        && rest.starts_with(|c: char| c.is_ascii_digit())
        && rest.ends_with("/tdln.exe")
    {
        return InstallChannel::Scoop;
    }
    if lower.contains(&format!("/{WINGET_PACKAGE}_")) {
        return InstallChannel::Winget;
    }
    if in_cargo_bin(&raw, &get_env) {
        return InstallChannel::Cargo;
    }
    if in_cargo_target(exe) {
        return InstallChannel::Source;
    }
    InstallChannel::Standalone
}

/// The package manager and install scope a lowercased `node_modules` path points at.
fn node_layout(lower: &str) -> (NodeManager, NodeScope) {
    let manager = if lower.contains("/.pnpm/") || lower.contains("/pnpm/") {
        NodeManager::Pnpm
    } else if lower.contains("/.bun/") || lower.contains("/bunx-") {
        NodeManager::Bun
    } else if lower.contains("/.yarn/") || lower.contains("/yarn/") {
        NodeManager::Yarn
    } else {
        NodeManager::Npm
    };
    let one_off = lower.contains("/_npx/")
        || lower.contains("/dlx/")
        || lower.contains("/dlx-")
        || lower.contains("/bunx-");
    let global = lower.contains("/lib/node_modules/")
        || lower.contains("/npm/node_modules/")
        || lower.contains("/pnpm/global/")
        || lower.contains("/.bun/install/global/")
        || lower.contains("/yarn/global/")
        || lower.contains("/yarn/data/global/");
    let scope = if one_off {
        NodeScope::OneOff
    } else if global {
        NodeScope::Global
    } else {
        NodeScope::Project
    };
    (manager, scope)
}

/// The formula name in `.../Cellar/<formula>/<version>/bin/tdln`.
fn homebrew_formula(raw: &str) -> Option<String> {
    let (_, rest) = raw.split_once("/Cellar/")?;
    let formula = rest.split('/').next()?;
    (!formula.is_empty()).then(|| formula.to_string())
}

/// Strips Windows verbatim prefixes (`\\?\` / `\\?\UNC\` after `\` -> `/` normalization) so
/// canonicalized executable paths match plain `CARGO_HOME` environment values.
fn strip_windows_verbatim_prefix(path: &str) -> std::borrow::Cow<'_, str> {
    let Some(rest) = path.strip_prefix("//?/") else {
        return std::borrow::Cow::Borrowed(path);
    };
    if rest
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("unc/"))
    {
        std::borrow::Cow::Owned(format!("//{}", &rest[4..]))
    } else {
        std::borrow::Cow::Borrowed(rest)
    }
}

/// Whether `raw` sits directly in `$CARGO_HOME/bin` (default `~/.cargo/bin`).
fn in_cargo_bin<F>(raw: &str, get_env: &F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let Some((dir, _)) = raw.rsplit_once('/') else {
        return false;
    };
    let dir = strip_windows_verbatim_prefix(dir.trim_end_matches('/'));
    let same = |a: &str, b: &str| {
        if cfg!(windows) {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    if dir
        .get(dir.len().saturating_sub("/.cargo/bin".len())..)
        .is_some_and(|tail| same(tail, "/.cargo/bin"))
    {
        return true;
    }
    get_env("CARGO_HOME")
        .map(|home| home.trim().replace('\\', "/"))
        .filter(|home| !home.is_empty())
        .is_some_and(|home| {
            let norm_home = strip_windows_verbatim_prefix(home.trim_end_matches('/'));
            same(&dir, &format!("{norm_home}/bin"))
        })
}

/// Whether `exe` is a build output: `target/{debug,release}/tdln`, optionally with a
/// target triple between (`target/x86_64-unknown-linux-gnu/release/tdln`).
fn in_cargo_target(exe: &Path) -> bool {
    let mut dirs = exe
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .map(|p| p.file_name().map(|n| n.to_string_lossy().to_string()));
    let Some(Some(profile)) = dirs.next() else {
        return false;
    };
    if profile != "debug" && profile != "release" {
        return false;
    }
    match dirs.next() {
        Some(Some(parent)) if parent == "target" => true,
        Some(Some(_)) => matches!(dirs.next(), Some(Some(grand)) if grand == "target"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn detect(path: &str, env: &[(&str, &str)]) -> InstallChannel {
        let env: Vec<(String, String)> = env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        detect_install_channel(&PathBuf::from(path), |key| {
            env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
        })
    }

    fn node(manager: NodeManager, scope: NodeScope) -> InstallChannel {
        InstallChannel::Node { manager, scope }
    }

    #[test]
    fn script_and_archive_installs_are_standalone() {
        for path in [
            "/usr/local/bin/tdln",
            "/home/u/.local/bin/tdln",
            "/tmp/pytest-of-u/pytest-3/sandbox/upgrade_bin/tdln",
            "C:\\Users\\u\\AppData\\Local\\Programs\\tdln\\tdln.exe",
        ] {
            assert_eq!(detect(path, &[]), InstallChannel::Standalone, "{path}");
        }
    }

    #[test]
    fn npm_layouts_map_to_manager_and_scope() {
        let cases = [
            (
                "/usr/local/lib/node_modules/tdl-next/node_modules/tdl-next-darwin-arm64/bin/tdln",
                node(NodeManager::Npm, NodeScope::Global),
            ),
            (
                "/home/u/.nvm/versions/node/v22.1.0/lib/node_modules/tdl-next/node_modules/tdl-next-linux-x64-gnu/bin/tdln",
                node(NodeManager::Npm, NodeScope::Global),
            ),
            (
                "C:\\Users\\u\\AppData\\Roaming\\npm\\node_modules\\tdl-next\\node_modules\\tdl-next-windows-x64\\bin\\tdln.exe",
                node(NodeManager::Npm, NodeScope::Global),
            ),
            (
                "/work/app/node_modules/tdl-next-linux-x64-gnu/bin/tdln",
                node(NodeManager::Npm, NodeScope::Project),
            ),
            (
                "/home/u/.npm/_npx/1a2b3c/node_modules/tdl-next-linux-x64-gnu/bin/tdln",
                node(NodeManager::Npm, NodeScope::OneOff),
            ),
            (
                "/Users/u/Library/pnpm/global/5/.pnpm/tdl-next-darwin-arm64@0.1.6/node_modules/tdl-next-darwin-arm64/bin/tdln",
                node(NodeManager::Pnpm, NodeScope::Global),
            ),
            (
                "/work/app/node_modules/.pnpm/tdl-next-darwin-arm64@0.1.6/node_modules/tdl-next-darwin-arm64/bin/tdln",
                node(NodeManager::Pnpm, NodeScope::Project),
            ),
            (
                "/Users/u/Library/Caches/pnpm/dlx/abc/node_modules/.pnpm/tdl-next-darwin-arm64@0.1.6/node_modules/tdl-next-darwin-arm64/bin/tdln",
                node(NodeManager::Pnpm, NodeScope::OneOff),
            ),
            (
                "/home/u/.bun/install/global/node_modules/tdl-next-linux-x64-gnu/bin/tdln",
                node(NodeManager::Bun, NodeScope::Global),
            ),
            (
                "/tmp/bunx-1000-tdl-next@latest/node_modules/tdl-next-linux-x64-gnu/bin/tdln",
                node(NodeManager::Bun, NodeScope::OneOff),
            ),
            (
                "/home/u/.config/yarn/global/node_modules/tdl-next-linux-x64-gnu/bin/tdln",
                node(NodeManager::Yarn, NodeScope::Global),
            ),
        ];
        for (path, want) in cases {
            assert_eq!(detect(path, &[]), want, "{path}");
        }
    }

    #[test]
    fn the_launcher_marker_wins_and_the_path_refines_it() {
        let nested =
            "/project/node_modules/.pnpm/tdl-next/node_modules/tdl-next-linux-x64-gnu/bin/tdln";
        assert_eq!(
            detect(nested, &[(INSTALL_CHANNEL_ENV, "node")]),
            node(NodeManager::Pnpm, NodeScope::Project)
        );
        assert_eq!(
            detect(nested, &[(INSTALL_CHANNEL_ENV, "npm")]),
            node(NodeManager::Npm, NodeScope::Project)
        );
        // The npm launcher sets the marker; the path still says global vs project.
        assert_eq!(
            detect(
                "/usr/local/lib/node_modules/tdl-next/node_modules/tdl-next-darwin-arm64/bin/tdln",
                &[(INSTALL_CHANNEL_ENV, "npm")],
            ),
            node(NodeManager::Npm, NodeScope::Global)
        );
        assert_eq!(
            detect("/usr/local/bin/tdln", &[(INSTALL_CHANNEL_ENV, " Docker ")]),
            InstallChannel::Container
        );
        assert_eq!(
            detect(
                "/home/u/.cargo/bin/tdln",
                &[(INSTALL_CHANNEL_ENV, "standalone")]
            ),
            InstallChannel::Standalone
        );
        assert_eq!(
            detect("/opt/tdln", &[(INSTALL_CHANNEL_ENV, "pnpm")]),
            node(NodeManager::Pnpm, NodeScope::Project)
        );
        // Unknown markers fall back to the path.
        assert_eq!(
            detect(
                "/home/u/.cargo/bin/tdln",
                &[(INSTALL_CHANNEL_ENV, "flatpak")]
            ),
            InstallChannel::Cargo
        );
    }

    #[test]
    fn windows_package_managers_have_their_own_update_command() {
        for (path, channel, command) in [
            (
                r"\\?\C:\Users\u\scoop\apps\tdln\0.2.4\tdln.exe",
                InstallChannel::Scoop,
                "scoop update tdln",
            ),
            (
                r"\\?\D:\Tools\apps\tdln\0.2.4\tdln.exe",
                InstallChannel::Scoop,
                "scoop update tdln",
            ),
            (
                r"\\?\C:\Users\u\AppData\Local\Microsoft\WinGet\Packages\beautifulrem.tdl-next_Microsoft.Winget.Source_8wekyb3d8bbwe\tdln.exe",
                InstallChannel::Winget,
                "winget upgrade --exact --id beautifulrem.tdl-next",
            ),
            (
                r"\\?\D:\Packages\beautifulrem.tdl-next_Microsoft.Winget.Source_8wekyb3d8bbwe\tdln.exe",
                InstallChannel::Winget,
                "winget upgrade --exact --id beautifulrem.tdl-next",
            ),
        ] {
            assert_eq!(detect(path, &[]), channel);
            assert_eq!(
                channel.managed_update_hint_for("0.2.5", false).as_deref(),
                Some(command)
            );
            // These commands cannot select an older release.
            assert_eq!(channel.managed_update_hint_for("0.2.5", true), None);
        }
        assert_eq!(
            detect(r"\\?\D:\apps\tdln\tdln.exe", &[]),
            InstallChannel::Standalone
        );
    }

    #[test]
    fn cargo_homebrew_and_source_builds_are_recognized() {
        assert_eq!(
            detect("/home/u/.cargo/bin/tdln", &[]),
            InstallChannel::Cargo
        );
        assert_eq!(
            detect(
                "/opt/rust/cargo/bin/tdln",
                &[("CARGO_HOME", "/opt/rust/cargo/")]
            ),
            InstallChannel::Cargo
        );
        assert_eq!(
            detect("/opt/homebrew/Cellar/tdl-next/0.1.6/bin/tdln", &[]),
            InstallChannel::Homebrew {
                formula: "tdl-next".to_string()
            }
        );
        for path in [
            "/src/tdl-next/target/release/tdln",
            "/src/tdl-next/target/debug/tdln",
            "/src/tdl-next/target/x86_64-unknown-linux-gnu/release/tdln",
        ] {
            assert_eq!(detect(path, &[]), InstallChannel::Source, "{path}");
        }
        // A directory merely named `release` is not a build output.
        assert_eq!(detect("/opt/release/tdln", &[]), InstallChannel::Standalone);
    }

    #[test]
    fn routes_give_each_channel_its_own_command() {
        assert_eq!(
            InstallChannel::Standalone.route("0.1.7"),
            UpdateRoute::SelfUpdate
        );
        assert_eq!(
            node(NodeManager::Npm, NodeScope::Global).route("0.1.7"),
            UpdateRoute::Command("npm install -g tdl-next@0.1.7".to_string())
        );
        assert_eq!(
            node(NodeManager::Bun, NodeScope::OneOff).route("0.1.7"),
            UpdateRoute::Command("bunx tdl-next@0.1.7".to_string())
        );
        assert_eq!(
            InstallChannel::Cargo.route("v0.1.7"),
            UpdateRoute::Command(
                "cargo install --locked --git https://github.com/beautifulrem/tdl-next.git --tag v0.1.7 tdl-cli"
                    .to_string()
            )
        );
        assert_eq!(
            InstallChannel::Homebrew {
                formula: "tdl-next".to_string()
            }
            .route("0.1.7"),
            UpdateRoute::Command("brew upgrade tdl-next".to_string())
        );
        assert_eq!(
            InstallChannel::Container.route("0.1.7"),
            UpdateRoute::Silent
        );
    }

    #[test]
    fn node_routes_pin_the_requested_version_for_every_manager_and_scope() {
        for manager in [
            NodeManager::Npm,
            NodeManager::Pnpm,
            NodeManager::Bun,
            NodeManager::Yarn,
        ] {
            for scope in [NodeScope::Global, NodeScope::Project, NodeScope::OneOff] {
                let UpdateRoute::Command(command) = node(manager, scope).route("0.1.7") else {
                    panic!("node route must be a command");
                };
                assert!(command.contains("tdl-next@0.1.7"), "{command}");
                assert!(!command.contains("@latest"), "{command}");
            }
        }
    }

    #[test]
    fn managed_prerelease_hints_follow_the_release_channels() {
        let version = "0.2.0-rc.1";
        assert_eq!(
            InstallChannel::Container
                .managed_update_hint_for(version, false)
                .as_deref(),
            Some("docker pull ghcr.io/beautifulrem/tdl-next:v0.2.0-rc.1")
        );
        assert!(
            node(NodeManager::Npm, NodeScope::Global)
                .managed_update_hint_for(version, false)
                .is_none()
        );
        assert!(matches!(
            node(NodeManager::Pnpm, NodeScope::Project).route(version),
            UpdateRoute::Silent
        ));
    }

    #[test]
    fn only_package_managers_and_containers_keep_tdln_update_out() {
        assert!(InstallChannel::Standalone.self_updates());
        assert!(InstallChannel::Source.self_updates());
        assert!(!InstallChannel::Cargo.self_updates());
        assert!(!InstallChannel::Container.self_updates());
        assert!(!node(NodeManager::Npm, NodeScope::Global).self_updates());
        assert_eq!(
            InstallChannel::Standalone.managed_update_hint_for("0.1.7", false),
            None
        );
        assert_eq!(
            InstallChannel::Source.managed_update_hint_for("0.1.7", false),
            None
        );
        assert_eq!(
            InstallChannel::Container.managed_update_hint_for("0.1.7", false),
            Some("docker pull ghcr.io/beautifulrem/tdl-next:latest".to_string())
        );
        assert_eq!(
            node(NodeManager::Npm, NodeScope::Project).managed_update_hint_for("0.1.7", false),
            Some("npm install tdl-next@0.1.7".to_string())
        );
    }

    #[test]
    fn cargo_home_matches_windows_verbatim_canonical_paths() {
        assert_eq!(
            detect(
                r"\\?\D:\rust\cargo\bin\tdln.exe",
                &[("CARGO_HOME", r"D:\rust\cargo")],
            ),
            InstallChannel::Cargo
        );
        assert_eq!(
            detect(
                r"\\?\UNC\filesrv\share\cargo\bin\tdln.exe",
                &[("CARGO_HOME", r"\\filesrv\share\cargo")],
            ),
            InstallChannel::Cargo
        );
        // Non-ASCII right after `\\?\` must never panic on prefix inspection.
        assert_eq!(
            detect(
                r"\\?\日本語\cargo\bin\tdln.exe",
                &[("CARGO_HOME", r"日本語\cargo")],
            ),
            InstallChannel::Cargo
        );
    }
}
