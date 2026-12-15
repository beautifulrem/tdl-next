//! Live-Telegram Protocol PoC entry points.
//!
//! Never executed in default `cargo test --workspace`. To run against live Telegram, set:
//! `TDLN_LIVE_TEST=1 TDLN_API_ID=<id> TDLN_API_HASH=<hash> cargo test -p tdl-protocol --test live_poc -- --ignored --nocapture`

use std::sync::Arc;

use tdl_protocol::{
    AuthBackend, BackendConfig, ChatBackend, GrammersBackend, MediaPool, ProxyConfig,
    SessionSnapshot, TdlSession, parse_link,
};

fn live_credentials() -> Option<(i32, String)> {
    if std::env::var("TDLN_LIVE_TEST").ok().as_deref() != Some("1") {
        return None;
    }
    let api_id: i32 = std::env::var("TDLN_API_ID").ok()?.parse().ok()?;
    let api_hash = std::env::var("TDLN_API_HASH").ok()?;
    Some((api_id, api_hash))
}

#[tokio::test]
#[ignore = "requires live Telegram credentials (TDLN_LIVE_TEST=1, TDLN_API_ID, TDLN_API_HASH)"]
async fn live_telegram_connect_config_and_qr_token_poc() {
    let Some((api_id, api_hash)) = live_credentials() else {
        eprintln!("Not Run / Blocked: TDLN_LIVE_TEST=1, TDLN_API_ID, TDLN_API_HASH required");
        return;
    };

    let proxy = std::env::var("TDLN_PROXY")
        .ok()
        .and_then(|u| ProxyConfig::from_url(&u).ok())
        .unwrap_or(ProxyConfig::Direct);

    let session = Arc::new(TdlSession::new(2));
    let backend = GrammersBackend::connect(
        Arc::clone(&session),
        BackendConfig {
            api_id,
            proxy,
            ..BackendConfig::default()
        },
    )
    .await
    .expect("connect to live Telegram DC");

    let table = backend.refresh_dc_config().await.expect("help.getConfig");
    assert!(!table.primary_v4.is_empty());

    let qr = backend
        .export_login_token(&api_hash, &[])
        .await
        .expect("auth.exportLoginToken");
    println!("Live QR login step: {qr:?}");

    if let Ok(link_str) = std::env::var("TDLN_LIVE_LINK")
        && let Ok(sess_path) = std::env::var("TDLN_LIVE_SESSION_JSON")
    {
        let raw = std::fs::read_to_string(&sess_path).expect("read TDLN_LIVE_SESSION_JSON");
        let snap: SessionSnapshot =
            serde_json::from_str(&raw).expect("parse TDLN_LIVE_SESSION_JSON");
        let authed_session = Arc::new(TdlSession::from_snapshot(snap));
        let proxy_authed = std::env::var("TDLN_PROXY")
            .ok()
            .and_then(|u| ProxyConfig::from_url(&u).ok())
            .unwrap_or(ProxyConfig::Direct);
        let authed_backend = GrammersBackend::connect(
            Arc::clone(&authed_session),
            BackendConfig {
                api_id,
                proxy: proxy_authed,
                ..BackendConfig::default()
            },
        )
        .await
        .expect("connect authed session");
        let parsed = parse_link(&link_str).expect("parse TDLN_LIVE_LINK");
        let peer = authed_backend
            .resolve_peer(&parsed.target)
            .await
            .expect("resolve_peer");
        let msgs = if let Some(comment_id) = parsed.comment_id {
            let linked = authed_backend
                .get_linked_chat(&peer)
                .await
                .expect("get_linked_chat")
                .expect("channel has linked discussion group");
            authed_backend
                .get_messages(&linked, &[comment_id])
                .await
                .expect("get_messages")
        } else {
            authed_backend
                .get_messages(&peer, &[parsed.message_id])
                .await
                .expect("get_messages")
        };
        assert!(!msgs.is_empty());
        println!("Resolved {} messages", msgs.len());
        authed_backend.shutdown().await;
    }

    let metrics = backend.pool_metrics().await;
    println!("Pool metrics: {metrics:?}");
    backend.shutdown().await;
}
