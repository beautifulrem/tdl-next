use std::net::SocketAddr;
use std::time::Duration;

use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::format_doctor_table;
use tdl_protocol::ProxyConfig;
use tokio::net::TcpStream;

use crate::cli::DoctorArgs;
use crate::config::{BootstrapMode, bootstrap_engine_with_reconcile};
use crate::exit_code::{CliError, CliExit};
use crate::output::{
    OutputConfig, write_stdout_json_pretty, write_stdout_jsonl_item, write_stdout_line,
};

#[derive(Debug, Serialize)]
struct EndpointProbe {
    target: String,
    reachable: bool,
    error: Option<String>,
}

#[derive(Debug, Serialize)]
struct NetworkProbeSummary {
    mtproto_endpoint: Option<EndpointProbe>,
    proxy_endpoint: Option<EndpointProbe>,
}

async fn probe_tcp(target: &str) -> EndpointProbe {
    match tokio::time::timeout(Duration::from_millis(350), TcpStream::connect(target)).await {
        Ok(Ok(_stream)) => EndpointProbe {
            target: target.to_string(),
            reachable: true,
            error: None,
        },
        Ok(Err(err)) => EndpointProbe {
            target: target.to_string(),
            reachable: false,
            error: Some(format!("unreachable: {err}")),
        },
        Err(_) => EndpointProbe {
            target: target.to_string(),
            reachable: false,
            error: Some("unreachable: connection timed out".to_string()),
        },
    }
}

pub async fn run(
    args: DoctorArgs,
    app: AppConfig,
    output: OutputConfig,
) -> Result<CliExit, CliError> {
    let skip_ntp_sync = true;
    let boot = bootstrap_engine_with_reconcile(
        app.clone(),
        BootstrapMode::AllowUnauthenticated,
        skip_ntp_sync,
        false,
    )
    .await?;
    let mut report = boot
        .engine
        .doctor_diagnostics(args.ntp_probe.as_deref())
        .await?;

    let mtproto_probe = match boot.app.mtproto_endpoint {
        Some(addr) => Some(probe_tcp(&addr.to_string()).await),
        None => None,
    };

    let proxy_probe = match &boot.app.proxy {
        ProxyConfig::Direct => None,
        ProxyConfig::Socks5 { host, port, .. } | ProxyConfig::HttpConnect { host, port, .. } => {
            let target = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
                SocketAddr::new(ip, *port).to_string()
            } else {
                format!("{host}:{port}")
            };
            Some(probe_tcp(&target).await)
        }
    };

    if mtproto_probe.as_ref().is_some_and(|p| !p.reachable)
        || proxy_probe.as_ref().is_some_and(|p| !p.reachable)
    {
        report.healthy = false;
    }

    let probe_summary = NetworkProbeSummary {
        mtproto_endpoint: mtproto_probe,
        proxy_endpoint: proxy_probe,
    };

    boot.shutdown().await?;

    if output.json || output.jsonl {
        let mut val = serde_json::to_value(&report)
            .map_err(|e| CliError::General(format!("failed to serialize doctor JSON: {e}")))?;
        if let Some(obj) = val.as_object_mut() {
            let probe_val = serde_json::to_value(&probe_summary)
                .map_err(|e| CliError::General(format!("failed to serialize probe JSON: {e}")))?;
            obj.insert("network_probe".to_string(), probe_val);
        }
        if output.json {
            write_stdout_json_pretty(&val)?;
        } else {
            write_stdout_jsonl_item(&val)?;
        }
        return Ok(CliExit::Ok);
    }

    let mut text = format_doctor_table(&report);
    if let Some(ref ep) = probe_summary.mtproto_endpoint {
        text.push_str(&format!(
            "\nMTProto Endpoint ({}): reachable={}{}",
            ep.target,
            ep.reachable,
            ep.error
                .as_ref()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default()
        ));
    }
    if let Some(ref pp) = probe_summary.proxy_endpoint {
        text.push_str(&format!(
            "\nProxy Endpoint ({}): reachable={}{}",
            pp.target,
            pp.reachable,
            pp.error
                .as_ref()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default()
        ));
    }
    write_stdout_line(&text)?;
    Ok(CliExit::Ok)
}
