use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::process::Output;

use clap::Parser;
use serde_json::Value;
use tdl_cli::cli::Cli;

use crate::common::tdln_with_data;

/// Runs `tdln` fully isolated: HOME and `TDLN_DATA_DIR` inside `tmp`, an unreachable
/// MTProto endpoint, and no system proxy so nothing can escape to the network.
fn run_isolated(tmp: &tempfile::TempDir, data_dir: &Path, args: &[&str]) -> Output {
    tdln_with_data(tmp.path(), data_dir)
        .args(args)
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
        .output()
        .expect("run tdln")
}

/// Parses the last stderr line as the structured error record `--json-errors` promises.
fn last_error_record(stderr: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stderr);
    let last = text
        .lines()
        .last()
        .unwrap_or_else(|| panic!("empty stderr"));
    serde_json::from_str(last)
        .unwrap_or_else(|e| panic!("last stderr line is not JSON: {last} ({e})"))
}

#[test]
fn capabilities_describes_the_real_cli_without_connecting_or_creating_state() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("missing-data-dir");

    let mut cmd = tdln_with_data(tmp.path(), &data_dir);
    let out = cmd
        .args(["capabilities", "--json"])
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
        .env("TDLN_PROXY", "socks5://user:sentinel@localhost:1234")
        .env("TDLN_BACKUP_PASSPHRASE", "sentinel")
        .env("TDLN_DOWNLOAD_DIR", "sentinel")
        .output()
        .expect("run capabilities");
    assert_eq!(
        out.status.code(),
        Some(0),
        "capabilities failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !data_dir.exists(),
        "capabilities must not create the data dir"
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    assert!(
        !stdout.contains("sentinel"),
        "schema must not leak env values: {stdout}"
    );
    let doc: Value = serde_json::from_str(&stdout).expect("capabilities JSON");
    assert_eq!(doc["schema_version"], 1);
    assert_eq!(doc["cli"]["name"], "tdln");
    assert!(
        doc["exit_codes"]
            .as_array()
            .expect("exits")
            .iter()
            .any(|e| e["exit_code"] == 130 && e["category"] == "signal")
    );
    assert_eq!(doc["output_modes"]["progress"], "--progress-jsonl");

    let subs = doc["cli"]["subcommands"]
        .as_array()
        .expect("subcommands array");
    let find_sub = |name: &str| -> &Value {
        subs.iter()
            .find(|s| s["name"] == name)
            .unwrap_or_else(|| panic!("missing subcommand {name}"))
    };
    let download = find_sub("download");
    assert!(
        download["aliases"]
            .as_array()
            .expect("aliases")
            .contains(&Value::from("dl")),
        "download must list the dl alias"
    );
    assert_eq!(
        download["side_effects"],
        serde_json::json!(["download", "write_file"])
    );
    assert_eq!(
        download["effects_by_flag"].get("serve").is_some(),
        cfg!(feature = "serve")
    );
    let dargs = download["args"].as_array().expect("download args");
    assert_eq!(
        dargs.iter().find(|a| a["long"] == "dir").expect("dir")["defaults"][0],
        "downloads",
        "--dir must expose the declared default, not TDLN_DOWNLOAD_DIR"
    );
    assert_eq!(find_sub("login")["interaction"], "may_prompt");
    let url = dargs
        .iter()
        .find(|a| a["long"] == "url")
        .expect("--url arg");
    assert_eq!(url["short"], "u");
    assert_eq!(url["repeatable"], true);
    let cont = dargs
        .iter()
        .find(|a| a["long"] == "continue")
        .expect("--continue arg");
    assert!(
        cont["conflicts"]
            .as_array()
            .expect("conflicts")
            .contains(&Value::from("restart")),
        "--continue must conflict with --restart"
    );
    assert_eq!(
        dargs.iter().any(|a| a["long"] == "serve"),
        cfg!(feature = "serve"),
        "--serve presence must match the serve feature"
    );
    assert_eq!(
        subs.iter().any(|s| s["name"] == "tui"),
        cfg!(feature = "tui"),
        "tui subcommand presence must match the tui feature"
    );
    let chat = find_sub("chat");
    assert!(
        chat["subcommands"]
            .as_array()
            .expect("chat subcommands")
            .iter()
            .any(|s| s["name"] == "export"),
        "chat must nest the export subcommand"
    );

    // `schema` is an alias and --jsonl prints the same document on one line.
    let line = run_isolated(&tmp, &data_dir, &["schema", "--jsonl"]);
    assert_eq!(line.status.code(), Some(0));
    let stdout_l = String::from_utf8(line.stdout).expect("utf8 schema stdout");
    assert_eq!(
        stdout_l.lines().count(),
        1,
        "schema --jsonl must be one line"
    );
    let doc_l: Value = serde_json::from_str(stdout_l.trim()).expect("schema JSONL");
    assert_eq!(doc_l, doc);
}

#[test]
fn json_errors_wrap_process_level_failures_without_leaking_argv() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("missing-data-dir");

    for (args, want_exit, want_code) in [
        (
            vec!["--json-errors", "up", "--not-a-flag=sentinel"],
            2,
            "usage",
        ),
        (vec!["dl", "--jsonl", "--json-errors"], 2, "usage"),
        (vec!["nonexistent_cmd", "--json-errors"], 2, "usage"),
        (vec!["--json-errors", "nonexistent_cmd"], 2, "usage"),
        (
            vec![
                "--json-errors",
                "dl",
                "-u",
                "https://t.me/c/2001/11",
                "--json",
            ],
            3,
            "auth",
        ),
    ] {
        let out = run_isolated(&tmp, &data_dir, &args);
        assert_eq!(
            out.status.code(),
            Some(want_exit),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("sentinel"),
            "argv must not leak into the error record: {stderr}"
        );
        let record = last_error_record(&out.stderr);
        assert_eq!(record["type"], "error", "args={args:?}");
        assert_eq!(record["schema_version"], 1, "args={args:?}");
        assert_eq!(record["exit_code"], want_exit, "args={args:?}");
        assert_eq!(record["code"], want_code, "args={args:?}");
        assert_eq!(record["retryable"], false, "args={args:?}");
        assert!(record.get("retry_after").is_none(), "args={args:?}");
        assert!(
            record["message"].as_str().is_some_and(|m| !m.is_empty()),
            "message must be nonempty: {record}"
        );
    }

    // Usage failure must not write anything to stdout.
    let out = run_isolated(&tmp, &data_dir, &["dl", "--jsonl", "--json-errors"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(
        out.stdout.is_empty(),
        "stdout must stay empty on usage failure: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    // --help keeps its normal DisplayHelp behavior under --json-errors.
    let help = run_isolated(&tmp, &data_dir, &["--json-errors", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(
        !help.stdout.is_empty(),
        "--help must still print help text to stdout"
    );

    // Flags after a literal `--` never opt in to structured errors.
    let plain = run_isolated(&tmp, &data_dir, &["version", "--", "--json-errors"]);
    assert_eq!(plain.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&plain.stderr).contains("error:"));

    let plain = run_isolated(&tmp, &data_dir, &["nonexistent_cmd", "--", "--json-errors"]);
    assert_eq!(plain.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&plain.stderr).contains("error:"));
}

#[test]
fn json_usage_errors_hint_at_the_fix_without_repeating_input() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("missing-data-dir");

    for (args, want_hint) in [
        (
            &["dl", "--mim", "sentinel"][..],
            Some("unknown argument; a similar one is --mime"),
        ),
        (
            &["chat", "lss", "sentinel"],
            Some("unknown command; a similar one is ls"),
        ),
        (&["chat"], Some("add a subcommand: ls, export, users, help")),
        (&["up"], Some("add the required --path <PATH>")),
        (
            &["dl", "-u", "sentinel", "-i", "sentinel", "-e", "sentinel"],
            Some("--include <EXT> cannot be used with --exclude <EXT>"),
        ),
        (
            &["dl", "--json", "--json"],
            Some("--json cannot be used here, or only once"),
        ),
        (
            &["login", "-T", "sentinel"],
            Some("the value of --type <TYPE> must be one of: desktop, code, qr"),
        ),
        (&["dl", "-u"], Some("--url <URL> needs a value")),
        (
            &["dl", "--limit", "sentinel"],
            Some("the value of --limit <N> is not valid"),
        ),
        (
            &["dl", "--skip-same=sentinel"],
            Some("--skip-same has the wrong number of values"),
        ),
        // Nothing that `tdln` defines is close to this, so there is nothing safe to say.
        (&["up", "--sentinel=sentinel"], None),
    ] {
        let out = run_isolated(&tmp, &data_dir, &[args, &["--json-errors"]].concat());
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!stderr.contains("sentinel"), "args={args:?}: {stderr}");
        let record = last_error_record(&out.stderr);
        assert_eq!(record.get("hint").and_then(Value::as_str), want_hint);
        assert_eq!(record["code"], "usage", "args={args:?}");
    }
}

#[test]
fn piped_prompt_keeps_final_error_on_its_own_line() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("data");
    let dst = tmp.path().join("backup.tar");
    let mut child = tdln_with_data(tmp.path(), &data_dir)
        .args([
            "backup",
            "--encrypt",
            "--json-errors",
            "--json",
            "-d",
            dst.to_str().expect("utf8 tmp"),
        ])
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        .env_remove("TDLN_BACKUP_PASSPHRASE")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn tdln");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"\n")
        .expect("write newline");
    let out = child.wait_with_output().expect("wait");
    assert_eq!(out.status.code(), Some(2));
    let record = last_error_record(&out.stderr);
    assert_eq!(record["type"], "error");
    assert_eq!(record["code"], "usage");
}

#[test]
fn doctor_strict_unhealthy_still_prints_report_then_a_json_error() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("missing-data-dir");
    let out = run_isolated(
        &tmp,
        &data_dir,
        &["doctor", "--strict", "--json", "--json-errors"],
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !out.stdout.is_empty(),
        "the doctor report must still reach stdout"
    );
    let report: Value = serde_json::from_slice(&out.stdout).expect("doctor --json report parses");
    assert_eq!(report["healthy"], false);
    let record = last_error_record(&out.stderr);
    assert_eq!(record["code"], "unhealthy");
    assert_eq!(record["exit_code"], 1);
    assert_eq!(record["retryable"], false);
    assert!(record.get("retry_after").is_none());
}

#[test]
fn scoped_capabilities_resolve_paths_and_aliases_without_siblings() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("missing");
    let schema = |path: &[&str]| {
        let out = run_isolated(&tmp, &dir, &[&["schema", "--jsonl"][..], path].concat());
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<Value>(&out.stdout).expect("schema JSON")
    };
    let up = schema(&["up"]);
    assert_eq!(up, schema(&["upload"]));
    assert_eq!(up["cli"]["name"], "upload");
    assert_eq!(up["cli"]["subcommands"], serde_json::json!([]));
    let has = |doc: &Value, name: &str| {
        doc["cli"]["args"]
            .as_array()
            .expect("args")
            .iter()
            .any(|a| a["long"] == name)
    };
    assert!(has(&up, "path") && has(&up, "json-errors") && !has(&up, "url"));
    assert_eq!(
        up["cli"]["side_effects"],
        serde_json::json!(["upload", "send", "delete"])
    );
    assert_eq!(
        up["cli"]["effects_by_flag"]["rm"],
        serde_json::json!(["upload", "send", "delete"])
    );
    assert_eq!(
        up["cli"]["effects_by_flag"]["dry-run"],
        serde_json::json!(["read_only"])
    );
    assert_eq!(
        schema(&["ext", "remove"])["cli"]["side_effects"],
        serde_json::json!(["delete"])
    );
    #[cfg(feature = "mcp")]
    {
        let mcp = schema(&["mcp"]);
        assert_eq!(
            mcp["cli"]["effects_by_flag"]["allow-send"],
            serde_json::json!(["download", "write_file", "upload", "send", "delete"])
        );
        let mcp_args = mcp["cli"]["args"].as_array().expect("mcp args");
        assert!(
            mcp_args.iter().all(|a| a["global"] == false),
            "mcp capabilities should not include global arguments: {mcp_args:?}"
        );
        let non_help: Vec<_> = mcp_args
            .iter()
            .filter(|a| a["id"] != "help")
            .map(|a| a["id"].as_str().expect("id"))
            .collect();
        assert_eq!(non_help, vec!["allow_send"]);
    }
    assert_eq!(
        schema(&["account", "list"])["cli"]["side_effects"],
        serde_json::json!(["read_only"])
    );
    let login = schema(&["login"]);
    assert_eq!(
        schema(&["recover"])["cli"]["side_effects"],
        serde_json::json!(["write_state", "delete"])
    );
    let may_remove_desktop = serde_json::json!(["login", "write_state", "logout", "delete"]);
    assert_eq!(login["cli"]["side_effects"], may_remove_desktop);
    assert_eq!(
        login["cli"]["effects_by_flag"]["logout-desktop"],
        may_remove_desktop
    );
    #[cfg(feature = "tui")]
    assert!(
        schema(&["tui"])["cli"]["side_effects"]
            .as_array()
            .expect("effects")
            .iter()
            .any(|effect| effect == "login")
    );
    assert_eq!(schema(&["chat", "export"])["cli"]["name"], "export");
    assert_eq!(schema(&["account", "list"]), schema(&["account", "ls"]));
    assert!(has(&schema(&["ext", "remove"]), "dry-run"));
    assert!(
        schema(&["chat"])["cli"]["subcommands"]
            .as_array()
            .expect("children")
            .iter()
            .any(|c| c["name"] == "users")
    );
    for path in [&["chat", "bad"][..], &["help"], &["dl", "up"]] {
        let out = run_isolated(
            &tmp,
            &dir,
            &[&["capabilities", "--json-errors"][..], path].concat(),
        );
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        assert_eq!(last_error_record(&out.stderr)["code"], "usage");
    }
    assert!(!dir.exists());
}

#[test]
fn chat_only_download_flags_reject_direct_sources_before_login() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("missing");
    let schema = run_isolated(&tmp, &dir, &["schema", "dl"]);
    let doc: Value = serde_json::from_slice(&schema.stdout).expect("download schema");
    let args = doc["cli"]["args"].as_array().expect("args");

    for flags in [
        &["--topic", "100"][..],
        &["--incremental"],
        &["--watch", "60"],
        &["--incremental", "--watch", "60"],
    ] {
        let name = flags[0].trim_start_matches("--");
        let arg = args.iter().find(|a| a["long"] == name).expect("option");
        let conflicts = arg["conflicts"].as_array().expect("conflicts");
        for (id, source) in [("urls", "--url"), ("files", "--file")] {
            assert!(conflicts.iter().any(|c| c == id), "{name}: {conflicts:?}");
            let argv = [&["dl", "--json-errors"][..], flags, &[source, "sentinel"]].concat();
            let out = run_isolated(&tmp, &dir, &argv);
            assert_eq!(out.status.code(), Some(2), "{argv:?}");
            assert!(out.stdout.is_empty());
            let error = last_error_record(&out.stderr);
            assert_eq!(error["code"], "usage");
            assert_eq!(error["exit_code"], 2);
            assert!(!error.to_string().contains("sentinel"));
        }
    }
    assert!(!dir.exists());
}

#[test]
fn invalid_plans_fail_before_login() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("missing-data");
    let path = tmp.path().join("plan.json");
    let file = path.to_str().expect("UTF-8");
    let args = ["dl", "-u", "unused", "--expect-plan", file, "--json-errors"];
    for invalid in [
        "{",
        "{}",
        "[]",
        "{}\n{}",
        r#"{"plan_version":2,"secret":"sentinel"}"#,
    ] {
        std::fs::write(&path, invalid).expect("plan file");
        let out = run_isolated(&tmp, &dir, &args);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
        let error = last_error_record(&out.stderr);
        assert_eq!(error["code"], "invalid_plan");
        assert!(!error.to_string().contains("sentinel"));
    }
    for conflict in ["--dry-run", "--takeout"] {
        let out = run_isolated(&tmp, &dir, &[&args[..], &[conflict]].concat());
        assert_eq!(last_error_record(&out.stderr)["code"], "usage");
    }
    assert!(!dir.exists());
}

#[test]
fn schema_dependencies_match_the_parser() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let dir = tmp.path().join("missing");
    let cases: &[(&str, &str, &str, &str, &[&str])] = &[
        ("up", "topic", "42", "chat", &["-p", "sample.bin"][..]),
        ("dl", "topic", "42", "chat", &[][..]),
        ("dl", "incremental", "", "chat", &[][..]),
        ("dl", "watch", "60", "incremental", &["-c", "me"][..]),
        ("up", "plan", "", "dry_run", &["-p", "sample.bin"][..]),
        #[cfg(feature = "serve")]
        (
            "dl",
            "port",
            "9999",
            "serve",
            &["-u", "https://t.me/testchannel/11"][..],
        ),
    ];
    for &(cmd, arg, value, dependency, extra) in cases {
        let out = run_isolated(&tmp, &dir, &["schema", cmd]);
        let doc: Value = serde_json::from_slice(&out.stdout).expect("schema");
        let args = doc["cli"]["args"].as_array().expect("args");
        let option = args.iter().find(|a| a["long"] == arg).expect("option");
        assert_eq!(option["requires"], serde_json::json!([dependency]));
        let required = args
            .iter()
            .find(|a| a["id"] == dependency)
            .expect("required id");
        let arg_flag = format!("--{arg}");
        let dep_flag = format!("--{}", required["long"].as_str().expect("long"));
        let mut argv = vec!["tdln", cmd, &arg_flag];
        if option["takes_value"] == true {
            argv.push(value);
        }
        argv.extend_from_slice(extra);
        assert_eq!(
            Cli::try_parse_from(&argv)
                .expect_err("missing dependency")
                .kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
        argv.push(&dep_flag);
        if required["takes_value"] == true {
            argv.push("me");
        }
        Cli::try_parse_from(&argv).expect("valid with dependency");
    }
    for cmd in [&["fwd"][..], &["chat", "export"]] {
        let out = run_isolated(&tmp, &dir, &[&["schema"][..], cmd].concat());
        let doc: Value = serde_json::from_slice(&out.stdout).expect("schema");
        let args = doc["cli"]["args"].as_array().expect("args");
        assert_eq!(
            args.iter().find(|a| a["long"] == "topic").expect("topic")["requires"],
            serde_json::json!([])
        );
    }
}

// Public v1 surface, independent of the live clap definitions. Each token is an ID
// with optional :short, /nonstandard-long, @ positional, * repeated or = single
// value, and ! required. Optional additions and help edits are compatible.
const V1_COMMANDS: &[(&str, &str, &str)] = &[
    (
        "",
        "",
        "ns:n= storage= proxy= ntp= reconnect_timeout= threads:t= limit:l= pool= delay= size:s= template= debug verbose disable_progress_ps json jsonl json_errors no_color version:V",
    ),
    (
        "login",
        "",
        "login_type:T/type= desktop:d= passcode:p= account_index= user_id= logout_desktop",
    ),
    ("account", "", ""),
    ("account ls", "list", "output:o="),
    ("account logout", "", "namespace@="),
    ("logout", "", "namespace@="),
    (
        "download",
        "dl",
        "urls:u/url* files:f/file* dir:d= include:i* exclude:e* mime* min_size= max_size= rewrite_ext skip_same desc takeout group continue_resume/continue restart overwrite dry_run progress_jsonl",
    ),
    (
        "upload",
        "up",
        "paths:p/path*! chat:c= topic= include:i* exclude:e* photo group rm restart caption= dry_run progress_jsonl",
    ),
    (
        "forward",
        "fwd",
        "from* to= topic= edit= mode= silent dry_run single desc drop_author drop_captions progress_jsonl",
    ),
    ("chat", "", ""),
    ("chat ls", "", "name= max= output:o="),
    (
        "chat export",
        "",
        "chat:c= export_type:T/type= topic= reply= input:i* output:o= with_content raw all takeout",
    ),
    ("chat users", "", "chat:c= output:o= raw"),
    ("backup", "", "dst:d= passphrase= encrypt"),
    ("recover", "", "file:f=! passphrase= replace_corrupt"),
    (
        "update",
        "upgrade",
        "yes:y dry_run version:v= force:f notify=",
    ),
    ("extension", "extensions ext", "dry_run"),
    ("extension list", "ls", ""),
    ("extension install", "", "force targets@*!"),
    ("extension upgrade", "", "names@*"),
    ("extension remove", "", "names@*!"),
    ("doctor", "", "ntp_probe= strict"),
    ("completion", "", "shell@=!"),
    ("capabilities", "schema", "path@*"),
    ("skill", "", ""),
    #[cfg(feature = "mcp")]
    ("mcp", "", "allow_send"),
    #[cfg(feature = "tui")]
    ("tui", "", "view= dir:d= no_mouse no_animation color="),
    ("version", "", "no_animation"),
];

fn strings<'a>(value: &'a Value, key: &str) -> BTreeSet<&'a str> {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("missing array {key}"))
        .iter()
        .map(|v| v.as_str().expect("string element"))
        .collect()
}

fn v1_signature(arg: &Value) -> String {
    let id = arg["id"].as_str().expect("id");
    let mut sig = id.to_owned();
    for key in [
        "aliases",
        "choices",
        "conflicts",
        "requires",
        "defaults",
        "value_names",
    ] {
        let _ = strings(arg, key);
    }
    for key in [
        "global",
        "required",
        "positional",
        "repeatable",
        "takes_value",
    ] {
        assert!(arg[key].is_boolean(), "{id}.{key}");
    }
    for key in ["long", "short", "help", "delimiter"] {
        assert!(
            arg.get(key).is_some_and(|v| v.is_null() || v.is_string()),
            "{id}.{key}"
        );
    }
    if let Some(short) = arg["short"].as_str() {
        sig.push(':');
        sig.push_str(short);
    }
    if arg["positional"] == true {
        sig.push('@');
    } else {
        let long = arg["long"].as_str().expect("long flag");
        if long != id.replace('_', "-") {
            sig.push('/');
            sig.push_str(long);
        }
    }
    if arg["takes_value"] == true {
        sig.push(if arg["repeatable"] == true { '*' } else { '=' });
    }
    if arg["required"] == true {
        sig.push('!');
    }
    sig
}

#[test]
fn capabilities_keep_v1_command_and_argument_contract() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = run_isolated(
        &tmp,
        &tmp.path().join("missing"),
        &["capabilities", "--json"],
    );
    assert!(out.status.success());
    let doc: Value = serde_json::from_slice(&out.stdout).expect("schema");
    assert_eq!(doc["schema_version"], 1);
    assert!(doc["version"].is_string());
    assert_eq!(doc["features"]["tui"], cfg!(feature = "tui"));
    assert_eq!(doc["features"]["serve"], cfg!(feature = "serve"));
    assert_eq!(doc["features"]["mcp"], cfg!(feature = "mcp"));
    for &(path, aliases, options) in V1_COMMANDS {
        let mut cmd = &doc["cli"];
        for name in path.split_whitespace() {
            cmd = cmd["subcommands"]
                .as_array()
                .expect("subcommands")
                .iter()
                .find(|c| c["name"] == name)
                .unwrap_or_else(|| panic!("missing command: {path}"));
        }
        assert!(
            cmd["subcommands"].is_array()
                && cmd["interaction"].is_string()
                && cmd["effects_by_flag"].is_object(),
            "{path}"
        );
        assert_eq!(
            cmd["output_schema"].is_object(),
            matches!(path, "download" | "upload" | "forward"),
            "{path}"
        );
        let effects = strings(cmd, "side_effects");
        assert!(!effects.contains("unknown"), "{path}");
        let actual_aliases = strings(cmd, "aliases");
        for alias in aliases.split_whitespace() {
            assert!(
                actual_aliases.contains(alias),
                "{path}: missing alias {alias}"
            );
        }
        let actual: BTreeSet<_> = cmd["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(v1_signature)
            .collect();
        let mut expected: BTreeSet<_> = options.split_whitespace().collect();
        if path == "download" && cfg!(feature = "serve") {
            expected.extend(["serve", "port="]);
        }
        for sig in &expected {
            assert!(
                actual.contains(*sig),
                "{path}: v1 argument removed or changed: {sig}; got {actual:?}"
            );
        }
        for sig in &actual {
            assert!(
                !sig.ends_with('!') || expected.contains(sig.as_str()),
                "{path}: new required argument: {sig}"
            );
        }
    }
}

#[test]
fn unauthenticated_command_exits_with_auth_code_and_login_hint() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("empty-data");

    let human = run_isolated(&tmp, &data_dir, &["chat", "ls"]);
    assert_eq!(
        human.status.code(),
        Some(3),
        "expected auth exit code 3, stderr={}",
        String::from_utf8_lossy(&human.stderr)
    );
    let stderr = String::from_utf8_lossy(&human.stderr);
    assert!(
        stderr.to_lowercase().contains("not logged in")
            || stderr.to_lowercase().contains("not signed in"),
        "expected plain-language auth summary, got: {stderr}"
    );
    assert!(
        stderr.contains("tdln login"),
        "expected login recovery hint, got: {stderr}"
    );
    assert!(
        !stderr.contains("secret for '"),
        "internal storage jargon leaked: {stderr}"
    );

    let json_out = run_isolated(&tmp, &data_dir, &["chat", "ls", "--json-errors"]);
    assert_eq!(json_out.status.code(), Some(3));
    let record = last_error_record(&json_out.stderr);
    assert_eq!(record["type"], "error");
    assert_eq!(record["schema_version"], 1);
    assert_eq!(record["code"], "auth");
    assert_eq!(record["category"], "auth");
    assert_eq!(record["exit_code"], 3);
    assert_eq!(record["retryable"], false);
    assert!(
        record["hint"]
            .as_str()
            .is_some_and(|h| h.contains("tdln login")),
        "expected login hint in JSON error record: {record}"
    );
}

#[test]
fn chat_users_missing_chat_uses_plain_language_without_domain_id() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("empty-data");

    let out = run_isolated(&tmp, &data_dir, &["chat", "users"]);
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("-c/--chat"),
        "expected -c/--chat guidance: {stderr}"
    );
    assert!(
        !stderr.to_lowercase().contains("domain id"),
        "internal 'domain id' jargon leaked: {stderr}"
    );
}
