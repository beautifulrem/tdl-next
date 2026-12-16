use grammers_tl_types::{self as tl, Identifiable};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::mock_dc::{GenericFaultAction, GenericFaultRule, MockTelegramCluster};

use super::{ControlError::BadRequest, ControlResult, parse_json_object, parse_optional_json};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FaultPatchRequest {
    partial_cdn_hashes_max_blocks: usize,
}

pub(super) async fn handle_faults_add(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> ControlResult {
    let obj = Value::Object(parse_json_object(bytes)?);
    if obj.get("rpc_name").is_some() {
        let rule = parse_generic_rule(&obj)?;
        cluster.faults.update(|f| f.generic_rules.push(rule)).await;
        return Ok(json!({ "ok": true }));
    }

    let patch: FaultPatchRequest =
        serde_json::from_value(obj).map_err(|e| format!("invalid fault patch: {e}"))?;

    cluster
        .faults
        .update(|f| {
            f.partial_cdn_hashes_max_blocks = Some(patch.partial_cdn_hashes_max_blocks);
        })
        .await;

    Ok(json!({ "ok": true }))
}

fn parse_generic_rule(val: &Value) -> Result<GenericFaultRule, String> {
    let Some(map) = val.as_object() else {
        return Err("rule must be a JSON object".to_string());
    };
    let rpc_name = val["rpc_name"]
        .as_str()
        .ok_or_else(|| "missing rpc_name".to_string())?;
    let action = Option::<GenericFaultAction>::deserialize(&val["action"])
        .map_err(|e| format!("invalid action: {e}"))?
        .unwrap_or(GenericFaultAction::RpcError);
    let mut rule = GenericFaultRule::new(rpc_name, action);
    rule.dc_id = Option::deserialize(&val["dc_id"]).map_err(|e| format!("invalid dc_id: {e}"))?;
    rule.file_id =
        Option::deserialize(&val["file_id"]).map_err(|e| format!("invalid file_id: {e}"))?;
    rule.participant_filter = normalize_participant_filter(
        map.get("participant_filter")
            .or_else(|| map.get("participant_filters")),
    )?;
    if let Some(value) = map.get("remaining") {
        rule.remaining =
            Option::deserialize(value).map_err(|e| format!("invalid remaining value: {e}"))?;
        if rule.remaining == Some(0) {
            return Err("invalid remaining value: must be >= 1 or null".into());
        }
    }
    if let Some(code) = map.get("code").or_else(|| map.get("error_code"))
        && !code.is_null()
    {
        rule.code = i32::deserialize(code).map_err(|e| format!("invalid error code: {e}"))?;
    }
    if let Some(message) = map
        .get("message")
        .or_else(|| map.get("error_message"))
        .and_then(Value::as_str)
    {
        message.clone_into(&mut rule.message);
    } else if action == GenericFaultAction::Pass {
        rule.message.clear();
    }
    rule.stall_ms = extract_stall_ms(map);
    if let Some(children) = map.get("then_rules").filter(|v| !v.is_null()) {
        let list = children.as_array().ok_or("then_rules must be an array")?;
        rule.then_rules = list
            .iter()
            .map(parse_generic_rule)
            .collect::<Result<_, _>>()?;
    }
    Ok(rule)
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

fn normalize_participant_filter(value: Option<&Value>) -> Result<Option<String>, String> {
    let Some(value) = value.filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    let values = value
        .as_array()
        .map_or_else(|| std::slice::from_ref(value), Vec::as_slice);
    let mut parts = Vec::new();
    for item in values {
        if let Some(text) = item.as_str() {
            for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                let cid = match part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
                    Some(hex) => u32::from_str_radix(hex, 16),
                    None => part.parse(),
                };
                let name = cid.ok().and_then(map_filter_cid);
                parts.push(name.unwrap_or(part));
            }
        } else {
            let name = u32::deserialize(item)
                .ok()
                .and_then(map_filter_cid)
                .ok_or_else(|| format!("invalid participant filter: {item}"))?;
            parts.push(name);
        }
    }
    Ok((!parts.is_empty()).then(|| parts.join(",")))
}

fn map_filter_cid(cid: u32) -> Option<&'static str> {
    use tl::types::*;
    match cid {
        ChannelParticipantsAdmins::CONSTRUCTOR_ID => Some("admins"),
        ChannelParticipantsKicked::CONSTRUCTOR_ID => Some("kicked"),
        ChannelParticipantsBanned::CONSTRUCTOR_ID => Some("banned"),
        ChannelParticipantsBots::CONSTRUCTOR_ID => Some("bots"),
        ChannelParticipantsSearch::CONSTRUCTOR_ID | 0x0656_ac47 => Some("search"),
        ChannelParticipantsContacts::CONSTRUCTOR_ID => Some("contacts"),
        ChannelParticipantsMentions::CONSTRUCTOR_ID => Some("mentions"),
        ChannelParticipantsRecent::CONSTRUCTOR_ID => Some("recent"),
        _ => None,
    }
}

#[cfg(test)]
#[test]
fn numeric_and_named_participant_filters_match_the_same_buckets() {
    for value in [
        json!("admins, 0x0656AC47"),
        json!(["admins", 0x0656_ac4b]),
        json!([0xb460_8969_u32, "search"]),
        json!(format!("{},{}", 0xb460_8969_u32, 0x0656_ac47)),
    ] {
        let filter = normalize_participant_filter(Some(&value)).expect("valid filter");
        assert_eq!(filter.as_deref(), Some("admins,search"));
    }
    assert_eq!(
        normalize_participant_filter(Some(&json!(0x0656_ac47)))
            .expect("legacy")
            .as_deref(),
        Some("search")
    );
}

#[derive(Debug, Default, Deserialize)]
struct ClearFaultsRequest {
    clear_history: Option<bool>,
}

pub(super) async fn handle_faults_clear(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> ControlResult {
    let req: ClearFaultsRequest = parse_optional_json(bytes)?;
    cluster
        .faults
        .clear_rules(req.clear_history.unwrap_or(false))
        .await;
    Ok(json!({ "ok": true }))
}

#[derive(Debug, Default, Deserialize)]
struct ClearSentRequest {
    kind: Option<String>,
}

pub(super) async fn handle_sent_clear(
    bytes: &[u8],
    cluster: &MockTelegramCluster,
) -> ControlResult {
    let req: ClearSentRequest = parse_optional_json(bytes)?;
    match req.kind.as_deref().unwrap_or("all") {
        "all" => cluster.clear_sent_records_kind(true, true).await,
        "sent" | "sent_media" => cluster.clear_sent_records_kind(true, false).await,
        "forwarded" => cluster.clear_sent_records_kind(false, true).await,
        other => return Err(BadRequest(format!("unknown sent clear kind: {other}"))),
    }
    Ok(json!({ "ok": true }))
}
