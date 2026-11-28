use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

pub(crate) fn generate_ca_and_server_cert() -> (
    Vec<u8>,
    Vec<CertificateDer<'static>>,
    PrivateKeyDer<'static>,
) {
    let mut ca_params = CertificateParams::default();
    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::CommonName, "TDL Mock Test CA");
    ca_params.distinguished_name = ca_dn;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params.use_authority_key_identifier_extension = true;
    let ca_key = KeyPair::generate().expect("rcgen ca keypair");
    let ca_cert = ca_params.self_signed(&ca_key).expect("rcgen ca cert");
    let issuer = Issuer::from_params(&ca_params, &ca_key);

    let mut leaf_params =
        CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .expect("rcgen leaf params");
    let mut leaf_dn = DistinguishedName::new();
    leaf_dn.push(DnType::CommonName, "localhost");
    leaf_params.distinguished_name = leaf_dn;
    leaf_params.is_ca = IsCa::NoCa;
    leaf_params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    leaf_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf_params.use_authority_key_identifier_extension = true;
    let leaf_key = KeyPair::generate().expect("rcgen leaf keypair");
    let leaf_cert = leaf_params
        .signed_by(&leaf_key, &issuer)
        .expect("rcgen signed leaf");

    let b64 = base64::engine::general_purpose::STANDARD.encode(ca_cert.der().as_ref());
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    let ca_cert_pem = pem.into_bytes();

    let cert_chain = vec![
        CertificateDer::from(leaf_cert.der().to_vec()),
        CertificateDer::from(ca_cert.der().to_vec()),
    ];
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
    (ca_cert_pem, cert_chain, key_der)
}

/// Local mock SOCKS5 proxy server (`127.0.0.1:0`).
#[derive(Debug)]
pub struct MockSocks5Proxy {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
    accepted_targets: Arc<Mutex<Vec<(String, u16)>>>,
    auth_attempts: Arc<Mutex<Vec<(String, String, bool)>>>,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl MockSocks5Proxy {
    /// Starts a mock SOCKS5 server (no-auth or username/password if `credentials` is `Some`).
    pub async fn start(credentials: Option<(String, String)>) -> Self {
        Self::start_on("127.0.0.1:0", credentials)
            .await
            .expect("bind socks5")
    }

    /// Starts a mock SOCKS5 server bound to `bind_addr`.
    pub async fn start_on(
        bind_addr: &str,
        credentials: Option<(String, String)>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(bind_addr).await?;
        let addr = listener.local_addr()?;
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted_targets = Arc::new(Mutex::new(Vec::new()));
        let auth_attempts = Arc::new(Mutex::new(Vec::new()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let counter = Arc::clone(&connections);
        let targets_clone = Arc::clone(&accepted_targets);
        let auth_clone = Arc::clone(&auth_attempts);

        let task = tokio::spawn(async move {
            let mut rx_accept = shutdown_rx.clone();
            loop {
                tokio::select! {
                    _ = rx_accept.changed() => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break };
                        let creds = credentials.clone();
                        let c = Arc::clone(&counter);
                        let tgts = Arc::clone(&targets_clone);
                        let auths = Arc::clone(&auth_clone);
                        let mut rx_conn = shutdown_rx.clone();
                        let rx_relay = shutdown_rx.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = rx_conn.changed() => {}
                                res = handle_socks5(stream, creds, tgts, auths, rx_relay) => {
                                    if res.is_ok() {
                                        c.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            connections,
            accepted_targets,
            auth_attempts,
            shutdown_tx,
            task,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn tunneled_connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    pub async fn accepted_targets(&self) -> Vec<(String, u16)> {
        self.accepted_targets.lock().await.clone()
    }

    pub async fn auth_attempts(&self) -> Vec<(String, String, bool)> {
        self.auth_attempts.lock().await.clone()
    }
}

impl Drop for MockSocks5Proxy {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

/// Local mock plain HTTP `CONNECT` proxy server (`127.0.0.1:0`).
#[derive(Debug)]
pub struct MockHttpProxy {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
    accepted_targets: Arc<Mutex<Vec<(String, u16)>>>,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl MockHttpProxy {
    pub async fn start() -> Self {
        Self::start_with_options("127.0.0.1:0", None)
            .await
            .expect("bind http")
    }

    pub async fn start_with_options(
        bind_addr: &str,
        credentials: Option<(String, String)>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(bind_addr).await?;
        let addr = listener.local_addr()?;
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted_targets = Arc::new(Mutex::new(Vec::new()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let counter = Arc::clone(&connections);
        let targets_clone = Arc::clone(&accepted_targets);

        let task = tokio::spawn(async move {
            let mut rx_accept = shutdown_rx.clone();
            loop {
                tokio::select! {
                    _ = rx_accept.changed() => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { break };
                        let creds = credentials.clone();
                        let c = Arc::clone(&counter);
                        let tgts = Arc::clone(&targets_clone);
                        let mut rx_conn = shutdown_rx.clone();
                        let rx_relay = shutdown_rx.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = rx_conn.changed() => {}
                                res = handle_http_connect(stream, creds, tgts, rx_relay) => {
                                    if res.is_ok() {
                                        c.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            connections,
            accepted_targets,
            shutdown_tx,
            task,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn tunneled_connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    pub async fn accepted_targets(&self) -> Vec<(String, u16)> {
        self.accepted_targets.lock().await.clone()
    }
}

impl Drop for MockHttpProxy {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

/// Local mock HTTPS `CONNECT` proxy server (`127.0.0.1:0`) using an `rcgen` TLS certificate.
#[derive(Debug)]
pub struct MockHttpsProxy {
    addr: SocketAddr,
    ca_cert_pem: Vec<u8>,
    connections: Arc<AtomicUsize>,
    accepted_targets: Arc<Mutex<Vec<(String, u16)>>>,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl MockHttpsProxy {
    pub async fn start() -> Self {
        Self::start_with_options("127.0.0.1:0", None)
            .await
            .expect("bind https")
    }

    pub async fn start_with_options(
        bind_addr: &str,
        credentials: Option<(String, String)>,
    ) -> io::Result<Self> {
        let (ca_cert_pem, cert_chain, key_der) = generate_ca_and_server_cert();

        let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(cert_chain, key_der)
        .expect("tls server config");

        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let listener = TcpListener::bind(bind_addr).await?;
        let addr = listener.local_addr()?;
        let connections = Arc::new(AtomicUsize::new(0));
        let accepted_targets = Arc::new(Mutex::new(Vec::new()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let counter = Arc::clone(&connections);
        let targets_clone = Arc::clone(&accepted_targets);

        let task = tokio::spawn(async move {
            let mut rx_accept = shutdown_rx.clone();
            loop {
                tokio::select! {
                    _ = rx_accept.changed() => break,
                    res = listener.accept() => {
                        let Ok((tcp, _)) = res else { break };
                        let acc = acceptor.clone();
                        let creds = credentials.clone();
                        let c = Arc::clone(&counter);
                        let tgts = Arc::clone(&targets_clone);
                        let mut rx_conn = shutdown_rx.clone();
                        let rx_relay = shutdown_rx.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = rx_conn.changed() => {}
                                accepted = acc.accept(tcp) => {
                                    if let Ok(tls) = accepted
                                        && handle_http_connect(tls, creds, tgts, rx_relay).await.is_ok()
                                    {
                                        c.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            ca_cert_pem,
            connections,
            accepted_targets,
            shutdown_tx,
            task,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn ca_cert_pem(&self) -> &[u8] {
        &self.ca_cert_pem
    }

    pub fn tunneled_connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }

    pub async fn accepted_targets(&self) -> Vec<(String, u16)> {
        self.accepted_targets.lock().await.clone()
    }
}

impl Drop for MockHttpsProxy {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        self.task.abort();
    }
}

async fn handle_socks5(
    mut client: TcpStream,
    credentials: Option<(String, String)>,
    accepted_targets: Arc<Mutex<Vec<(String, u16)>>>,
    auth_attempts: Arc<Mutex<Vec<(String, String, bool)>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String> {
    let mut hdr = [0u8; 2];
    client
        .read_exact(&mut hdr)
        .await
        .map_err(|e| e.to_string())?;
    if hdr[0] != 0x05 {
        return Err("invalid socks5 version".into());
    }
    let mut methods = vec![0u8; hdr[1] as usize];
    client
        .read_exact(&mut methods)
        .await
        .map_err(|e| e.to_string())?;

    match credentials {
        Some((exp_u, exp_p)) => {
            if !methods.contains(&0x02) {
                let _ = client.write_all(&[0x05, 0xff]).await;
                return Err("no user/pass method".into());
            }
            client
                .write_all(&[0x05, 0x02])
                .await
                .map_err(|e| e.to_string())?;
            let mut ah = [0u8; 2];
            client
                .read_exact(&mut ah)
                .await
                .map_err(|e| e.to_string())?;
            let mut u = vec![0u8; ah[1] as usize];
            client.read_exact(&mut u).await.map_err(|e| e.to_string())?;
            let plen = client.read_u8().await.map_err(|e| e.to_string())?;
            let mut p = vec![0u8; plen as usize];
            client.read_exact(&mut p).await.map_err(|e| e.to_string())?;
            let ok = u == exp_u.as_bytes() && p == exp_p.as_bytes();
            auth_attempts.lock().await.push((
                String::from_utf8_lossy(&u).into_owned(),
                String::from_utf8_lossy(&p).into_owned(),
                ok,
            ));
            if !ok {
                let _ = client.write_all(&[0x01, 0x01]).await;
                let _ = client.shutdown().await;
                return Err("bad socks5 credentials".into());
            }
            client
                .write_all(&[0x01, 0x00])
                .await
                .map_err(|e| e.to_string())?;
        }
        None => {
            if !methods.contains(&0x00) {
                let _ = client.write_all(&[0x05, 0xff]).await;
                return Err("no acceptable auth method".into());
            }
            client
                .write_all(&[0x05, 0x00])
                .await
                .map_err(|e| e.to_string())?;
        }
    }

    let mut req = [0u8; 4];
    client
        .read_exact(&mut req)
        .await
        .map_err(|e| e.to_string())?;
    if req[0] != 0x05 || req[1] != 0x01 {
        let _ = client
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return Err("unsupported socks5 cmd".into());
    }
    let host = match req[3] {
        0x01 => {
            let mut ip = [0u8; 4];
            client
                .read_exact(&mut ip)
                .await
                .map_err(|e| e.to_string())?;
            IpAddr::V4(Ipv4Addr::from(ip)).to_string()
        }
        0x04 => {
            let mut ip = [0u8; 16];
            client
                .read_exact(&mut ip)
                .await
                .map_err(|e| e.to_string())?;
            IpAddr::V6(Ipv6Addr::from(ip)).to_string()
        }
        0x03 => {
            let len = client.read_u8().await.map_err(|e| e.to_string())?;
            let mut d = vec![0u8; len as usize];
            client.read_exact(&mut d).await.map_err(|e| e.to_string())?;
            String::from_utf8(d).map_err(|e| e.to_string())?
        }
        _ => return Err("bad atyp".into()),
    };
    let port = client.read_u16().await.map_err(|e| e.to_string())?;
    let target = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };

    let mut upstream = match TcpStream::connect(&target).await {
        Ok(s) => s,
        Err(e) => {
            let _ = client
                .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            return Err(e.to_string());
        }
    };
    accepted_targets.lock().await.push((host, port));
    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        tokio::select! {
            _ = shutdown_rx.changed() => {}
            _ = tokio::io::copy_bidirectional(&mut client, &mut upstream) => {}
        }
    });
    Ok(())
}

fn split_connect_authority(authority: &str) -> Result<(String, u16), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, port_s) = rest
            .split_once("]:")
            .ok_or_else(|| "invalid bracketed CONNECT target".to_string())?;
        let port = port_s.parse::<u16>().map_err(|e| e.to_string())?;
        Ok((host.to_string(), port))
    } else {
        let (host, port_s) = authority
            .rsplit_once(':')
            .ok_or_else(|| "missing port in CONNECT target".to_string())?;
        let port = port_s.parse::<u16>().map_err(|e| e.to_string())?;
        Ok((host.to_string(), port))
    }
}

async fn handle_http_connect<S>(
    mut stream: S,
    credentials: Option<(String, String)>,
    accepted_targets: Arc<Mutex<Vec<(String, u16)>>>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (method, target, proxy_auth) = {
        let mut reader = BufReader::new(&mut stream);
        let mut req_line = String::new();
        reader
            .read_line(&mut req_line)
            .await
            .map_err(|e| e.to_string())?;
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();
        let mut proxy_auth: Option<String> = None;
        for _ in 0..128 {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case("proxy-authorization")
            {
                proxy_auth = Some(v.trim().to_string());
            }
        }
        (method, target, proxy_auth)
    };

    if !method.eq_ignore_ascii_case("CONNECT") || target.is_empty() {
        let _ = stream
            .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nConnection: close\r\n\r\n")
            .await;
        let _ = stream.flush().await;
        return Err("expected CONNECT".into());
    }

    if let Some((exp_u, exp_p)) = credentials {
        let expected_b64 =
            base64::engine::general_purpose::STANDARD.encode(format!("{exp_u}:{exp_p}"));
        let ok = proxy_auth.as_deref().is_some_and(|hdr| {
            hdr.strip_prefix("Basic ")
                .or_else(|| hdr.strip_prefix("basic "))
                .is_some_and(|tok| tok.trim() == expected_b64)
        });
        if !ok {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"mock\"\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = stream.flush().await;
            return Err("proxy authentication required".into());
        }
    }

    let (host, port) = match split_connect_authority(&target) {
        Ok(hp) => hp,
        Err(e) => {
            let _ = stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
                .await;
            let _ = stream.flush().await;
            return Err(e);
        }
    };
    let connect_addr = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };

    let mut upstream = match TcpStream::connect(&connect_addr).await {
        Ok(s) => s,
        Err(e) => {
            let _ = stream
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\n\r\n")
                .await;
            let _ = stream.flush().await;
            return Err(e.to_string());
        }
    };

    accepted_targets.lock().await.push((host, port));
    stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;

    tokio::spawn(async move {
        tokio::select! {
            _ = shutdown_rx.changed() => {}
            _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream) => {}
        }
    });
    Ok(())
}
