use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use grammers_tl_types::{self as tl, Identifiable};
use http::{Response, StatusCode};
use http_body_util::Full;
use hyper::body::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::mock_dc::{GenericFaultAction, GenericFaultRule, MockTelegramCluster};

use super::{bad_request, json_resp, parse_json_value_or_empty_obj, parse_optional_json};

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
        cluster
            .faults
            .update(|f| {
                f.generic_rules.push(rule);
            })
            .await;
        return json_resp(StatusCode::OK, &json!({ "ok": true }));
    }

    if let Some(fault_type) = map.get("type").and_then(Value::as_str) {
        return apply_named_fault(fault_type, map, cluster).await;
    }

    let mut parsed_expired_refs = Vec::new();
    if let Some(arr) = map.get("expired_file_refs_b64").and_then(Value::as_array) {
        for item in arr {
            let Some(b64) = item.as_str() else {
                return bad_request("expired_file_refs_b64 items must be strings".to_string());
            };
            match STANDARD.decode(b64) {
                Ok(v) => parsed_expired_refs.push(v),
                Err(e) => return bad_request(format!("invalid expired_file_refs_b64: {e}")),
            }
        }
    }

    cluster
        .faults
        .update(|f| {
            if let Some(ms) = map.get("chunk_delay_ms").and_then(Value::as_u64) {
                f.chunk_delay = Some(Duration::from_millis(ms));
            }
            if let Some(ms) = map.get("upload_delay_ms").and_then(Value::as_u64) {
                f.upload_delay = Some(Duration::from_millis(ms));
            }
            if let Some(m) = map.get("migrate_file_to_dc").and_then(Value::as_object) {
                for (k, v) in m {
                    if let (Ok(fid), Some(dc)) = (k.parse::<i64>(), v.as_i64()) {
                        f.migrate_file_to_dc.insert(fid, dc as i32);
                    }
                }
            }
            for r in parsed_expired_refs {
                f.expired_file_refs.insert(r);
            }
            if let Some(arr) = map.get("expired_peer_photos").and_then(Value::as_array) {
                for item in arr {
                    if let Some(id) = item.as_i64() {
                        f.expired_peer_photos.insert(id);
                    }
                }
            }
            if let Some(arr) = map.get("cdn_redirect_files").and_then(Value::as_array) {
                for item in arr {
                    if let Some(fid) = item.as_i64() {
                        f.cdn_redirect_files.insert(fid);
                    }
                }
            }
            if let Some(arr) = map.get("tamper_cdn_offsets").and_then(Value::as_array) {
                for item in arr {
                    if let Some(off) = item.as_i64() {
                        f.tamper_cdn_offsets.insert(off);
                    }
                }
            }
            if let Some(m) = map.get("truncate_cdn_offsets").and_then(Value::as_object) {
                for (k, v) in m {
                    if let (Ok(off), Some(len)) = (k.parse::<i64>(), v.as_u64()) {
                        f.truncate_cdn_offsets.insert(off, len as usize);
                    }
                }
            }
            if let Some(v) = map.get("omit_cdn_hashes").and_then(Value::as_bool) {
                f.omit_cdn_hashes = v;
            }
            if let Some(v) = map
                .get("partial_cdn_hashes_max_blocks")
                .and_then(Value::as_u64)
            {
                f.partial_cdn_hashes_max_blocks = Some(v as usize);
            }
            if let Some(v) = map
                .get("omit_cdn_hashes_from_offset")
                .and_then(Value::as_i64)
            {
                f.omit_cdn_hashes_from_offset = Some(v);
            }
            if let Some(v) = map.get("require_reupload_once").and_then(Value::as_bool) {
                f.require_reupload_once = v;
            }
            if let Some(v) = map.get("evict_cdn_auth_key_once").and_then(Value::as_bool) {
                f.evict_cdn_auth_key_once = v;
            }
            if let Some(v) = map.get("non_static_dc_options").and_then(Value::as_bool) {
                f.non_static_dc_options = v;
            }
            if let Some(v) = map.get("chat_forwards_restricted").and_then(Value::as_bool) {
                f.chat_forwards_restricted = v;
            }
            if let Some(v) = map.get("drop_author_forbidden").and_then(Value::as_bool) {
                f.drop_author_forbidden = v;
            }
            if let Some(v) = map.get("chat_write_forbidden").and_then(Value::as_bool) {
                f.chat_write_forbidden = v;
            }
            if let Some(arr) = map
                .get("chat_write_forbidden_peers")
                .and_then(Value::as_array)
            {
                for item in arr {
                    if let Some(id) = item.as_i64() {
                        f.chat_write_forbidden_peers.insert(id);
                    }
                }
            }
            if let Some(arr) = map
                .get("chat_admin_required_filters")
                .and_then(Value::as_array)
            {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        f.chat_admin_required_filters.insert(s.to_string());
                    }
                }
            }
            if let Some(v) = map.get("next_takeout_init_delay").and_then(Value::as_u64) {
                f.next_takeout_init_delay = Some(v as u32);
            }
            if let Some(v) = map.get("next_slowmode_wait").and_then(Value::as_u64) {
                f.next_slowmode_wait = Some(v as u32);
            }
            if let Some(v) = map
                .get("drop_tcp_after_get_file_requests")
                .and_then(Value::as_u64)
            {
                f.drop_tcp_after_get_file_requests = Some(v as usize);
            }
            if let Some(v) = map
                .get("drop_tcp_after_save_part_requests")
                .and_then(Value::as_u64)
            {
                f.drop_tcp_after_save_part_requests = Some(v as usize);
            }
            if let Some(ms) = map.get("stall_next_get_file_ms").and_then(Value::as_u64) {
                f.stall_next_get_file = Some(Duration::from_millis(ms));
            }
            if let Some(ms) = map
                .get("stall_next_cdn_get_file_ms")
                .and_then(Value::as_u64)
            {
                f.stall_next_cdn_get_file = Some(Duration::from_millis(ms));
            }
            if let Some(fw) = map.get("next_flood_wait").and_then(Value::as_object) {
                let secs = fw.get("seconds").and_then(Value::as_u64).unwrap_or(1) as u32;
                let premium = fw.get("premium").and_then(Value::as_bool).unwrap_or(false);
                f.next_flood_wait = Some((secs, premium));
            }
        })
        .await;

    json_resp(StatusCode::OK, &json!({ "ok": true }))
}

async fn apply_named_fault(
    fault_type: &str,
    map: &serde_json::Map<String, Value>,
    cluster: &MockTelegramCluster,
) -> Response<Full<Bytes>> {
    let remaining = match parse_positive_remaining(map.get("times")) {
        Ok(r) => r,
        Err(e) => return bad_request(e),
    };
    let dc_id = map.get("dc_id").and_then(Value::as_i64).map(|n| n as i32);
    let file_id = match parse_optional_file_id(map.get("file_id")) {
        Ok(fid) => fid,
        Err(e) => return bad_request(e),
    };

    let default_rpc = |fallback: &str| {
        map.get("rpc_name")
            .and_then(Value::as_str)
            .unwrap_or(fallback)
            .to_string()
    };

    match fault_type {
        "flood_wait" | "flood_premium_wait" => {
            let secs = map.get("seconds").and_then(Value::as_u64).unwrap_or(1);
            let msg = if fault_type == "flood_premium_wait" {
                format!("FLOOD_PREMIUM_WAIT_{secs}")
            } else {
                format!("FLOOD_WAIT_{secs}")
            };
            push_generic_rule(
                cluster,
                GenericFaultRule {
                    rpc_name: default_rpc("upload.getFile"),
                    dc_id,
                    file_id,
                    participant_filter: None,
                    action: GenericFaultAction::RpcError,
                    remaining,
                    code: 420,
                    message: msg,
                    stall_ms: 0,
                    then_rules: Vec::new(),
                },
            )
            .await;
        }
        "stall" => {
            push_generic_rule(
                cluster,
                GenericFaultRule {
                    rpc_name: default_rpc("upload.getFile"),
                    dc_id,
                    file_id,
                    participant_filter: None,
                    action: GenericFaultAction::Stall,
                    remaining,
                    code: 420,
                    message: String::new(),
                    stall_ms: extract_stall_ms(map),
                    then_rules: Vec::new(),
                },
            )
            .await;
        }
        "tcp_reset" => {
            push_generic_rule(
                cluster,
                GenericFaultRule {
                    rpc_name: default_rpc("upload.getFile"),
                    dc_id,
                    file_id,
                    participant_filter: None,
                    action: GenericFaultAction::TcpReset,
                    remaining,
                    code: 0,
                    message: String::new(),
                    stall_ms: 0,
                    then_rules: Vec::new(),
                },
            )
            .await;
        }
        "file_migrate" => {
            let target_dc = map.get("target_dc").and_then(Value::as_i64).unwrap_or(2) as i32;
            push_generic_rule(
                cluster,
                GenericFaultRule {
                    rpc_name: default_rpc("upload.getFile"),
                    dc_id,
                    file_id,
                    participant_filter: None,
                    action: GenericFaultAction::RpcError,
                    remaining,
                    code: 303,
                    message: format!("FILE_MIGRATE_{target_dc}"),
                    stall_ms: 0,
                    then_rules: Vec::new(),
                },
            )
            .await;
        }
        "file_reference_expired" => {
            push_generic_rule(
                cluster,
                GenericFaultRule {
                    rpc_name: default_rpc("upload.getFile"),
                    dc_id,
                    file_id,
                    participant_filter: None,
                    action: GenericFaultAction::RpcError,
                    remaining,
                    code: 400,
                    message: "FILE_REFERENCE_EXPIRED".to_string(),
                    stall_ms: 0,
                    then_rules: Vec::new(),
                },
            )
            .await;
        }
        "cdn_reupload_needed" => {
            push_generic_rule(
                cluster,
                GenericFaultRule {
                    rpc_name: default_rpc("upload.getCdnFile"),
                    dc_id,
                    file_id,
                    participant_filter: None,
                    action: GenericFaultAction::CdnReuploadNeeded,
                    remaining,
                    code: 0,
                    message: String::new(),
                    stall_ms: 0,
                    then_rules: Vec::new(),
                },
            )
            .await;
        }
        "takeout_init_delay" => {
            let secs = map.get("seconds").and_then(Value::as_u64).unwrap_or(1);
            push_generic_rule(
                cluster,
                GenericFaultRule {
                    rpc_name: "account.initTakeoutSession".to_string(),
                    dc_id,
                    file_id,
                    participant_filter: None,
                    action: GenericFaultAction::RpcError,
                    remaining,
                    code: 420,
                    message: format!("TAKEOUT_INIT_DELAY_{secs}"),
                    stall_ms: 0,
                    then_rules: Vec::new(),
                },
            )
            .await;
        }
        "chat_admin_required" => {
            let pf = normalize_participant_filter(
                map.get("participant_filter")
                    .or_else(|| map.get("participant_filters"))
                    .or_else(|| map.get("filters")),
            )
            .unwrap_or_else(|| "admins,kicked,banned".to_string());
            push_generic_rule(
                cluster,
                GenericFaultRule {
                    rpc_name: "channels.getParticipants".to_string(),
                    dc_id,
                    file_id,
                    participant_filter: Some(pf),
                    action: GenericFaultAction::RpcError,
                    remaining,
                    code: 403,
                    message: "CHAT_ADMIN_REQUIRED".to_string(),
                    stall_ms: 0,
                    then_rules: Vec::new(),
                },
            )
            .await;
        }
        "chat_forwards_restricted" => {
            cluster
                .faults
                .update(|f| f.chat_forwards_restricted = true)
                .await;
        }
        "drop_author_forbidden" => {
            cluster
                .faults
                .update(|f| f.drop_author_forbidden = true)
                .await;
        }
        "chat_write_forbidden" => {
            cluster
                .faults
                .update(|f| f.chat_write_forbidden = true)
                .await;
        }
        "slowmode_wait" => {
            let secs = map.get("seconds").and_then(Value::as_u64).unwrap_or(1) as u32;
            cluster
                .faults
                .update(|f| f.next_slowmode_wait = Some(secs))
                .await;
        }
        "tamper_cdn_offsets" => {
            if let Some(arr) = map.get("offsets").and_then(Value::as_array) {
                cluster
                    .faults
                    .update(|f| {
                        for item in arr {
                            if let Some(off) = item.as_i64() {
                                f.tamper_cdn_offsets.insert(off);
                            }
                        }
                    })
                    .await;
            }
        }
        other => return bad_request(format!("unknown fault type: {other}")),
    }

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
