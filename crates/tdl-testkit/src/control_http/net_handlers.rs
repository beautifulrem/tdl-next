use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;

use crate::mock_ntp::MockNtpServer;
use crate::mock_proxy::{MockHttpProxy, MockHttpsProxy, MockSocks5Proxy};
use crate::mock_update::MockUpdateServer;

use super::{
    ControlError::{BadRequest, NotFound},
    ControlResult, parse_json,
};

fn bind_address(host: Option<&str>, port: Option<u16>) -> String {
    tdl_protocol::format_authority(host.unwrap_or("127.0.0.1"), port.unwrap_or(0))
}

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

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum NetRequest<Start, State> {
    Start(Start),
    State(State),
    Stop { id: u64 },
}

#[derive(Deserialize)]
struct ServerId {
    id: u64,
}

async fn stop_server<T>(servers: &Mutex<HashMap<u64, T>>, id: u64) -> ControlResult {
    let removed = servers.lock().await.remove(&id);
    drop(removed);
    Ok(json!({ "ok": true }))
}

#[derive(Deserialize)]
struct ProxyStart {
    kind: String,
    host: Option<String>,
    port: Option<u16>,
    username: Option<String>,
    password: Option<String>,
}

pub(super) async fn handle_net_proxy(bytes: &[u8], registry: &NetServerRegistry) -> ControlResult {
    match parse_json::<NetRequest<ProxyStart, ServerId>>(bytes)? {
        NetRequest::Start(opts) => {
            let bind_addr = bind_address(opts.host.as_deref(), opts.port);
            let creds = match (opts.username, opts.password) {
                (Some(u), Some(p)) => Some((u, p)),
                (None, None) => None,
                _ => {
                    return Err(BadRequest(
                        "username and password must be provided together".to_string(),
                    ));
                }
            };
            let kind = opts.kind.to_ascii_lowercase();
            let bind_error = |e| format!("failed to bind {kind} proxy: {e}");
            let (managed, addr, ca_pem) = match kind.as_str() {
                "socks5" => {
                    let p = MockSocks5Proxy::start_on(&bind_addr, creds)
                        .await
                        .map_err(bind_error)?;
                    let addr = p.addr();
                    (ManagedProxy::Socks5(p), addr, None)
                }
                "http" => {
                    let p = MockHttpProxy::start_with_options(&bind_addr, creds)
                        .await
                        .map_err(bind_error)?;
                    let addr = p.addr();
                    (ManagedProxy::Http(p), addr, None)
                }
                "https" => {
                    let p = MockHttpsProxy::start_with_options(&bind_addr, creds)
                        .await
                        .map_err(bind_error)?;
                    let addr = p.addr();
                    let pem = String::from_utf8_lossy(p.ca_cert_pem()).into_owned();
                    (ManagedProxy::Https(p), addr, Some(pem))
                }
                other => return Err(BadRequest(format!("unsupported proxy kind: {other}"))),
            };
            let id = registry.alloc_id();
            registry.proxies.lock().await.insert(id, managed);
            Ok(json!({
                "id": id,
                "host": addr.ip().to_string(),
                "port": addr.port(),
                "addr": addr.to_string(),
                "ca_cert_pem": ca_pem,
            }))
        }
        NetRequest::State(ServerId { id }) => {
            let guard = registry.proxies.lock().await;
            let proxy = guard.get(&id).ok_or(NotFound)?;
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
            Ok(json!({
                "id": id,
                "tunneled_connections": conns,
                "accepted_targets": targets,
                "auth_attempts": attempts,
            }))
        }
        NetRequest::Stop { id } => stop_server(&registry.proxies, id).await,
    }
}

#[derive(Deserialize)]
struct NtpStart {
    host: Option<String>,
    port: Option<u16>,
    skew_ms: Option<i64>,
}

#[derive(Deserialize)]
struct NtpState {
    id: u64,
    set_skew_ms: Option<i64>,
}

pub(super) async fn handle_net_ntp(bytes: &[u8], registry: &NetServerRegistry) -> ControlResult {
    match parse_json::<NetRequest<NtpStart, NtpState>>(bytes)? {
        NetRequest::Start(opts) => {
            let bind_addr = bind_address(opts.host.as_deref(), opts.port);
            let ntp = MockNtpServer::start_on(&bind_addr, opts.skew_ms.unwrap_or(0))
                .await
                .map_err(|e| format!("failed to bind ntp server: {e}"))?;
            let addr = ntp.addr();
            let id = registry.alloc_id();
            registry.ntp_servers.lock().await.insert(id, ntp);
            Ok(json!({
                "id": id,
                "host": addr.ip().to_string(),
                "port": addr.port(),
                "addr": addr.to_string(),
            }))
        }
        NetRequest::State(NtpState { id, set_skew_ms }) => {
            let guard = registry.ntp_servers.lock().await;
            let ntp = guard.get(&id).ok_or(NotFound)?;
            if let Some(skew) = set_skew_ms {
                ntp.set_skew_ms(skew);
            }
            Ok(json!({
                "id": id,
                "requests_received": ntp.requests_received(),
            }))
        }
        NetRequest::Stop { id } => stop_server(&registry.ntp_servers, id).await,
    }
}

#[derive(Deserialize)]
struct UpdateStart {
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
}

pub(super) async fn handle_net_update(bytes: &[u8], registry: &NetServerRegistry) -> ControlResult {
    match parse_json::<NetRequest<UpdateStart, ServerId>>(bytes)? {
        NetRequest::Start(opts) => {
            let payload_opt = opts
                .payload_b64
                .map(|b64| STANDARD.decode(b64))
                .transpose()
                .map_err(|e| format!("invalid payload_b64: {e}"))?;
            let bind_addr = bind_address(opts.host.as_deref(), opts.port);
            let srv = MockUpdateServer::start_on(&bind_addr, opts.tls.unwrap_or(false))
                .await
                .map_err(|e| format!("failed to bind update server: {e}"))?;
            if let Some(tag) = opts.tag_name {
                srv.set_tag(tag).await;
            }
            if let Some(payload) = payload_opt {
                srv.set_binary_payload(payload).await;
            }
            srv.configure_faults(|f| {
                f.tamper_checksum = opts.tamper_checksum.unwrap_or(f.tamper_checksum);
                f.tamper_archive = opts.tamper_archive.unwrap_or(f.tamper_archive);
                f.include_signature = opts.include_signature.unwrap_or(f.include_signature);
                f.use_asc_only = opts.use_asc_only.unwrap_or(f.use_asc_only);
                f.tamper_signature = opts.tamper_signature.unwrap_or(f.tamper_signature);
                f.return_404 = opts.return_404.unwrap_or(f.return_404);
                f.prerelease_only = opts.prerelease_only.unwrap_or(f.prerelease_only);
                f.traversal_entry_name = opts.traversal_entry_name;
                f.symlink_entry = opts.symlink_entry.unwrap_or(f.symlink_entry);
            })
            .await;

            let addr = srv.addr();
            let id = registry.alloc_id();
            let reply = json!({
                "id": id,
                "host": addr.ip().to_string(),
                "port": addr.port(),
                "base_url": srv.base_url(),
                "ca_cert_pem": srv.ca_cert_pem().map(String::from_utf8_lossy),
                "public_key_b64": srv.public_key_b64(),
                "public_key_pem": srv.public_key_pem(),
            });
            registry.update_servers.lock().await.insert(id, srv);
            Ok(reply)
        }
        NetRequest::State(ServerId { id }) => {
            let guard = registry.update_servers.lock().await;
            let srv = guard.get(&id).ok_or(NotFound)?;
            Ok(json!({
                "id": id,
                "requested_paths": srv.requested_paths().await,
                "saw_authorization_header": srv.saw_authorization_header(),
            }))
        }
        NetRequest::Stop { id } => stop_server(&registry.update_servers, id).await,
    }
}
