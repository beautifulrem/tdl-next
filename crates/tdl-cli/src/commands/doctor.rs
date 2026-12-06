use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::time::Duration;

use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::{CancelToken, format_doctor_table};
use tdl_protocol::ProxyConfig;
use tokio::net::TcpStream;

use crate::cli::DoctorArgs;
use crate::commands::{cancel_error, run_cancellable, shutdown_after_run, spawn_cancel_watcher};
use crate::config::{BootstrapPreset, bootstrap};
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stdout_line};
use crate::style::{Ink, Paint};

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

async fn probe_tcp(
    target: &str,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<EndpointProbe, CliError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(cancel_error(sig_num)),
        res = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(target)) => Ok(match res {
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
        }),
    }
}

pub async fn run(
    args: DoctorArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let cancel = CancelToken::new();
    let (local_sig, _guard) = spawn_cancel_watcher(cancel.clone(), sig_num);
    let boot = bootstrap(app.clone(), BootstrapPreset::Inspect, &cancel, &local_sig).await?;

    let diag_res: Result<(tdl_engine::DoctorReport, NetworkProbeSummary), CliError> = async {
        let mut report = run_cancellable(
            &cancel,
            &local_sig,
            boot.engine.doctor_diagnostics(args.ntp_probe.as_deref()),
        )
        .await?;

        // Without a proxy, probe the home DC itself so an unreachable network is not
        // reported as healthy; behind a proxy the proxy probe below stands in for it.
        let mtproto_target = match (boot.app.mtproto_endpoint, &boot.app.proxy) {
            (Some(addr), _) => Some(addr),
            (None, ProxyConfig::Direct) => {
                let backend = boot.engine.backend();
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(cancel_error(&local_sig)),
                    res = backend.dc_options() => res
                        .ok()
                        .and_then(|table| table.primary_addr(backend.home_dc(), false)),
                }
            }
            (None, _) => None,
        };
        let mtproto_probe = match mtproto_target {
            Some(addr) => Some(probe_tcp(&addr.to_string(), &cancel, &local_sig).await?),
            None => None,
        };

        let proxy_probe = match &boot.app.proxy {
            ProxyConfig::Direct => None,
            ProxyConfig::Socks5 { host, port, .. }
            | ProxyConfig::HttpConnect { host, port, .. } => {
                let target = if let Ok(ip) = host.parse::<std::net::IpAddr>() {
                    SocketAddr::new(ip, *port).to_string()
                } else {
                    format!("{host}:{port}")
                };
                Some(probe_tcp(&target, &cancel, &local_sig).await?)
            }
        };

        if mtproto_probe.as_ref().is_some_and(|p| !p.reachable)
            || proxy_probe.as_ref().is_some_and(|p| !p.reachable)
        {
            report.healthy = false;
        }

        Ok((
            report,
            NetworkProbeSummary {
                mtproto_endpoint: mtproto_probe,
                proxy_endpoint: proxy_probe,
            },
        ))
    }
    .await;

    let (report, probe_summary) = shutdown_after_run(boot, &local_sig, diag_res).await?;
    let exit = if args.strict && !report.healthy {
        CliExit::General
    } else {
        CliExit::Ok
    };

    if output.json || output.jsonl {
        let mut val = serde_json::to_value(&report)
            .map_err(|e| CliError::General(format!("failed to serialize doctor JSON: {e}")))?;
        if let Some(obj) = val.as_object_mut() {
            let probe_val = serde_json::to_value(&probe_summary)
                .map_err(|e| CliError::General(format!("failed to serialize probe JSON: {e}")))?;
            obj.insert("network_probe".to_string(), probe_val);
        }
        write_json(&output, &val)?;
        return Ok(exit);
    }

    let mut text = format_doctor_table(&report);
    if let Some(ref ep) = probe_summary.mtproto_endpoint {
        text.push_str(&format!(
            "\nReach MTProto: {} reachable={}{}",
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
            "\nReach proxy: {} reachable={}{}",
            pp.target,
            pp.reachable,
            pp.error
                .as_ref()
                .map(|e| format!(" ({e})"))
                .unwrap_or_default()
        ));
    }
    let paint = Paint::stdout(&output);
    if paint.color {
        let status = if report.healthy {
            paint.ink("✓ healthy", Ink::Ok)
        } else {
            paint.ink("! needs attention", Ink::Warn)
        };
        text = text
            .replacen(
                &format!("TDL Next Doctor v{}", report.version),
                &format!(
                    "{} doctor {}",
                    paint.word(tdl_core::brand::WORDMARK),
                    paint.ink(&format!("v{}", report.version), Ink::Dim)
                ),
                1,
            )
            .replacen("Status: OK", &format!("Status: {status}"), 1)
            .replacen("Status: WARN", &format!("Status: {status}"), 1);
    }
    write_stdout_line(&paint.fields(&text))?;
    Ok(exit)
}
