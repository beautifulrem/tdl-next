use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use proptest::prelude::*;
use tdl_core::{
    AppConfig, AppProfile, CoreError, DEFAULT_DL_TEMPLATE, FileTemplateContext, Namespace,
    ProxyConfig, SafePath, TemplateRenderer, is_bidi_control, parse_go_duration,
    sanitize_filename_component, tpl_filenamify, validate_path_segment,
};
use tempfile::tempdir;

#[test]
fn rendered_template_traversal_is_blocked_by_safepath() {
    let tmp = tempdir().expect("tempdir");
    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    let ctx = FileTemplateContext::from_raw(
        1,
        11,
        1_700_000_000,
        "../by_filename.bin",
        "",
        64,
        1_700_000_001,
    );

    // Unsafe raw template {{ .FileName }} produces "../by_filename.bin" -> SafePath blocks it!
    let unsafe_rel = TemplateRenderer::compile("{{ .FileName }}")
        .expect("tpl")
        .render(&ctx);
    assert_eq!(unsafe_rel, "../by_filename.bin");
    assert!(SafePath::resolve_contained(&dl_dir, Path::new(&unsafe_rel)).is_err());

    // Default template uses filenamify -> SafePath accepts it and contains it inside dl_dir
    let safe_rel = TemplateRenderer::compile(DEFAULT_DL_TEMPLATE)
        .expect("default tpl")
        .render(&ctx);
    let sp = SafePath::resolve_contained(&dl_dir, Path::new(&safe_rel)).expect("contained");
    assert!(sp.as_path().starts_with(sp.base_dir()));
}

#[test]
fn simplified_template_rejects_control_blocks_and_unknown_helpers() {
    for bad in [
        "{{ if .FileName }}a{{ end }}",
        "{{ range .FileName }}{{ end }}",
        "{{ formatDate .MessageDate \"2006-01-02\" }}",
        "{{ .UnknownField }}",
        "{{ filenamify }}",
        "{{ .FileName",
    ] {
        let err = TemplateRenderer::compile(bad).expect_err(bad);
        assert!(matches!(err, CoreError::TemplateError(_)));
    }
}

proptest! {
    #[test]
    fn namespace_and_config_redaction(
        raw_ns in ".*",
        password in "[a-zA-Z0-9!@#%^*_-]{8,24}",
        app_hash in "[a-zA-Z0-9]{16,32}",
        hours in 0u64..100,
        mins in 0u64..60,
        secs in 0u64..60,
    ) {
        if let Ok(ns) = Namespace::new(&raw_ns) {
            prop_assert!(!ns.as_str().contains(".."));
            prop_assert!(!ns.as_str().contains('/'));
            prop_assert!(!ns.as_str().contains('\\'));
            prop_assert!(!ns.as_str().contains('\0'));
        }

        let mut cfg = AppConfig {
            proxy: ProxyConfig::Socks5 {
                host: "127.0.0.1".into(),
                port: 1080,
                username: Some("user".into()),
                password: Some(password.clone()),
                remote_dns: true,
            },
            app_profile: AppProfile::custom(99999, app_hash.clone()).expect("profile"),
            ..AppConfig::default()
        };
        let dbg = format!("{cfg:?}");
        prop_assert!(!dbg.contains(&password));
        prop_assert!(!dbg.contains(&app_hash));
        prop_assert!(dbg.contains("[REDACTED]"));

        // Go duration round-trip
        let dur_str = format!("{hours}h{mins}m{secs}s");
        let parsed = parse_go_duration(&dur_str).expect("dur");
        let expected_secs = hours * 3600 + mins * 60 + secs;
        prop_assert_eq!(parsed, Duration::from_secs(expected_secs));

        // Env overrides still validate against any proxy and profile. (`0` disabling the
        // reconnect timeout is applied with its flag by the CLI; tdl-cli's
        // `env_and_cli_precedence_with_api_profile_override` covers it.)
        let env = HashMap::from([("TDLN_DATA_DIR", "/tmp/tdln-prop".to_string())]);
        cfg.apply_env_with(|k| env.get(k).cloned()).expect("env");
        prop_assert_eq!(cfg.data_dir, std::path::PathBuf::from("/tmp/tdln-prop"));
    }
}

#[test]
fn bidi_control_filename_spoofing_is_rejected_and_stripped() {
    let tmp = tempdir().expect("tempdir");
    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).expect("mkdir");

    assert!(is_bidi_control('\u{202E}'));
    assert!(is_bidi_control('\u{2066}'));
    assert!(is_bidi_control('\u{061C}'));
    assert!(!is_bidi_control('a'));

    let rlo_name = "invoice_\u{202E}fdp.exe";
    assert!(matches!(
        validate_path_segment(rlo_name),
        Err(CoreError::InvalidFilename(_))
    ));
    assert!(SafePath::resolve_contained(&dl_dir, Path::new(rlo_name)).is_err());

    let filenamified = tpl_filenamify(rlo_name, None);
    assert!(!filenamified.contains('\u{202E}'));
    assert!(validate_path_segment(&filenamified).is_ok());

    let lri_sanitized = sanitize_filename_component("a\u{2066}b.exe", 64).expect("sanitize");
    assert!(!lri_sanitized.contains('\u{2066}'));
    assert!(validate_path_segment(&lri_sanitized).is_ok());

    // Pure bidi input safely falls back without empty/dot segment bugs.
    let pure_bidi_tpl = tpl_filenamify("\u{202E}\u{2066}", None);
    assert_eq!(pure_bidi_tpl, "invalid-filename");
    assert!(validate_path_segment(&pure_bidi_tpl).is_ok());
    assert!(matches!(
        sanitize_filename_component("\u{202E}\u{2066}", 64),
        Err(CoreError::InvalidFilename(_))
    ));
    assert!(matches!(
        sanitize_filename_component("\u{202E}..\u{2066}", 64),
        Err(CoreError::InvalidFilename(_))
    ));

    // Template rendering with bidi-spoofed FileCaption produces a safe segment for SafePath.
    let ctx = FileTemplateContext::from_raw(
        123,
        456,
        1_700_000_000,
        rlo_name,
        "\u{202E}fdp.exe",
        1024,
        1_700_000_001,
    );
    let rendered = TemplateRenderer::compile(
        "{{ .DialogID }}_{{ .MessageID }}_{{- filenamify .FileCaption -}}",
    )
    .expect("compile")
    .render(&ctx);
    assert!(!rendered.chars().any(is_bidi_control));
    let sp = SafePath::resolve_contained(&dl_dir, Path::new(&rendered)).expect("contained");
    assert!(sp.as_path().starts_with(sp.base_dir()));
}
