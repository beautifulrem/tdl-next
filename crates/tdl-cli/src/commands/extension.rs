use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use tdl_core::{AppConfig, SafePath, validate_path_segment};

use crate::cli::{ExtensionArgs, ExtensionCommands};
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stderr_line, write_stdout_line};

const DEPRECATION_NOTICE: &str = "Legacy Go `tdl` binary extensions are deprecated and unsigned binary execution is blocked in TDL Next for security (eliminating /tmp raw-session leaks and arbitrary code execution). Use native `tdln` commands (`--json`, `--jsonl`, `chat export`, `dl`, `up`, `forward`) or see `docs/migration.md`.";

pub(super) async fn run(
    args: ExtensionArgs,
    app: &AppConfig,
    output: OutputConfig,
) -> Result<CliExit, CliError> {
    let data_dir = app.data_dir.clone();
    let ext_root = data_dir.join("extensions");

    match args.command {
        ExtensionCommands::List => run_list(data_dir, ext_root, &output).await,
        ExtensionCommands::Install(inst) => {
            for target in &inst.targets {
                validate_extension_target_no_traversal(target)?;
            }
            let joined = inst
                .targets
                .iter()
                .map(|t| tdl_core::text::sanitize_single_line(t))
                .collect::<Vec<_>>()
                .join(", ");
            report_blocked_action(
                "install",
                "targets",
                &inst.targets,
                args.dry_run,
                &format!(
                    "[dry-run] Extension install is blocked/deprecated in TDL Next ({joined}). No files modified. {DEPRECATION_NOTICE}"
                ),
                &format!(
                    "blocked: unsigned extension install for '{joined}' is disabled in TDL Next. {DEPRECATION_NOTICE}"
                ),
                &output,
            )
        }
        ExtensionCommands::Upgrade(upg) => {
            for name in &upg.names {
                validate_extension_name_segment(name)?;
            }
            report_blocked_action(
                "upgrade",
                "names",
                &upg.names,
                args.dry_run,
                &format!(
                    "[dry-run] Extension upgrade is blocked/deprecated in TDL Next. No files modified. {DEPRECATION_NOTICE}"
                ),
                &format!(
                    "blocked: unsigned extension upgrade is disabled in TDL Next. {DEPRECATION_NOTICE}"
                ),
                &output,
            )
        }
        ExtensionCommands::Remove(rem) => {
            run_remove(data_dir, ext_root, &rem.names, args.dry_run, &output).await
        }
    }
}

fn list_legacy_extension_dirs(data_dir: &Path, ext_root: &Path) -> Result<Vec<String>, CliError> {
    let mut found = Vec::new();
    let meta = match fs::symlink_metadata(ext_root) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(err) => return Err(CliError::Io(err)),
    };
    if meta.file_type().is_symlink() {
        return Err(CliError::Usage(format!(
            "refusing symlinked extensions directory '{}'",
            ext_root.display()
        )));
    }
    if !meta.is_dir() {
        return Ok(found);
    }
    ensure_extensions_root_under_data_dir(data_dir, ext_root)?;
    for entry in fs::read_dir(ext_root)? {
        let entry = entry?;
        let entry_meta = fs::symlink_metadata(entry.path())?;
        if !entry_meta.file_type().is_symlink()
            && entry_meta.is_dir()
            && let Some(name) = entry.file_name().to_str()
        {
            found.push(name.to_string());
        }
    }
    found.sort();
    Ok(found)
}

async fn run_list(
    data_dir: PathBuf,
    ext_root: PathBuf,
    output: &OutputConfig,
) -> Result<CliExit, CliError> {
    let ext_root_for_task = ext_root.clone();
    let found = tokio::task::spawn_blocking(move || {
        list_legacy_extension_dirs(&data_dir, &ext_root_for_task)
    })
    .await
    .map_err(|e| CliError::General(format!("extension list task failed: {e}")))??;

    if output.json || output.jsonl {
        let payload = serde_json::json!({
            "deprecated": true,
            "execution_blocked": true,
            "extensions_dir": ext_root.display().to_string(),
            "legacy_entries": found,
            "guidance": DEPRECATION_NOTICE,
        });
        write_json(output, &payload)?;
    } else {
        write_stdout_line(DEPRECATION_NOTICE)?;
        if found.is_empty() {
            write_stdout_line("No legacy extensions found.")?;
        } else {
            write_stdout_line("Legacy extension directories (read-only; execution disabled):")?;
            for name in found {
                let clean = tdl_core::text::sanitize_single_line(&name);
                write_stdout_line(&format!("  - {clean}"))?;
            }
        }
    }
    Ok(CliExit::Ok)
}

fn report_blocked_action(
    action: &str,
    items_key: &str,
    items: &[String],
    dry_run: bool,
    dry_msg: &str,
    err_msg: &str,
    output: &OutputConfig,
) -> Result<CliExit, CliError> {
    if output.json || output.jsonl {
        let mut payload = serde_json::json!({
            "action": action,
            "dry_run": dry_run,
            "deprecated": true,
            "execution_blocked": true,
            "blocked": true,
            "guidance": DEPRECATION_NOTICE,
        });
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(items_key.to_string(), serde_json::json!(items));
        }
        write_json(output, &payload)?;
    } else if dry_run {
        write_stdout_line(dry_msg)?;
    } else {
        write_stderr_line(err_msg)?;
    }
    Ok(if dry_run {
        CliExit::Ok
    } else {
        CliExit::General
    })
}

async fn run_remove(
    data_dir: PathBuf,
    ext_root: PathBuf,
    names: &[String],
    dry_run: bool,
    output: &OutputConfig,
) -> Result<CliExit, CliError> {
    for name in names {
        validate_extension_name_segment(name)?;
    }
    let names_owned = names.to_vec();
    let data_dir_for_preflight = data_dir.clone();
    let ext_root_for_preflight = ext_root.clone();
    let dirs = tokio::task::spawn_blocking(move || {
        collect_legacy_extension_removals(
            &data_dir_for_preflight,
            &ext_root_for_preflight,
            &names_owned,
        )
    })
    .await
    .map_err(|e| CliError::General(format!("extension remove preflight task failed: {e}")))??;
    if !dry_run {
        tokio::task::spawn_blocking(move || -> Result<(), CliError> {
            for dir in dirs {
                dir.remove_dir_tree_checked()?;
            }
            Ok(())
        })
        .await
        .map_err(|e| CliError::General(format!("extension remove task failed: {e}")))??;
    }
    if output.json || output.jsonl {
        let payload = serde_json::json!({
            "action": "remove",
            "names": names,
            "dry_run": dry_run,
            "removed": !dry_run,
            "deprecated": true,
            "guidance": DEPRECATION_NOTICE,
        });
        write_json(output, &payload)?;
    } else if dry_run {
        write_stdout_line(&format!(
            "[dry-run] Would remove legacy extension(s): {}. {DEPRECATION_NOTICE}",
            names.join(", ")
        ))?;
    } else {
        write_stdout_line(&format!(
            "Removed legacy extension(s): {}. {DEPRECATION_NOTICE}",
            names.join(", ")
        ))?;
    }
    Ok(CliExit::Ok)
}

pub(super) async fn handle_external_subcommand(ext_args: &[OsString], app: &AppConfig) -> CliError {
    let cmd_name = ext_args
        .first()
        .and_then(|s| s.to_str())
        .unwrap_or("<unknown>")
        .to_string();
    let data_dir = app.data_dir.clone();
    let cmd_for_task = cmd_name.clone();
    let has_legacy_dir = tokio::task::spawn_blocking(move || {
        if cmd_for_task.contains(['/', '\\']) || cmd_for_task == "." || cmd_for_task.contains("..")
        {
            return false;
        }
        let ext_root = data_dir.join("extensions");
        let Ok(root_meta) = fs::symlink_metadata(&ext_root) else {
            return false;
        };
        if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
            return false;
        }
        if ensure_extensions_root_under_data_dir(&data_dir, &ext_root).is_err() {
            return false;
        }
        [
            ext_root.join(format!("tdln-{cmd_for_task}")),
            ext_root.join(format!("tdl-{cmd_for_task}")),
            ext_root.join(&cmd_for_task),
        ]
        .iter()
        .any(|p| fs::symlink_metadata(p).is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir()))
    })
    .await
    .unwrap_or(false);

    if has_legacy_dir {
        CliError::Usage(format!(
            "legacy extension '{cmd_name}' cannot be executed: {DEPRECATION_NOTICE}"
        ))
    } else {
        CliError::Usage(format!(
            "unrecognized subcommand '{cmd_name}'. Run `tdln --help` for supported commands."
        ))
    }
}

fn validate_extension_name_segment(name: &str) -> Result<(), CliError> {
    if name.trim().is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(CliError::Usage(format!(
            "invalid extension name '{name}': path traversal and separators are forbidden"
        )));
    }
    validate_path_segment(name).map_err(|e| CliError::Usage(e.to_string()))?;
    Ok(())
}

fn validate_extension_target_no_traversal(target: &str) -> Result<(), CliError> {
    if target.trim().is_empty() || target.contains("..") || target.contains('\0') {
        return Err(CliError::Usage(format!(
            "invalid extension target '{target}': path traversal is forbidden"
        )));
    }
    // Disallow absolute paths or multi-segment relative traversal outside owner/repo.
    let path = Path::new(target);
    if path.is_absolute() || target.contains('\\') {
        return Err(CliError::Usage(format!(
            "blocked unsafe extension path '{target}': arbitrary local binary installation is disabled"
        )));
    }
    Ok(())
}

fn ensure_extensions_root_under_data_dir(
    data_dir: &Path,
    ext_root: &Path,
) -> Result<PathBuf, CliError> {
    let canon_data = fs::canonicalize(data_dir)?;
    let canon_root = fs::canonicalize(ext_root)?;
    if canon_root != canon_data.join("extensions") {
        return Err(CliError::Usage(format!(
            "refusing extensions directory outside data directory: '{}'",
            ext_root.display()
        )));
    }
    Ok(canon_root)
}

fn collect_legacy_extension_dirs(
    data_dir: &Path,
    ext_root: &Path,
    name: &str,
) -> Result<Vec<SafePath>, CliError> {
    let root_meta = match fs::symlink_metadata(ext_root) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(CliError::Usage(format!(
                "legacy extension '{name}' not found under '{}'",
                ext_root.display()
            )));
        }
        Err(err) => return Err(CliError::Io(err)),
    };
    if root_meta.file_type().is_symlink() {
        return Err(CliError::Usage(format!(
            "refusing to remove under symlinked extensions directory '{}'",
            ext_root.display()
        )));
    }
    if !root_meta.is_dir() {
        return Err(CliError::Usage(format!(
            "legacy extension '{name}' not found under '{}'",
            ext_root.display()
        )));
    }
    let canon_root = ensure_extensions_root_under_data_dir(data_dir, ext_root)?;
    let candidates = [
        ext_root.join(format!("tdln-{name}")),
        ext_root.join(format!("tdl-{name}")),
        ext_root.join(name),
    ];
    let mut dirs_to_remove = Vec::new();
    for dir in candidates {
        if let Ok(meta) = fs::symlink_metadata(&dir) {
            if meta.file_type().is_symlink() {
                return Err(CliError::Usage(format!(
                    "refusing to remove symlinked extension entry '{}'",
                    dir.display()
                )));
            }
            if meta.is_dir() {
                ensure_direct_child_of(&canon_root, &dir)?;
                let file_name = dir.file_name().ok_or_else(|| {
                    CliError::Usage(format!("invalid extension path '{}'", dir.display()))
                })?;
                dirs_to_remove.push(SafePath::resolve_contained_dir(
                    &canon_root,
                    Path::new(file_name),
                )?);
            }
        }
    }
    if dirs_to_remove.is_empty() {
        return Err(CliError::Usage(format!(
            "legacy extension '{name}' not found under '{}'",
            ext_root.display()
        )));
    }
    Ok(dirs_to_remove)
}

fn collect_legacy_extension_removals(
    data_dir: &Path,
    ext_root: &Path,
    names: &[String],
) -> Result<Vec<SafePath>, CliError> {
    let mut dirs = Vec::new();
    let mut seen = HashSet::new();
    for name in names {
        for dir in collect_legacy_extension_dirs(data_dir, ext_root, name)? {
            if seen.insert(dir.as_path().to_path_buf()) {
                dirs.push(dir);
            }
        }
    }
    Ok(dirs)
}

fn ensure_direct_child_of(canon_root: &Path, child: &Path) -> Result<(), CliError> {
    let canon_child: PathBuf = fs::canonicalize(child)?;
    if canon_child.parent() != Some(canon_root) {
        return Err(CliError::Usage(format!(
            "refusing to remove path outside extensions directory: '{}'",
            child.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_only_returns_non_symlink_directories_and_remove_deletes_them() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ext_root = tmp.path().join("extensions");
        fs::create_dir_all(ext_root.join("tdl-alpha")).expect("create dir");
        fs::write(ext_root.join("stray.txt"), b"not a dir").expect("write file");

        let listed = list_legacy_extension_dirs(tmp.path(), &ext_root).expect("list");
        assert_eq!(listed, vec!["tdl-alpha".to_string()]);

        let dirs =
            collect_legacy_extension_dirs(tmp.path(), &ext_root, "alpha").expect("collect alpha");
        for dir in dirs {
            dir.remove_dir_tree_checked().expect("remove alpha");
        }
        assert!(!ext_root.join("tdl-alpha").exists());
        assert!(ext_root.join("stray.txt").exists());
    }

    #[test]
    fn remove_preflight_preserves_earlier_entries_when_a_later_name_is_missing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ext_root = tmp.path().join("extensions");
        fs::create_dir_all(ext_root.join("tdl-alpha")).expect("create alpha");

        let err = collect_legacy_extension_removals(
            tmp.path(),
            &ext_root,
            &["alpha".to_string(), "missing".to_string()],
        )
        .expect_err("missing extension must fail preflight");
        assert!(err.to_string().contains("not found"), "{err}");
        assert!(ext_root.join("tdl-alpha").is_dir());
    }

    #[test]
    fn remove_preflight_deduplicates_overlapping_names() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ext_root = tmp.path().join("extensions");
        fs::create_dir_all(ext_root.join("tdl-alpha")).expect("create alpha");
        let dirs = collect_legacy_extension_removals(
            tmp.path(),
            &ext_root,
            &["alpha".to_string(), "tdl-alpha".to_string()],
        )
        .expect("collect aliases");
        assert_eq!(dirs.len(), 1);
        assert_eq!(
            dirs[0].as_path().file_name().and_then(|name| name.to_str()),
            Some("tdl-alpha")
        );
    }

    #[tokio::test]
    async fn remove_dry_run_still_preflights_missing_entries() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ext_root = tmp.path().join("extensions");
        let output = OutputConfig {
            json: false,
            jsonl: false,
            no_color: true,
            stdout_is_tty: false,
            stderr_is_tty: false,
            term_dumb: true,
        };
        let err = run_remove(
            tmp.path().to_path_buf(),
            ext_root,
            &["missing".to_string()],
            true,
            &output,
        )
        .await
        .expect_err("dry-run must reject missing entries");
        assert!(err.to_string().contains("not found"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn remove_uses_retained_root_after_extensions_directory_is_swapped() {
        use std::os::unix::fs::symlink;

        let data = tempfile::tempdir().expect("data");
        let outside = tempfile::tempdir().expect("outside");
        let ext_root = data.path().join("extensions");
        fs::create_dir_all(ext_root.join("tdl-alpha")).expect("create alpha");
        fs::write(ext_root.join("tdl-alpha/file"), b"old").expect("write old");
        fs::create_dir_all(outside.path().join("tdl-alpha")).expect("create outside");
        fs::write(outside.path().join("tdl-alpha/keep"), b"keep").expect("write keep");
        let dirs =
            collect_legacy_extension_removals(data.path(), &ext_root, &["alpha".to_string()])
                .expect("preflight");

        let original_root = data.path().join("extensions-old");
        fs::rename(&ext_root, &original_root).expect("rename root");
        symlink(outside.path(), &ext_root).expect("swap root");
        for dir in dirs {
            dir.remove_dir_tree_checked().expect("remove retained tree");
        }
        assert!(!original_root.join("tdl-alpha").exists());
        assert_eq!(
            fs::read(outside.path().join("tdl-alpha/keep")).expect("read keep"),
            b"keep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_extensions_root_without_touching_external_target() {
        use std::os::unix::fs::symlink;

        let data = tempfile::tempdir().expect("data");
        let outside = tempfile::tempdir().expect("outside");
        let victim = outside.path().join("victim");
        fs::create_dir_all(&victim).expect("create victim");
        fs::write(victim.join("keep.txt"), b"important").expect("write keep");

        let ext_root = data.path().join("extensions");
        symlink(outside.path(), &ext_root).expect("symlink extensions");

        let list_err = list_legacy_extension_dirs(data.path(), &ext_root)
            .expect_err("symlinked extensions root must fail list");
        assert!(list_err.to_string().contains("symlinked"), "{list_err}");

        let rm_err = collect_legacy_extension_dirs(data.path(), &ext_root, "victim")
            .expect_err("symlinked extensions root must fail remove");
        assert!(rm_err.to_string().contains("symlinked"), "{rm_err}");
        assert!(
            victim.join("keep.txt").exists(),
            "external target must remain untouched"
        );
    }
}
