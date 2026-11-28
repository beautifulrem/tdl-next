use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

/// Local mock SOCKS5 proxy server (`127.0.0.1:0`).
#[derive(Debug)]
pub struct MockSocks5Proxy {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockSocks5Proxy {
    /// Starts a mock SOCKS5 server (no-auth or username/password if `credentials` is `Some`).
    pub async fn start(credentials: Option<(String, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind socks5");
        let addr = listener.local_addr().expect("socks5 addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&connections);

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let creds = credentials.clone();
                let c = Arc::clone(&counter);
                tokio::spawn(async move {
                    if handle_socks5(stream, creds).await.is_ok() {
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });

        Self {
            addr,
            connections,
            task,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn tunneled_connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }
}

impl Drop for MockSocks5Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Local mock plain HTTP `CONNECT` proxy server (`127.0.0.1:0`).
#[derive(Debug)]
pub struct MockHttpProxy {
    addr: SocketAddr,
    connections: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockHttpProxy {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind http");
        let addr = listener.local_addr().expect("http addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&connections);

        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let c = Arc::clone(&counter);
                tokio::spawn(async move {
                    if handle_http_connect(stream).await.is_ok() {
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });

        Self {
            addr,
            connections,
            task,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn tunneled_connections(&self) -> usize {
        self.connections.load(Ordering::Relaxed)
    }
}

impl Drop for MockHttpProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Local mock HTTPS `CONNECT` proxy server (`127.0.0.1:0`) using an `rcgen` TLS certificate.
#[derive(Debug)]
pub struct MockHttpsProxy {
    addr: SocketAddr,
    ca_cert_pem: Vec<u8>,
    connections: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl MockHttpsProxy {
    pub async fn start() -> Self {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["localhost".to_string(), "127.0.0.1".to_string()])
                .expect("rcgen cert");
        let b64 = base64::engine::general_purpose::STANDARD.encode(cert.der().as_ref());
        let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
        for chunk in b64.as_bytes().chunks(64) {
            pem.push_str(std::str::from_utf8(chunk).unwrap_or_default());
            pem.push('\n');
        }
        pem.push_str("-----END CERTIFICATE-----\n");
        let ca_cert_pem = pem.into_bytes();
        let cert_der = CertificateDer::from(cert.der().to_vec());
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));

        let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("tls versions")
        .with_no_client_auth()
        .with_single_cert(vec![cert_der], key_der)
        .expect("tls server config");

        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind https");
        let addr = listener.local_addr().expect("https addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&connections);

        let task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acc = acceptor.clone();
                let c = Arc::clone(&counter);
                tokio::spawn(async move {
                    if let Ok(tls) = acc.accept(tcp).await
                        && handle_http_connect(tls).await.is_ok()
                    {
                        c.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
        });

        Self {
            addr,
            ca_cert_pem,
            connections,
            task,
        }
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
}

impl Drop for MockHttpsProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_socks5(
    mut client: TcpStream,
    credentials: Option<(String, String)>,
) -> Result<(), String> {
    let mut hdr = [0u8; 2];
    client
        .read_exact(&mut hdr)
        .await
        .map_err(|e| e.to_string())?;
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
            if u != exp_u.as_bytes() || p != exp_p.as_bytes() {
                let _ = client.write_all(&[0x01, 0x01]).await;
                return Err("bad socks5 credentials".into());
            }
            client
                .write_all(&[0x01, 0x00])
                .await
                .map_err(|e| e.to_string())?;
        }
        None => {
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

    let mut upstream = TcpStream::connect(&target)
        .await
        .map_err(|e| e.to_string())?;
    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    });
    Ok(())
}

async fn handle_http_connect<S>(mut stream: S) -> Result<(), String>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let target = {
        let mut reader = BufReader::new(&mut stream);
        let mut req_line = String::new();
        reader
            .read_line(&mut req_line)
            .await
            .map_err(|e| e.to_string())?;
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or_default();
        let target = parts.next().unwrap_or_default().to_string();
        if method != "CONNECT" || target.is_empty() {
            return Err("expected CONNECT".into());
        }
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| e.to_string())?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
        }
        target
    };

    let mut upstream = TcpStream::connect(&target)
        .await
        .map_err(|e| e.to_string())?;
    stream
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await
        .map_err(|e| e.to_string())?;
    stream.flush().await.map_err(|e| e.to_string())?;

    tokio::spawn(async move {
        let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
    });
    Ok(())
}
