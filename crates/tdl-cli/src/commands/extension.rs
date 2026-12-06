use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use tdl_core::{AppConfig, validate_path_segment};

use crate::cli::{ExtensionArgs, ExtensionCommands};
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stderr_line, write_stdout_line};

const DEPRECATION_NOTICE: &str = "Legacy Go `tdl` binary extensions are deprecated and unsigned binary execution is blocked in TDL Next for security (eliminating /tmp raw-session leaks and arbitrary code execution). Use native `tdln` commands (`--json`, `--jsonl`, `chat export`, `dl`, `up`, `forward`) or see `docs/migration.md`.";

pub fn run(
    args: ExtensionArgs,
    app: &AppConfig,
    output: OutputConfig,
) -> Result<CliExit, CliError> {
    let ext_root = app.data_dir.join("extensions");

    match args.command {
        ExtensionCommands::List => run_list(&ext_root, &output),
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
        ExtensionCommands::Remove(rem) => run_remove(&ext_root, &rem.names, args.dry_run, &output),
    }
}

fn run_list(ext_root: &Path, output: &OutputConfig) -> Result<CliExit, CliError> {
    let mut found = Vec::new();
    if ext_root.is_dir() {
        for entry in fs::read_dir(ext_root)? {
            let entry = entry?;
            let meta = fs::symlink_metadata(entry.path())?;
            if !meta.file_type().is_symlink()
                && let Some(name) = entry.file_name().to_str()
            {
                found.push(name.to_string());
            }
        }
    }
    found.sort();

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

fn run_remove(
    ext_root: &Path,
    names: &[String],
    dry_run: bool,
    output: &OutputConfig,
) -> Result<CliExit, CliError> {
    for name in names {
        validate_extension_name_segment(name)?;
    }
    if !dry_run {
        for name in names {
            remove_legacy_extension_dir(ext_root, name)?;
        }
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

pub fn handle_external_subcommand(ext_args: &[OsString], app: &AppConfig) -> CliError {
    let cmd_name = ext_args
        .first()
        .and_then(|s| s.to_str())
        .unwrap_or("<unknown>");
    let ext_root = app.data_dir.join("extensions");
    let has_legacy_dir = !cmd_name.contains(['/', '\\'])
        && cmd_name != "."
        && !cmd_name.contains("..")
        && (ext_root.join(format!("tdln-{cmd_name}")).exists()
            || ext_root.join(format!("tdl-{cmd_name}")).exists()
            || ext_root.join(cmd_name).exists());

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

fn remove_legacy_extension_dir(ext_root: &Path, name: &str) -> Result<(), CliError> {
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
                ensure_direct_child_of(ext_root, &dir)?;
                dirs_to_remove.push(dir);
            }
        }
    }
    if dirs_to_remove.is_empty() {
        return Err(CliError::Usage(format!(
            "legacy extension '{name}' not found under '{}'",
            ext_root.display()
        )));
    }
    for dir in dirs_to_remove {
        fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

fn ensure_direct_child_of(root: &Path, child: &Path) -> Result<(), CliError> {
    let canon_root = fs::canonicalize(root)?;
    let canon_child: PathBuf = fs::canonicalize(child)?;
    if canon_child.parent() != Some(canon_root.as_path()) {
        return Err(CliError::Usage(format!(
            "refusing to remove path outside extensions directory: '{}'",
            child.display()
        )));
    }
    Ok(())
}
