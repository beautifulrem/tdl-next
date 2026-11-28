use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use proptest::prelude::*;
use tdl_core::{
    AppConfig, AppProfile, DEFAULT_DL_TEMPLATE, FileTemplateContext, Namespace, ProxyConfig,
    SafePath, TemplateRenderer, parse_go_duration,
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
    let unsafe_rel = TemplateRenderer::render_file_template("{{ .FileName }}", &ctx).expect("tpl");
    assert_eq!(unsafe_rel, "../by_filename.bin");
    assert!(SafePath::resolve_contained(&dl_dir, Path::new(&unsafe_rel)).is_err());

    // Default template uses filenamify -> SafePath accepts it and contains it inside dl_dir
    let safe_rel =
        TemplateRenderer::render_file_template(DEFAULT_DL_TEMPLATE, &ctx).expect("default tpl");
    let sp = SafePath::resolve_contained(&dl_dir, Path::new(&safe_rel)).expect("contained");
    assert!(sp.as_path().starts_with(sp.base_dir()));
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

        let env = HashMap::from([("TDL_RECONNECT_TIMEOUT", "0".to_string())]);
        cfg.apply_env_with(|k| env.get(k).cloned()).expect("env");
        prop_assert_eq!(cfg.reconnect_timeout, None);
    }
}
