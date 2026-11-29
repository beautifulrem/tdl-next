use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use tdl_core::{AppConfig, validate_path_segment};

use crate::cli::{ExtensionArgs, ExtensionCommands};
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_stderr_line, write_stdout_json_pretty, write_stdout_jsonl_item,
    write_stdout_line,
};

const DEPRECATION_NOTICE: &str = "Legacy Go `tdl` binary extensions are deprecated and unsigned binary execution is blocked in TDL Next for security (eliminating /tmp raw-session leaks and arbitrary code execution). Use native `tdln` commands (`--json`, `--jsonl`, `chat export`, `dl`, `up`, `forward`) or see `docs/migration.md`.";

pub fn run(
    args: ExtensionArgs,
    app: &AppConfig,
    output: OutputConfig,
) -> Result<CliExit, CliError> {
    let ext_root = app.data_dir.join("extensions");

    match args.command {
        ExtensionCommands::List => {
            let mut found = Vec::new();
            if ext_root.is_dir() {
                let entries = fs::read_dir(&ext_root)?;
                for entry in entries {
                    let entry = entry?;
                    let meta = fs::symlink_metadata(entry.path())?;
                    if meta.file_type().is_symlink() {
                        continue;
                    }
                    if let Some(name) = entry.file_name().to_str() {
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
                if output.json {
                    write_stdout_json_pretty(&payload)?;
                } else {
                    write_stdout_jsonl_item(&payload)?;
                }
            } else {
                write_stdout_line(DEPRECATION_NOTICE)?;
                if found.is_empty() {
                    write_stdout_line("No legacy extensions found.")?;
                } else {
                    write_stdout_line(
                        "Legacy extension directories (read-only; execution disabled):",
                    )?;
                    for name in found {
                        write_stdout_line(&format!("  - {name}"))?;
                    }
                }
            }
            Ok(CliExit::Ok)
        }
        ExtensionCommands::Install(inst) => {
            for target in &inst.targets {
                validate_extension_target_no_traversal(target)?;
            }
            if output.json || output.jsonl {
                let payload = serde_json::json!({
                    "action": "install",
                    "targets": inst.targets,
                    "dry_run": args.dry_run,
                    "deprecated": true,
                    "execution_blocked": true,
                    "blocked": true,
                    "guidance": DEPRECATION_NOTICE,
                });
                write_extension_json(output, &payload)?;
                return Ok(if args.dry_run {
                    CliExit::Ok
                } else {
                    CliExit::General
                });
            }
            if args.dry_run {
                write_stdout_line(&format!(
                    "[dry-run] Extension install is blocked/deprecated in TDL Next ({}). No files modified. {DEPRECATION_NOTICE}",
                    inst.targets.join(", ")
                ))?;
                return Ok(CliExit::Ok);
            }
            write_stderr_line(&format!(
                "blocked: unsigned extension install for '{}' is disabled in TDL Next. {DEPRECATION_NOTICE}",
                inst.targets.join(", ")
            ))?;
            Ok(CliExit::General)
        }
        ExtensionCommands::Upgrade(upg) => {
            for name in &upg.names {
                validate_extension_name_segment(name)?;
            }
            if output.json || output.jsonl {
                let payload = serde_json::json!({
                    "action": "upgrade",
                    "names": upg.names,
                    "dry_run": args.dry_run,
                    "deprecated": true,
                    "execution_blocked": true,
                    "blocked": true,
                    "guidance": DEPRECATION_NOTICE,
                });
                write_extension_json(output, &payload)?;
                return Ok(if args.dry_run {
                    CliExit::Ok
                } else {
                    CliExit::General
                });
            }
            if args.dry_run {
                write_stdout_line(&format!(
                    "[dry-run] Extension upgrade is blocked/deprecated in TDL Next. No files modified. {DEPRECATION_NOTICE}"
                ))?;
                return Ok(CliExit::Ok);
            }
            write_stderr_line(&format!(
                "blocked: unsigned extension upgrade is disabled in TDL Next. {DEPRECATION_NOTICE}"
            ))?;
            Ok(CliExit::General)
        }
        ExtensionCommands::Remove(rem) => {
            for name in &rem.names {
                validate_extension_name_segment(name)?;
            }
            if !args.dry_run {
                for name in &rem.names {
                    remove_legacy_extension_dir(&ext_root, name)?;
                }
            }
            if output.json || output.jsonl {
                let payload = serde_json::json!({
                    "action": "remove",
                    "names": rem.names,
                    "dry_run": args.dry_run,
                    "removed": !args.dry_run,
                    "deprecated": true,
                    "guidance": DEPRECATION_NOTICE,
                });
                write_extension_json(output, &payload)?;
                return Ok(CliExit::Ok);
            }
            if args.dry_run {
                write_stdout_line(&format!(
                    "[dry-run] Would remove legacy extension(s): {}. {DEPRECATION_NOTICE}",
                    rem.names.join(", ")
                ))?;
                return Ok(CliExit::Ok);
            }
            write_stdout_line(&format!(
                "Removed legacy extension(s): {}. {DEPRECATION_NOTICE}",
                rem.names.join(", ")
            ))?;
            Ok(CliExit::Ok)
        }
    }
}

fn write_extension_json(output: OutputConfig, payload: &serde_json::Value) -> Result<(), CliError> {
    if output.json {
        write_stdout_json_pretty(payload)
    } else {
        write_stdout_jsonl_item(payload)
    }
}

pub fn handle_external_subcommand(ext_args: &[OsString], app: &AppConfig) -> CliError {
    let cmd_name = ext_args
        .first()
        .and_then(|s| s.to_str())
        .unwrap_or("<unknown>");
    let ext_root = app.data_dir.join("extensions");
    let has_legacy_dir = !cmd_name.contains(['/', '\\'])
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
    let mut removed = false;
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
                fs::remove_dir_all(&dir)?;
                removed = true;
            }
        }
    }
    if !removed {
        return Err(CliError::Usage(format!(
            "legacy extension '{name}' not found under '{}'",
            ext_root.display()
        )));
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
