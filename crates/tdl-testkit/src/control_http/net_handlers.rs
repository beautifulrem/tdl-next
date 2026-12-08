use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use http::{Response, StatusCode};
use http_body_util::Full;
use hyper::body::Bytes;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;

use crate::mock_ntp::MockNtpServer;
use crate::mock_proxy::{MockHttpProxy, MockHttpsProxy, MockSocks5Proxy};
use crate::mock_update::MockUpdateServer;

use super::{bad_request, json_resp, not_found, parse_json};

enum ManagedProxy {
    Socks5(MockSocks5Proxy),
    Http(MockHttpProxy),
    Https(MockHttpsProxy),
}

#[derive(Default)]
pub(super) struct NetServerRegistry {
    next_id: AtomicU64,
    proxies: Mutex<HashMap<u64, ManagedProxy>>,
    ntp_servers: Mutex<HashMap<u64, MockNtpServer>>,
    update_servers: Mutex<HashMap<u64, MockUpdateServer>>,
}

impl NetServerRegistry {
    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(super) async fn clear_all(&self) {
        self.proxies.lock().await.clear();
        self.ntp_servers.lock().await.clear();
        self.update_servers.lock().await.clear();
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum ProxyControlRequest {
    Start {
        kind: String,
        host: Option<String>,
        port: Option<u16>,
        username: Option<String>,
        password: Option<String>,
    },
    State {
        id: u64,
    },
    Stop {
        id: u64,
    },
}

pub(super) async fn handle_net_proxy(
    bytes: &[u8],
    registry: &NetServerRegistry,
) -> Response<Full<Bytes>> {
    let req: ProxyControlRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    match req {
        ProxyControlRequest::Start {
            kind,
            host,
            port,
            username,
            password,
        } => {
            let bind_host = host.unwrap_or_else(|| "127.0.0.1".to_string());
            let bind_addr = format_host_port(&bind_host, port.unwrap_or(0));
            let creds = match (username, password) {
                (Some(u), Some(p)) => Some((u, p)),
                (None, None) => None,
                _ => {
                    return bad_request(
                        "username and password must be provided together".to_string(),
                    );
                }
            };
            let (managed, addr, ca_pem) = match kind.to_ascii_lowercase().as_str() {
                "socks5" => match MockSocks5Proxy::start_on(&bind_addr, creds).await {
                    Ok(p) => {
                        let a = p.addr();
                        (ManagedProxy::Socks5(p), a, None)
                    }
                    Err(e) => return bad_request(format!("failed to bind socks5 proxy: {e}")),
                },
                "http" => match MockHttpProxy::start_with_options(&bind_addr, creds).await {
                    Ok(p) => {
                        let a = p.addr();
                        (ManagedProxy::Http(p), a, None)
                    }
                    Err(e) => return bad_request(format!("failed to bind http proxy: {e}")),
                },
                "https" => match MockHttpsProxy::start_with_options(&bind_addr, creds).await {
                    Ok(p) => {
                        let a = p.addr();
                        let pem = String::from_utf8_lossy(p.ca_cert_pem()).into_owned();
                        (ManagedProxy::Https(p), a, Some(pem))
                    }
                    Err(e) => return bad_request(format!("failed to bind https proxy: {e}")),
                },
                other => return bad_request(format!("unsupported proxy kind: {other}")),
            };
            let id = registry.alloc_id();
            registry.proxies.lock().await.insert(id, managed);
            json_resp(
                StatusCode::OK,
                &json!({
                    "id": id,
                    "host": addr.ip().to_string(),
                    "port": addr.port(),
                    "addr": addr.to_string(),
                    "ca_cert_pem": ca_pem,
                }),
            )
        }
        ProxyControlRequest::State { id } => {
            let guard = registry.proxies.lock().await;
            let Some(proxy) = guard.get(&id) else {
                return not_found();
            };
            let (conns, targets, attempts) = match proxy {
                ManagedProxy::Socks5(p) => (
                    p.tunneled_connections(),
                    p.accepted_targets().await,
                    p.auth_attempts().await,
                ),
                ManagedProxy::Http(p) => {
                    (p.tunneled_connections(), p.accepted_targets().await, vec![])
                }
                ManagedProxy::Https(p) => {
                    (p.tunneled_connections(), p.accepted_targets().await, vec![])
                }
            };
            json_resp(
                StatusCode::OK,
                &json!({
                    "id": id,
                    "tunneled_connections": conns,
                    "accepted_targets": targets,
                    "auth_attempts": attempts,
                }),
            )
        }
        ProxyControlRequest::Stop { id } => {
            let removed = registry.proxies.lock().await.remove(&id);
            drop(removed);
            json_resp(StatusCode::OK, &json!({ "ok": true }))
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum NtpControlRequest {
    Start {
        host: Option<String>,
        port: Option<u16>,
        skew_ms: Option<i64>,
    },
    State {
        id: u64,
        set_skew_ms: Option<i64>,
    },
    Stop {
        id: u64,
    },
}

pub(super) async fn handle_net_ntp(
    bytes: &[u8],
    registry: &NetServerRegistry,
) -> Response<Full<Bytes>> {
    let req: NtpControlRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    match req {
        NtpControlRequest::Start {
            host,
            port,
            skew_ms,
        } => {
            let bind_host = host.unwrap_or_else(|| "127.0.0.1".to_string());
            let bind_addr = format_host_port(&bind_host, port.unwrap_or(0));
            let ntp = match MockNtpServer::start_on(&bind_addr, skew_ms.unwrap_or(0)).await {
                Ok(s) => s,
                Err(e) => return bad_request(format!("failed to bind ntp server: {e}")),
            };
            let addr = ntp.addr();
            let id = registry.alloc_id();
            registry.ntp_servers.lock().await.insert(id, ntp);
            json_resp(
                StatusCode::OK,
                &json!({
                    "id": id,
                    "host": addr.ip().to_string(),
                    "port": addr.port(),
                    "addr": addr.to_string(),
                }),
            )
        }
        NtpControlRequest::State { id, set_skew_ms } => {
            let guard = registry.ntp_servers.lock().await;
            let Some(ntp) = guard.get(&id) else {
                return not_found();
            };
            if let Some(skew) = set_skew_ms {
                ntp.set_skew_ms(skew);
            }
            json_resp(
                StatusCode::OK,
                &json!({
                    "id": id,
                    "requests_received": ntp.requests_received(),
                }),
            )
        }
        NtpControlRequest::Stop { id } => {
            let removed = registry.ntp_servers.lock().await.remove(&id);
            drop(removed);
            json_resp(StatusCode::OK, &json!({ "ok": true }))
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum UpdateControlRequest {
    Start {
        host: Option<String>,
        port: Option<u16>,
        tls: Option<bool>,
        tag_name: Option<String>,
        payload_b64: Option<String>,
        tamper_checksum: Option<bool>,
        tamper_archive: Option<bool>,
        include_signature: Option<bool>,
        use_asc_only: Option<bool>,
        tamper_signature: Option<bool>,
        return_404: Option<bool>,
        prerelease_only: Option<bool>,
        traversal_entry_name: Option<String>,
        symlink_entry: Option<bool>,
    },
    State {
        id: u64,
    },
    Stop {
        id: u64,
    },
}

fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub(super) async fn handle_net_update(
    bytes: &[u8],
    registry: &NetServerRegistry,
) -> Response<Full<Bytes>> {
    let req: UpdateControlRequest = match parse_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    match req {
        UpdateControlRequest::Start {
            host,
            port,
            tls,
            tag_name,
            payload_b64,
            tamper_checksum,
            tamper_archive,
            include_signature,
            use_asc_only,
            tamper_signature,
            return_404,
            prerelease_only,
            traversal_entry_name,
            symlink_entry,
        } => {
            let payload_opt = match payload_b64 {
                Some(b64) => match STANDARD.decode(b64) {
                    Ok(raw) => Some(raw),
                    Err(e) => return bad_request(format!("invalid payload_b64: {e}")),
                },
                None => None,
            };
            let bind_host = host.unwrap_or_else(|| "127.0.0.1".to_string());
            let bind_addr = format_host_port(&bind_host, port.unwrap_or(0));
            let srv = match MockUpdateServer::start_on(&bind_addr, tls.unwrap_or(false)).await {
                Ok(s) => s,
                Err(e) => return bad_request(format!("failed to bind update server: {e}")),
            };
            if let Some(tag) = tag_name {
                srv.set_tag(tag).await;
            }
            if let Some(payload) = payload_opt {
                srv.set_binary_payload(payload).await;
            }
            srv.configure_faults(|f| {
                if let Some(v) = tamper_checksum {
                    f.tamper_checksum = v;
                }
                if let Some(v) = tamper_archive {
                    f.tamper_archive = v;
                }
                if let Some(v) = include_signature {
                    f.include_signature = v;
                }
                if let Some(v) = use_asc_only {
                    f.use_asc_only = v;
                }
                if let Some(v) = tamper_signature {
                    f.tamper_signature = v;
                }
                if let Some(v) = return_404 {
                    f.return_404 = v;
                }
                if let Some(v) = prerelease_only {
                    f.prerelease_only = v;
                }
                if let Some(v) = traversal_entry_name {
                    f.traversal_entry_name = Some(v);
                }
                if let Some(v) = symlink_entry {
                    f.symlink_entry = v;
                }
            })
            .await;

            let addr = srv.addr();
            let base_url = srv.base_url().to_string();
            let ca_pem = srv
                .ca_cert_pem()
                .map(|b| String::from_utf8_lossy(b).into_owned());
            let pub_b64 = srv.public_key_b64();
            let pub_pem = srv.public_key_pem();
            let id = registry.alloc_id();
            registry.update_servers.lock().await.insert(id, srv);

            json_resp(
                StatusCode::OK,
                &json!({
                    "id": id,
                    "host": addr.ip().to_string(),
                    "port": addr.port(),
                    "base_url": base_url,
                    "ca_cert_pem": ca_pem,
                    "public_key_b64": pub_b64,
                    "public_key_pem": pub_pem,
                }),
            )
        }
        UpdateControlRequest::State { id } => {
            let guard = registry.update_servers.lock().await;
            let Some(srv) = guard.get(&id) else {
                return not_found();
            };
            let paths = srv.requested_paths().await;
            let saw_auth = srv.saw_authorization_header();
            json_resp(
                StatusCode::OK,
                &json!({
                    "id": id,
                    "requested_paths": paths,
                    "saw_authorization_header": saw_auth,
                }),
            )
        }
        UpdateControlRequest::Stop { id } => {
            let removed = registry.update_servers.lock().await.remove(&id);
            drop(removed);
            json_resp(StatusCode::OK, &json!({ "ok": true }))
        }
    }
}
