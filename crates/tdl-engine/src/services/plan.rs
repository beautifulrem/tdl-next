//! Saved dry runs. A plan is only compared with a fresh preview, so options and paths always
//! come from the command being run.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::PathBuf;

use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tdl_core::Namespace;
use tdl_protocol::encode_hex_lower;

use crate::{EngineError, EngineHandle};

const PLAN_VERSION: u8 = 1;
const MAX_PLAN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ITEM_CHANGES: usize = 32;

/// The JSON document printed by a dry run and accepted by `--expect-plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct TransferPlan(Map<String, Value>);

pub(crate) fn fingerprint(value: impl Serialize) -> String {
    let bytes = serde_json::to_vec(&value).expect("serializable plan fields");
    encode_hex_lower(&Sha256::digest(bytes))
}

impl TransferPlan {
    /// Reads the plan at `path` and checks that it is an unedited preview of `operation`.
    pub async fn load(
        path: Option<PathBuf>,
        operation: &'static str,
    ) -> Result<Option<Self>, EngineError> {
        let Some(path) = path else {
            return Ok(None);
        };
        tokio::task::spawn_blocking(move || {
            let file = crate::disk::open_regular_file(&path, "expected plan")?;
            let mut bytes = Vec::new();
            file.take(MAX_PLAN_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX_PLAN_BYTES {
                return Err(EngineError::InvalidPlan("maximum size is 64 MiB"));
            }
            Self::parse(&bytes, operation).map(Some)
        })
        .await
        .map_err(|e| EngineError::Io(format!("reading expected plan: {e}")))?
    }

    fn parse(bytes: &[u8], operation: &str) -> Result<Self, EngineError> {
        let mut doc: Map<String, Value> = serde_json::from_slice(bytes)
            .map_err(|_| EngineError::InvalidPlan("expected one JSON object"))?;
        if doc.get("plan_version") != Some(&PLAN_VERSION.into()) {
            return Err(EngineError::InvalidPlan(
                "missing or unsupported plan_version",
            ));
        }
        if doc.get("operation") != Some(&operation.into()) {
            return Err(EngineError::InvalidPlan(
                "the plan is for another operation",
            ));
        }
        if doc.get("failed").is_some_and(|failed| failed != &json!([])) {
            return Err(EngineError::InvalidPlan("the preview has failed items"));
        }
        let id = doc.remove("plan_id");
        let plan = Self::with_id(doc);
        if id.as_ref() != plan.0.get("plan_id") {
            return Err(EngineError::InvalidPlan(
                "plan_id does not match the preview",
            ));
        }
        Ok(plan)
    }

    pub(super) fn new(
        engine: &EngineHandle,
        namespace: &Namespace,
        operation: &str,
        preview: Value,
    ) -> Self {
        let Value::Object(mut doc) = preview else {
            unreachable!("a preview is a JSON object");
        };
        doc.insert("plan_version".into(), PLAN_VERSION.into());
        doc.insert("operation".into(), operation.into());
        doc.insert("namespace".into(), namespace.as_str().into());
        doc.insert("account_id".into(), engine.session_owner().into());
        doc.insert("dry_run".into(), true.into());
        Self::with_id(doc)
    }

    fn with_id(mut doc: Map<String, Value>) -> Self {
        let id = fingerprint(&doc);
        doc.insert("plan_id".into(), id.into());
        Self(doc)
    }

    /// Fails with the differences unless `current` is exactly what was approved.
    pub(super) fn approve(&self, current: &Self) -> Result<(), EngineError> {
        // Two unknown accounts would compare as equal.
        if self.0.get("account_id").is_none_or(Value::is_null) {
            return Err(EngineError::InvalidPlan(
                "the account is unknown. Log in again and make a new plan",
            ));
        }
        let changes = self.changes(current);
        if changes.is_empty() {
            return Ok(());
        }
        Err(EngineError::PlanChanged(changes.into()))
    }

    fn changes(&self, current: &Self) -> Vec<Value> {
        let mut changes = Vec::new();
        let fields: BTreeSet<_> = self.0.keys().chain(current.0.keys()).collect();
        for field in fields.into_iter().filter(|field| *field != "plan_id") {
            match (self.0.get(field), current.0.get(field)) {
                (before, after) if before == after => {}
                (Some(Value::Array(before)), Some(Value::Array(after))) => {
                    list_changes(field, before, after, &mut changes);
                }
                (before, after) => changes.push(json!({
                    "field": field, "expected": before, "actual": after
                })),
            }
        }
        changes
    }
}

/// Names a list item by the message or file it stands for, not by its position.
fn item_id(item: &Value) -> String {
    let Value::Object(fields) = item else {
        return item.to_string();
    };
    let mut id = fields.clone();
    id.retain(|field, _| {
        matches!(
            field.as_str(),
            "peer_kind"
                | "peer_id"
                | "from_peer_kind"
                | "from_peer_id"
                | "message_id"
                | "message_ids"
                | "source"
                | "source_path"
        )
    });
    Value::Object(id).to_string()
}

fn list_changes(field: &str, before: &[Value], after: &[Value], changes: &mut Vec<Value>) {
    let by_id = |items: &[Value]| -> BTreeMap<String, Value> {
        let mut items = items.to_vec();
        for item in items.iter_mut().filter_map(Value::as_object_mut) {
            // One file more or less renumbers every later batch.
            item.remove("batch");
        }
        items.into_iter().map(|i| (item_id(&i), i)).collect()
    };
    let (before, after) = (by_id(before), by_id(after));
    let ids: BTreeSet<_> = before.keys().chain(after.keys()).collect();
    let mut different = ids
        .into_iter()
        .filter(|&id| before.get(id) != after.get(id))
        .peekable();
    if different.peek().is_none() {
        // The same items in another order or in other albums.
        changes.push(json!({ "field": field, "reordered": true }));
    }
    changes.extend(
        different.by_ref().take(MAX_ITEM_CHANGES).map(
            |id| json!({ "field": field, "expected": before.get(id), "actual": after.get(id) }),
        ),
    );
    let omitted = different.count();
    if omitted > 0 {
        changes.push(json!({ "field": field, "omitted": omitted }));
    }
}

/// One line for people. The JSON error record has the full values.
pub(crate) fn describe_changes(changes: &Value) -> String {
    let describe = |change: &Value| {
        let field = change["field"].as_str().unwrap_or_default();
        let (before, after) = (&change["expected"], &change["actual"]);
        match (before.is_object(), after.is_object()) {
            (true, true) => format!("{field} changed {}", item_id(before)),
            (true, false) => format!("{field} removed {}", item_id(before)),
            (false, true) => format!("{field} added {}", item_id(after)),
            (false, false) => field.to_owned(),
        }
    };
    let changes: Vec<_> = changes
        .as_array()
        .into_iter()
        .flatten()
        .map(describe)
        .collect();
    changes.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(doc: Value) -> TransferPlan {
        let Value::Object(doc) = doc else {
            panic!("object")
        };
        TransferPlan::with_id(doc)
    }

    #[test]
    fn changes_cover_added_and_removed_fields_and_bound_long_lists() {
        let saved = plan(json!({"account_id": 7, "gone": 1, "items": (0..40).collect::<Vec<_>>()}));
        let current =
            plan(json!({"account_id": 7, "new": 2, "items": (40..80).collect::<Vec<_>>()}));
        let changes = saved.changes(&current);
        assert_eq!(
            changes[0],
            json!({"field": "gone", "expected": 1, "actual": null})
        );
        assert_eq!(
            changes[1 + MAX_ITEM_CHANGES],
            json!({"field": "items", "omitted": 80 - MAX_ITEM_CHANGES})
        );
        assert_eq!(changes.len(), MAX_ITEM_CHANGES + 3);
        assert!(matches!(
            saved.approve(&current),
            Err(EngineError::PlanChanged(_))
        ));
        assert!(saved.approve(&saved).is_ok());
        let unknown = plan(json!({"account_id": null}));
        assert!(matches!(
            unknown.approve(&unknown),
            Err(EngineError::InvalidPlan(_))
        ));
    }

    #[test]
    fn one_removed_item_does_not_make_the_rest_look_changed() {
        let item = |id, size, batch| json!({"peer_id": 7, "message_id": id, "total_bytes": size, "batch": batch});
        let saved = plan(json!({"items": [item(1, 5, 1), item(2, 5, 2), item(3, 5, 3)]}));
        let current = plan(json!({"items": [item(2, 5, 1), item(3, 6, 2), item(4, 5, 3)]}));
        assert_eq!(
            describe_changes(&saved.changes(&current).into()),
            r#"items removed {"message_id":1,"peer_id":7}, items changed {"message_id":3,"peer_id":7}, items added {"message_id":4,"peer_id":7}"#
        );
        let regrouped = plan(json!({"items": [item(1, 5, 1), item(2, 5, 1), item(3, 5, 1)]}));
        assert_eq!(
            saved.changes(&regrouped),
            [json!({"field": "items", "reordered": true})]
        );
    }

    #[test]
    fn a_chat_and_a_channel_with_one_id_are_different_items() {
        let item = |kind, size| json!({"peer_kind": kind, "peer_id": 7, "message_id": 1, "total_bytes": size});
        let saved = plan(json!({"items": [item("chat", 5), item("channel", 5)]}));
        let current = plan(json!({"items": [item("chat", 6), item("channel", 5)]}));
        assert_eq!(
            saved.changes(&current),
            [json!({"field": "items", "expected": item("chat", 5), "actual": item("chat", 6)})]
        );
    }
}
