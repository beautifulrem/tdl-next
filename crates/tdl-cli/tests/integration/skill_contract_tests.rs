use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use clap::{CommandFactory, Parser};
use tdl_cli::cli::{Cli, Commands};

use crate::common::tdln_with_data;

const ALLOWED_FRONTMATTER_KEYS: &[&str] = &[
    "name",
    "description",
    "license",
    "compatibility",
    "metadata",
    "allowed-tools",
];

const NON_FLAG_TDLN_ENVS: &[&str] = &[
    "TDLN_DATA_DIR",
    "TDLN_API_ID",
    "TDLN_API_HASH",
    "TDLN_PROXY_CA",
    "TDLN_PROXY_CA_PEM",
    "TDLN_NO_SYSTEM_PROXY",
    "TDLN_DISABLE_KEYRING",
    "TDLN_VAULT_PASSPHRASE",
    "TDLN_UPDATE_BASE_URL",
    "TDLN_NO_UPDATE_CHECK",
    "TDLN_READ_ONLY",
    "TDLN_ALLOWED_CHATS",
    "TDLN_ALLOWED_DIRS",
    "TDLN_INSTALL_CHANNEL",
    "TDLN_BINARY_PATH",
];

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn skill_path() -> PathBuf {
    repo_root().join("skills/tdl-next/SKILL.md")
}

/// The guide that `tdln skill` prints. `SKILL.md` only sends the agent there.
fn guide() -> String {
    std::fs::read_to_string(repo_root().join("skills/tdl-next/references/guide.md"))
        .expect("read guide.md")
}

fn strip_matching_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn parse_frontmatter(raw: &str) -> (BTreeMap<String, String>, &str) {
    let rest = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
        .expect("SKILL.md must start with YAML frontmatter delimiter '---'");

    let mut fm_end = None;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" {
            fm_end = Some((offset, offset + line.len()));
            break;
        }
        offset += line.len();
    }
    let (end_yaml, body_start) = fm_end.expect("SKILL.md must close YAML frontmatter with '---'");

    let yaml_block = &rest[..end_yaml];
    let body = &rest[body_start..];
    let mut map = BTreeMap::new();
    let mut current_key: Option<String> = None;

    for raw_line in yaml_block.lines() {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            let parent = current_key
                .as_deref()
                .unwrap_or_else(|| panic!("unexpected indented frontmatter line: {line:?}"));
            assert!(
                parent == "metadata"
                    || matches!(map.get(parent).map(String::as_str), Some(">" | "|")),
                "unsupported indented YAML under frontmatter key '{parent}': {line:?}"
            );
            continue;
        }
        let (key, raw_value) = trimmed
            .split_once(':')
            .unwrap_or_else(|| panic!("expected 'key: value' frontmatter line, got: {line:?}"));
        let key = key.trim().to_string();
        let raw_trimmed = raw_value.trim();
        let is_quoted = raw_trimmed.len() >= 2
            && ((raw_trimmed.starts_with('"') && raw_trimmed.ends_with('"'))
                || (raw_trimmed.starts_with('\'') && raw_trimmed.ends_with('\'')));
        if !is_quoted {
            assert!(
                !raw_trimmed.contains(": ") && !raw_trimmed.ends_with(':'),
                "unquoted YAML scalar for '{key}' contains ': ' or trailing ':' which breaks strict YAML parsers: {line:?}"
            );
            assert!(
                !raw_trimmed.contains(" #"),
                "unquoted YAML scalar for '{key}' contains ' #' which starts a YAML comment: {line:?}"
            );
        }
        let value = strip_matching_quotes(raw_trimmed).to_string();
        assert!(
            map.insert(key.clone(), value).is_none(),
            "duplicate frontmatter key '{key}'"
        );
        current_key = Some(key);
    }
    (map, body)
}

fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_shell_fence_lang(lang: &str) -> bool {
    matches!(lang, "" | "sh" | "bash" | "zsh" | "shell" | "console")
}

/// Splits a shell line into command segments separated by unquoted `&&`, `||`, `|`, or `;`,
/// stopping at unquoted `#` comments or output redirections (`>`).
fn split_shell_segments(line: &str) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut skip_redirect_target = false;
    let mut chars = line.chars().peekable();

    let flush_token =
        |tokens: &mut Vec<String>, current: &mut String, in_token: &mut bool, skip: &mut bool| {
            if *in_token {
                let tok = std::mem::take(current);
                *in_token = false;
                if *skip {
                    *skip = false;
                } else {
                    tokens.push(tok);
                }
            }
        };

    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else if q == '"' && ch == '\\' {
                if let Some(escaped) = chars.next() {
                    current.push(escaped);
                }
            } else {
                current.push(ch);
            }
            continue;
        }

        match ch {
            '\'' | '"' => {
                quote = Some(ch);
                in_token = true;
            }
            '#' if !in_token => break,
            '>' => {
                flush_token(
                    &mut tokens,
                    &mut current,
                    &mut in_token,
                    &mut skip_redirect_target,
                );
                if chars.peek() == Some(&'>') {
                    chars.next();
                }
                skip_redirect_target = true;
            }
            '|' | ';' => {
                flush_token(
                    &mut tokens,
                    &mut current,
                    &mut in_token,
                    &mut skip_redirect_target,
                );
                if ch == '|' && chars.peek() == Some(&'|') {
                    chars.next();
                }
                if !tokens.is_empty() {
                    segments.push(std::mem::take(&mut tokens));
                }
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                flush_token(
                    &mut tokens,
                    &mut current,
                    &mut in_token,
                    &mut skip_redirect_target,
                );
                if !tokens.is_empty() {
                    segments.push(std::mem::take(&mut tokens));
                }
            }
            c if c.is_ascii_whitespace() => {
                flush_token(
                    &mut tokens,
                    &mut current,
                    &mut in_token,
                    &mut skip_redirect_target,
                );
            }
            c => {
                current.push(c);
                in_token = true;
            }
        }
    }

    assert!(quote.is_none(), "unclosed quote in skill command: {line:?}");
    flush_token(
        &mut tokens,
        &mut current,
        &mut in_token,
        &mut skip_redirect_target,
    );
    if !tokens.is_empty() {
        segments.push(tokens);
    }
    segments
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn extract_tdln_commands(body: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut in_shell_fence = false;
    let mut in_any_fence = false;
    let mut logical_line = String::new();

    let process_line = |line: &str, commands: &mut Vec<Vec<String>>| {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return;
        }
        for segment in split_shell_segments(trimmed) {
            let first_cmd = segment.iter().position(|tok| !is_env_assignment(tok));
            let Some(idx) = first_cmd else {
                continue;
            };
            if segment[idx] == "tdln" {
                commands.push(segment[idx..].to_vec());
            }
        }
    };

    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if in_any_fence {
                if in_shell_fence && !logical_line.is_empty() {
                    process_line(&logical_line, &mut commands);
                    logical_line.clear();
                }
                in_any_fence = false;
                in_shell_fence = false;
            } else {
                let lang = rest.split_whitespace().next().unwrap_or("");
                in_any_fence = true;
                in_shell_fence = is_shell_fence_lang(lang);
            }
            continue;
        }
        if !in_shell_fence {
            continue;
        }
        if let Some(continued) = trimmed.strip_suffix('\\') {
            logical_line.push_str(continued);
            logical_line.push(' ');
            continue;
        }
        logical_line.push_str(trimmed);
        process_line(&logical_line, &mut commands);
        logical_line.clear();
    }

    commands
}

/// Extracts Markdown inline link targets (`[label](target)`) outside fenced code blocks.
fn extract_markdown_link_targets(body: &str) -> Vec<String> {
    let mut targets = Vec::new();
    let mut in_fence = false;
    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let mut rest = raw_line;
        while let Some(pos) = rest.find("](") {
            let after = &rest[pos + 2..];
            if let Some(end) = after.find(')') {
                let target = after[..end].trim();
                if !target.is_empty() {
                    targets.push(target.to_string());
                }
                rest = &after[end + 1..];
            } else {
                break;
            }
        }
    }
    targets
}

fn collect_cli_tdln_envs(cmd: &clap::Command, out: &mut BTreeSet<String>) {
    for arg in cmd.get_arguments() {
        if let Some(env_name) = arg.get_env().and_then(|e| e.to_str())
            && env_name.starts_with("TDLN_")
        {
            out.insert(env_name.to_string());
        }
    }
    for sub in cmd.get_subcommands() {
        collect_cli_tdln_envs(sub, out);
    }
}

fn extract_tdln_env_mentions(text: &str) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i + 5 <= bytes.len() {
        if &bytes[i..i + 5] == b"TDLN_" {
            let mut end = i + 5;
            while end < bytes.len()
                && (bytes[end].is_ascii_uppercase()
                    || bytes[end].is_ascii_digit()
                    || bytes[end] == b'_')
            {
                end += 1;
            }
            if end > i + 5 {
                found.insert(text[i..end].to_string());
            }
            i = end;
        } else {
            i += 1;
        }
    }
    found
}

#[test]
fn agent_skill_conforms_to_open_spec_and_hygiene_rules() {
    let path = skill_path();
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    assert!(
        raw.lines().count() < 500,
        "SKILL.md should stay under 500 lines for progressive disclosure"
    );

    let (fm, body) = parse_frontmatter(&raw);
    for key in fm.keys() {
        assert!(
            ALLOWED_FRONTMATTER_KEYS.contains(&key.as_str()),
            "unsupported Agent Skills frontmatter key '{key}'"
        );
    }

    let name = fm.get("name").expect("frontmatter must include 'name'");
    assert!(
        is_valid_skill_name(name),
        "invalid skill name '{name}' (must be 1..=64 lowercase ASCII alnum/single-hyphen)"
    );
    assert!(
        !name.contains("anthropic") && !name.contains("claude"),
        "skill name must not contain reserved words: '{name}'"
    );

    let parent_dir = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .expect("skill parent dir");
    assert_eq!(
        name, parent_dir,
        "frontmatter name '{name}' must match parent directory '{parent_dir}'"
    );

    let description = fm
        .get("description")
        .expect("frontmatter must include 'description'");
    assert!(
        !description.is_empty() && description.chars().count() <= 600,
        "description should stay concise (1..=600 chars, well within the 1024-char spec cap) to avoid client truncation, got {}",
        description.chars().count()
    );
    assert!(
        !description.contains('<') && !description.contains('>'),
        "description must not contain XML tags"
    );

    if let Some(compat) = fm.get("compatibility") {
        assert!(
            !compat.is_empty() && compat.chars().count() <= 500,
            "compatibility length must be 1..=500 chars"
        );
    }

    let guide = guide();
    for target in [body, &guide]
        .into_iter()
        .flat_map(extract_markdown_link_targets)
    {
        assert!(
            target.starts_with("https://")
                || target.starts_with("http://")
                || target.starts_with('#'),
            "SKILL.md link '{target}' must be absolute (or anchor) so it never breaks when installed standalone"
        );
    }

    let root = repo_root();
    for (doc_rel, expected_link) in [
        ("README.md", "skills/tdl-next/SKILL.md"),
        ("README_zh.md", "skills/tdl-next/SKILL.md"),
        ("docs/README.md", "../skills/tdl-next/SKILL.md"),
        ("docs/zh/README.md", "../../skills/tdl-next/SKILL.md"),
    ] {
        let doc_text = std::fs::read_to_string(root.join(doc_rel))
            .unwrap_or_else(|e| panic!("failed to read {doc_rel}: {e}"));
        assert!(
            doc_text.contains(expected_link),
            "{doc_rel} must link to {expected_link}"
        );
        assert!(
            !doc_text.contains("agent-skill/SKILL.md"),
            "{doc_rel} still references legacy docs/agent-skill/SKILL.md"
        );
    }

    for install_doc in [
        "docs/installation.md",
        "docs/zh/installation.md",
        "npm/tdl-next/README.md",
    ] {
        let doc_text = std::fs::read_to_string(root.join(install_doc))
            .unwrap_or_else(|e| panic!("failed to read {install_doc}: {e}"));
        assert!(
            doc_text.contains("npx skills add beautifulrem/tdl-next"),
            "{install_doc} must document 'npx skills add beautifulrem/tdl-next'"
        );
    }
}

#[test]
fn agent_skill_tdln_examples_parse_against_real_cli() {
    let raw = std::fs::read_to_string(skill_path()).expect("read SKILL.md");
    let (_, body) = parse_frontmatter(&raw);
    let commands = extract_tdln_commands(&format!("{body}\n{}", guide()));
    assert!(
        commands.len() >= 15,
        "expected at least 15 tdln examples in SKILL.md, found {}",
        commands.len()
    );

    for argv in commands {
        assert!(
            !argv
                .iter()
                .any(|a| a == "--passphrase" || a.starts_with("--passphrase=")),
            "SKILL.md example must not pass --passphrase on the command line: {argv:?}"
        );

        if argv == ["tdln", "--version"] || argv == ["tdln", "-V"] {
            let err = Cli::try_parse_from(&argv).expect_err("version flag returns DisplayVersion");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::DisplayVersion,
                "{argv:?}"
            );
            continue;
        }
        if argv.iter().any(|a| a == "--serve") && !cfg!(feature = "serve") {
            continue;
        }
        if argv.get(1).map(String::as_str) == Some("tui") && !cfg!(feature = "tui") {
            continue;
        }

        let parsed = Cli::try_parse_from(&argv)
            .unwrap_or_else(|e| panic!("SKILL.md command failed to parse: {argv:?}\n{e}"));
        assert!(
            !matches!(parsed.command, Commands::External(_)),
            "SKILL.md command fell through to external subcommand: {argv:?}"
        );
    }
}

#[test]
fn agent_skill_env_vars_and_doctor_json_fields_match_real_cli() {
    let raw = std::fs::read_to_string(skill_path()).expect("read SKILL.md") + &guide();
    let mentioned = extract_tdln_env_mentions(&raw);
    assert!(
        mentioned.len() >= 5,
        "expected SKILL.md to reference concrete TDLN_* env vars, found {mentioned:?}"
    );

    let mut known: BTreeSet<String> = NON_FLAG_TDLN_ENVS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    collect_cli_tdln_envs(&Cli::command(), &mut known);

    for env_name in mentioned {
        assert!(
            known.contains(&env_name),
            "SKILL.md mentions unknown environment variable '{env_name}'; known: {known:?}"
        );
    }

    // Verify the exact doctor JSON keys referenced in SKILL.md actually exist in serialized output.
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = tdln_with_data(tmp.path(), tmp.path())
        .args(["doctor", "--json"])
        .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        .env("TDLN_DISABLE_KEYRING", "1")
        .output()
        .expect("run tdln doctor --json");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor json");
    assert!(
        report
            .get("healthy")
            .is_some_and(serde_json::Value::is_boolean)
    );
    assert!(
        report["secrets"]
            .get("active_backend")
            .is_some_and(serde_json::Value::is_string)
    );
    assert!(
        report["secrets"]
            .get("keyring_probe_ok")
            .is_some_and(serde_json::Value::is_boolean)
    );
    assert!(
        report
            .get("network_probe")
            .is_some_and(serde_json::Value::is_object)
    );
    assert!(raw.contains(".secrets.active_backend"));
    assert!(raw.contains(".secrets.keyring_probe_ok"));
    assert!(raw.contains(".network_probe"));
}

#[test]
fn skill_command_prints_the_guide_without_a_data_directory() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data = tmp.path().join("never-created");
    let out = tdln_with_data(tmp.path(), &data)
        .arg("skill")
        .output()
        .expect("run tdln skill");
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(out.stderr.is_empty(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout).expect("utf8"), guide());
    assert!(!data.exists());
}

#[test]
fn claude_code_plugin_installs_the_skill_of_this_repository() {
    let read = |name: &str| -> serde_json::Value {
        let path = repo_root().join(".claude-plugin").join(name);
        serde_json::from_str(&std::fs::read_to_string(path).expect("read manifest")).expect("JSON")
    };
    let plugin = read("plugin.json");
    let entry = &read("marketplace.json")["plugins"][0];
    // Claude Code looks for `skills/` in the folder that `source` names.
    assert_eq!(entry["source"], "./");
    assert_eq!(entry["name"], plugin["name"]);
    assert!(skill_path().is_file());
    // A version would keep users on the skill of that release until the field changes.
    assert!(plugin.get("version").is_none());
}
