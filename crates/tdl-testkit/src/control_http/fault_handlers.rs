use grammers_tl_types::{self as tl, Identifiable};
use http::{Response, StatusCode};
use http_body_util::Full;
use hyper::body::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::mock_dc::{GenericFaultAction, GenericFaultRule, MockTelegramCluster};

use super::{bad_request, json_resp, parse_json_value_or_empty_obj, parse_optional_json};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FaultPatchRequest {
    partial_cdn_hashes_max_blocks: usize,
}

pub(super) async fn handle_faults_add(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let obj = match parse_json_value_or_empty_obj(bytes) {
        Ok(v) => v,
        Err(e) => return bad_request(e),
    };
    let Some(map) = obj.as_object() else {
        return bad_request("expected JSON object".to_string());
    };

    if map.contains_key("rpc_name") {
        let rule = match parse_generic_rule(&obj) {
            Ok(r) => r,
            Err(e) => return bad_request(e),
        };
        push_generic_rule(cluster, rule).await;
        return json_resp(StatusCode::OK, &json!({ "ok": true }));
    }

    let patch: FaultPatchRequest = match serde_json::from_value(obj) {
        Ok(p) => p,
        Err(e) => return bad_request(format!("invalid fault patch: {e}")),
    };

    cluster
        .faults
        .update(|f| {
            f.partial_cdn_hashes_max_blocks = Some(patch.partial_cdn_hashes_max_blocks);
        })
        .await;

    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

async fn push_generic_rule(cluster: &MockTelegramCluster, rule: GenericFaultRule) {
    cluster
        .faults
        .update(|f| {
            f.generic_rules.push(rule);
        })
        .await;
}

fn parse_positive_remaining(val: Option<&Value>) -> Result<Option<usize>, String> {
    match val {
        None => Ok(Some(1)),
        Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                format!("invalid remaining value: expected positive integer or null, got {v}")
            })?;
            if n == 0 {
                return Err("invalid remaining value: must be >= 1 or null".to_string());
            }
            Ok(Some(n as usize))
        }
    }
}

fn parse_optional_file_id(val: Option<&Value>) -> Result<Option<i64>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_i64()
            .map(Some)
            .ok_or_else(|| format!("invalid file_id: expected integer or null, got {v}")),
    }
}

fn parse_generic_rule(val: &Value) -> Result<GenericFaultRule, String> {
    let Some(map) = val.as_object() else {
        return Err("rule must be a JSON object".to_string());
    };
    let rpc_name = map
        .get("rpc_name")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing rpc_name".to_string())?
        .to_string();
    let action_str = map
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("rpc_error");
    let action = match action_str {
        "rpc_error" | "RpcError" => GenericFaultAction::RpcError,
        "tcp_reset" | "TcpReset" => GenericFaultAction::TcpReset,
        "stall" | "Stall" => GenericFaultAction::Stall,
        "cdn_reupload_needed" | "CdnReuploadNeeded" => GenericFaultAction::CdnReuploadNeeded,
        "pass" | "Pass" => GenericFaultAction::Pass,
        other => return Err(format!("unknown action: {other}")),
    };
    let dc_id = map.get("dc_id").and_then(Value::as_i64).map(|n| n as i32);
    let file_id = parse_optional_file_id(map.get("file_id"))?;
    let participant_filter = normalize_participant_filter(
        map.get("participant_filter")
            .or_else(|| map.get("participant_filters")),
    );
    let remaining = parse_positive_remaining(map.get("remaining"))?;
    let code = map
        .get("code")
        .or_else(|| map.get("error_code"))
        .and_then(Value::as_i64)
        .unwrap_or(420) as i32;
    let message = map
        .get("message")
        .or_else(|| map.get("error_message"))
        .and_then(Value::as_str)
        .unwrap_or(if action == GenericFaultAction::Pass {
            ""
        } else {
            "FLOOD_WAIT_1"
        })
        .to_string();
    let stall_ms = extract_stall_ms(map);
    let mut then_rules = Vec::new();
    if let Some(arr) = map.get("then_rules").and_then(Value::as_array) {
        for item in arr {
            then_rules.push(parse_generic_rule(item)?);
        }
    }
    Ok(GenericFaultRule {
        rpc_name,
        dc_id,
        file_id,
        participant_filter,
        action,
        remaining,
        code,
        message,
        stall_ms,
        then_rules,
    })
}

fn extract_stall_ms(map: &serde_json::Map<String, Value>) -> u64 {
    if let Some(ms) = map.get("stall_ms").and_then(Value::as_u64) {
        return ms;
    }
    if let Some(secs) = map.get("stall_seconds").and_then(Value::as_f64) {
        return (secs.max(0.0) * 1000.0).round() as u64;
    }
    0
}

fn normalize_participant_filter_str(s: &str) -> String {
    if let Some(hex_str) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))
        && let Ok(cid) = u32::from_str_radix(hex_str, 16)
        && let Some(name) = map_filter_cid(cid)
    {
        return name.to_string();
    }
    if let Ok(cid) = s.parse::<u32>()
        && let Some(name) = map_filter_cid(cid)
    {
        return name.to_string();
    }
    s.to_string()
}

fn normalize_participant_filter(val: Option<&Value>) -> Option<String> {
    let v = val?;
    match v {
        Value::Null => None,
        Value::String(s) => {
            let parts: Vec<String> = s
                .split(',')
                .map(|part| normalize_participant_filter_str(part.trim()))
                .filter(|part| !part.is_empty())
                .collect();
            (!parts.is_empty()).then(|| parts.join(","))
        }
        Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|item| {
                    if let Some(s) = item.as_str() {
                        Some(normalize_participant_filter_str(s.trim()))
                    } else if let Some(cid) = item.as_u64() {
                        map_filter_cid(cid as u32).map(ToString::to_string)
                    } else {
                        None
                    }
                })
                .collect();
            (!parts.is_empty()).then(|| parts.join(","))
        }
        Value::Number(n) => n
            .as_u64()
            .and_then(|cid| map_filter_cid(cid as u32))
            .map(ToString::to_string),
        _ => None,
    }
}

fn map_filter_cid(cid: u32) -> Option<&'static str> {
    if cid == tl::types::ChannelParticipantsAdmins::CONSTRUCTOR_ID {
        Some("admins")
    } else if cid == tl::types::ChannelParticipantsKicked::CONSTRUCTOR_ID {
        Some("kicked")
    } else if cid == tl::types::ChannelParticipantsBanned::CONSTRUCTOR_ID {
        Some("banned")
    } else if cid == tl::types::ChannelParticipantsBots::CONSTRUCTOR_ID {
        Some("bots")
    } else if cid == tl::types::ChannelParticipantsSearch::CONSTRUCTOR_ID || cid == 0x0656_ac47 {
        Some("search")
    } else if cid == tl::types::ChannelParticipantsContacts::CONSTRUCTOR_ID {
        Some("contacts")
    } else if cid == tl::types::ChannelParticipantsMentions::CONSTRUCTOR_ID {
        Some("mentions")
    } else if cid == tl::types::ChannelParticipantsRecent::CONSTRUCTOR_ID {
        Some("recent")
    } else {
        None
    }
}

#[derive(Debug, Default, Deserialize)]
struct ClearFaultsRequest {
    clear_history: Option<bool>,
}

pub(super) async fn handle_faults_clear(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: ClearFaultsRequest = match parse_optional_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    cluster
        .faults
        .clear_rules(req.clear_history.unwrap_or(false))
        .await;
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

#[derive(Debug, Default, Deserialize)]
struct ClearSentRequest {
    kind: Option<String>,
}

pub(super) async fn handle_sent_clear(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let req: ClearSentRequest = match parse_optional_json(bytes) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    match req.kind.as_deref().unwrap_or("all") {
        "all" => cluster.clear_sent_records_kind(true, true).await,
        "sent" | "sent_media" => cluster.clear_sent_records_kind(true, false).await,
        "forwarded" => cluster.clear_sent_records_kind(false, true).await,
        other => return bad_request(format!("unknown sent clear kind: {other}")),
    }
    json_resp(StatusCode::OK, &json!({ "ok": true }))
}
