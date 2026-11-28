use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;

use tdl_testkit::{ControlServer, MockTelegramCluster};

fn parse_control_addr() -> Result<SocketAddr, String> {
    let mut args = std::env::args().skip(1);
    let mut addr: SocketAddr = "127.0.0.1:0"
        .parse()
        .map_err(|e| format!("invalid default addr: {e}"))?;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--control-addr" => {
                let raw = args
                    .next()
                    .ok_or_else(|| "--control-addr requires a <HOST:PORT> argument".to_string())?;
                addr = raw
                    .parse()
                    .map_err(|e| format!("invalid --control-addr '{raw}': {e}"))?;
            }
            "--help" | "-h" => {
                println!("Usage: tdl-mock-dc [--control-addr <IP:PORT>]");
                std::process::exit(0);
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }
    Ok(addr)
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigint = signal(SignalKind::interrupt()).ok();
        match (sigterm.as_mut(), sigint.as_mut()) {
            (Some(t), Some(i)) => {
                tokio::select! {
                    _ = t.recv() => {}
                    _ = i.recv() => {}
                }
            }
            (Some(t), None) => {
                let _ = t.recv().await;
            }
            (None, Some(i)) => {
                let _ = i.recv().await;
            }
            (None, None) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[tokio::main]
async fn main() {
    let control_addr = match parse_control_addr() {
        Ok(addr) => addr,
        Err(err) => {
            eprintln!("tdl-mock-dc: {err}");
            std::process::exit(2);
        }
    };

    let cluster = Arc::new(MockTelegramCluster::start().await);
    cluster.reset(true, true).await;

    let control = match ControlServer::start(control_addr, Arc::clone(&cluster)).await {
        Ok(srv) => srv,
        Err(err) => {
            eprintln!("tdl-mock-dc: failed to bind control server on {control_addr}: {err}");
            std::process::exit(1);
        }
    };

    let startup_json = match serde_json::to_string(&control.startup_info()) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("tdl-mock-dc: failed to serialize startup info: {err}");
            std::process::exit(1);
        }
    };

    let mut stdout = std::io::stdout().lock();
    if let Err(err) = writeln!(stdout, "{startup_json}").and_then(|()| stdout.flush()) {
        eprintln!("tdl-mock-dc: failed to write startup info: {err}");
        std::process::exit(1);
    }
    drop(stdout);

    wait_for_shutdown_signal().await;
    control.shutdown().await;
}
