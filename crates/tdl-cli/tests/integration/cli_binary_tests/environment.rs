use super::*;

#[test]
fn help_does_not_print_proxy_credentials_from_env() {
    let out = tdln_cmd()
        .args(["dl", "--help"])
        .env("TDLN_PROXY", "socks5://user:hunter2@127.0.0.1:1080")
        .output()
        .expect("run tdln dl --help");
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    // clap may wrap the help text mid-tag, so compare with whitespace collapsed.
    let flat = help.split_whitespace().collect::<Vec<_>>().join(" ");
    assert!(flat.contains("[env: TDLN_PROXY]"), "{help}");
    assert!(!help.contains("hunter2"), "{help}");
}

#[track_caller]
fn check_account_list(
    home: &std::path::Path,
    flags: &[&str],
    vars: &[(&str, &str)],
    code: i32,
) -> String {
    let out = tdln_with_data(home, home)
        .args(flags)
        .args(["account", "ls"])
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        .envs(vars.iter().copied())
        .output()
        .expect("run tdln account ls");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(code),
        "{flags:?} {vars:?}: {stderr}"
    );
    stderr.into_owned()
}

#[test]
fn unparsable_proxy_is_a_usage_error_from_the_flag_and_the_env() {
    let tmp = tempfile::tempdir().expect("tempdir");
    for stderr in [
        check_account_list(tmp.path(), &["--proxy", "http://"], &[], 2),
        check_account_list(tmp.path(), &[], &[("TDLN_PROXY", "http://")], 2),
    ] {
        assert!(stderr.contains("invalid proxy URL"), "{stderr}");
        assert!(!stderr.contains("direct connection"), "{stderr}");
    }
}

#[cfg(unix)]
#[test]
fn unreadable_limit_is_an_error_and_not_taken_for_unset() {
    use std::os::unix::ffi::OsStrExt;

    let tmp = tempfile::tempdir().expect("tempdir");
    let run = |name: &str| {
        tdln_with_data(tmp.path(), tmp.path())
            .args(["account", "ls"])
            .env("TDLN_NO_SYSTEM_PROXY", "1")
            .env(name, std::ffi::OsStr::from_bytes(b"/tmp/\xff"))
            .output()
            .expect("run tdln account ls")
    };
    for limit in ["TDLN_READ_ONLY", "TDLN_ALLOWED_CHATS", "TDLN_ALLOWED_DIRS"] {
        let out = run(limit);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains(limit), "{stderr}");
    }
    // Any other variable is still taken for unset, and never read as a different value.
    let out = run("TDLN_PROXY_CA");
    assert!(out.status.success(), "{:?}", out.stderr);
}

#[test]
fn storage_path_is_ignored_with_a_warning_and_the_database_stays_in_the_data_dir() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let data_dir = tmp.path().join("state");
    let elsewhere = tmp.path().join("elsewhere").join("tdln.sqlite");
    let spec = format!("type=sqlite,path={}", elsewhere.display());
    let out = tdln_with_data(tmp.path(), &data_dir)
        .args(["--storage", &spec, "account", "ls", "--json"])
        .env("TDLN_NO_SYSTEM_PROXY", "1")
        .output()
        .expect("run tdln --storage path=");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    let stdout: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout stays clean JSON");
    assert!(stdout.is_array(), "{stdout}");
    assert!(
        stderr.contains("warning:")
            && stderr.contains("path=")
            && stderr.contains(&data_dir.display().to_string())
            && stderr.contains("TDLN_DATA_DIR"),
        "{stderr}"
    );
    assert!(data_dir.join("tdln.sqlite").exists());
    assert!(!elsewhere.exists() && !elsewhere.parent().expect("parent").exists());
}

#[test]
fn flags_override_their_env_variables_even_when_the_env_value_is_invalid() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let home = tmp.path();
    // An explicit flag takes precedence over an invalid environment value.
    check_account_list(home, &["-t", "8"], &[("TDLN_THREADS", "100")], 0);
    check_account_list(home, &["--ns", "work"], &[("TDLN_NS", "../x")], 0);
    let stderr = check_account_list(home, &[], &[("TDLN_THREADS", "100")], 2);
    assert!(stderr.contains("threads must be in 1..=64"), "{stderr}");
    check_account_list(home, &[], &[("TDLN_STORAGE", "bolt")], 2);

    for value in ["1", "Yes", "on", "0", "off", "FALSE"] {
        check_account_list(home, &[], &[("TDLN_DEBUG", value)], 0);
    }
    for value in ["y", "n", "t", "f"] {
        check_account_list(home, &[], &[("TDLN_DEBUG", value)], 2);
    }
}

/// `TDLN_DISABLE_KEYRING` takes the boolean spellings every `TDLN_*` variable takes and
/// rejects the rest. An empty `DBUS_SESSION_BUS_ADDRESS` keeps every run on the file vault,
/// so the OS keychain is never probed; the reported reason shows which rule chose it.
#[test]
fn disable_keyring_reads_every_documented_boolean_spelling() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let doctor = |value: &str| {
        tdln_with_data(tmp.path(), tmp.path())
            .args(["doctor", "--json"])
            .env("TDLN_MTPROTO_ENDPOINT", "127.0.0.1:9")
            .env("TDLN_NO_SYSTEM_PROXY", "1")
            .env("DBUS_SESSION_BUS_ADDRESS", "")
            .env("TDLN_DISABLE_KEYRING", value)
            .output()
            .expect("run tdln doctor")
    };
    for (value, set) in [("on", true), ("Yes", true), ("off", false), ("0", false)] {
        let out = doctor(value);
        assert_eq!(out.status.code(), Some(0), "{value}: {out:?}");
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("doctor json");
        let reason = report["secrets"]["fallback_reason"]
            .as_str()
            .unwrap_or_default();
        assert_eq!(
            reason.contains("TDLN_DISABLE_KEYRING"),
            set,
            "{value}: {reason}"
        );
    }
    let out = doctor("maybe");
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("TDLN_DISABLE_KEYRING"),
        "{out:?}"
    );
}
