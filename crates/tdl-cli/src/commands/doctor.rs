use std::sync::Arc;
use std::sync::atomic::AtomicI32;
use std::time::Duration;

use serde::Serialize;
use tdl_core::AppConfig;
use tdl_engine::{
    CancelToken, DoctorReport, EngineHandle, doctor_preflight_diagnostics, format_doctor_table,
};
use tokio::net::TcpStream;

use crate::cancel::{OnCancel, cancel_error};
use crate::cli::DoctorArgs;
use crate::commands::run_session;
use crate::config::BootstrapPreset;
use crate::exit_code::{CliError, CliExit};
use crate::output::{OutputConfig, write_json, write_stdout_line};
use crate::style::{Ink, Paint};

#[derive(Debug, Serialize)]
struct EndpointProbe {
    target: String,
    reachable: bool,
    error: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct NetworkProbeSummary {
    mtproto_endpoint: Option<EndpointProbe>,
    proxy_endpoint: Option<EndpointProbe>,
}

async fn probe_tcp(
    target: &str,
    cancel: &CancelToken,
    sig_num: &AtomicI32,
) -> Result<EndpointProbe, CliError> {
    let error = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(cancel_error(sig_num)),
        res = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect(target)) => match res {
            Ok(Ok(_)) => None,
            Ok(Err(err)) => Some(format!("unreachable: {err}")),
            Err(_) => Some("unreachable: connection timed out".to_string()),
        },
    };
    Ok(EndpointProbe {
        target: target.to_string(),
        reachable: error.is_none(),
        error,
    })
}

async fn collect_diagnostics(
    engine: &EngineHandle,
    app: &AppConfig,
    ntp_probe: Option<&str>,
    cancel: &CancelToken,
    local_sig: &AtomicI32,
) -> Result<(DoctorReport, NetworkProbeSummary), CliError> {
    let mut report = OnCancel::Drop
        .run(cancel, local_sig, engine.doctor_diagnostics(ntp_probe))
        .await?;

    // Probe only the configured route. A direct connection uses the home DC by default.
    let mut probes = NetworkProbeSummary::default();
    let (target, endpoint) = if let Some((host, port)) = app.proxy.host_port() {
        (
            tdl_protocol::format_authority(host, port),
            &mut probes.proxy_endpoint,
        )
    } else {
        let address = match app.mtproto_endpoint {
            Some(addr) => Some(addr),
            None => tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(cancel_error(local_sig)),
                res = engine.home_dc_address() => res,
            },
        };
        let Some(addr) = address else {
            return Ok((report, probes));
        };
        (addr.to_string(), &mut probes.mtproto_endpoint)
    };
    let probe = probe_tcp(&target, cancel, local_sig).await?;
    report.healthy &= probe.reachable;
    *endpoint = Some(probe);
    Ok((report, probes))
}

fn append_probe_line(text: &mut String, label: &str, probe: Option<&EndpointProbe>) {
    if let Some(ep) = probe {
        text.push_str(&format!(
            "\nReach {label}: {} reachable={}{}",
            tdl_core::text::sanitize_single_line(&ep.target),
            ep.reachable,
            ep.error
                .as_deref()
                .map(|e| format!(" ({})", tdl_core::text::sanitize_single_line(e)))
                .unwrap_or_default()
        ));
    }
}

fn render_doctor_text(
    report: &DoctorReport,
    probe_summary: &NetworkProbeSummary,
    output: &OutputConfig,
) -> String {
    let mut text = format_doctor_table(report);
    append_probe_line(
        &mut text,
        "MTProto",
        probe_summary.mtproto_endpoint.as_ref(),
    );
    append_probe_line(&mut text, "proxy", probe_summary.proxy_endpoint.as_ref());

    let paint = Paint::stdout(output);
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
    paint.fields(&text)
}

pub(super) async fn run(
    args: DoctorArgs,
    app: AppConfig,
    output: OutputConfig,
    sig_num: Arc<AtomicI32>,
) -> Result<CliExit, CliError> {
    let configured_ntp = app.ntp_server.clone();
    let (mut report, probe_summary) =
        if let Some(preflight_report) = doctor_preflight_diagnostics(&app).await? {
            (preflight_report, NetworkProbeSummary::default())
        } else {
            run_session(
                app,
                BootstrapPreset::Inspect,
                sig_num,
                |engine, boot_app, cancel, local_sig| async move {
                    collect_diagnostics(
                        &engine,
                        &boot_app,
                        args.ntp_probe.as_deref(),
                        &cancel,
                        &local_sig,
                    )
                    .await
                },
            )
            .await?
        };
    if report.config.ntp_server.is_none()
        && let Some(server) = configured_ntp
    {
        report.config.ntp_server = Some(server.clone());
        report.ntp.configured_server = Some(server);
    }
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

    write_stdout_line(&render_doctor_text(&report, &probe_summary, &output))?;
    Ok(exit)
}
