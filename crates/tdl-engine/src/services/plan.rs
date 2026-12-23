//! Saved dry runs. A plan is only compared with a fresh preview, so options and paths always
//! come from the command being run.

use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::PathBuf;

use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use tdl_core::Namespace;
use tdl_protocol::encode_hex_lower;

use crate::{EngineError, EngineHandle};

/// Version of both the plan document and the receipt fields.
const PLAN_VERSION: u8 = 1;
const MAX_PLAN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ITEM_CHANGES: usize = 32;

/// The JSON document printed by a dry run and accepted by `--expect-plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct TransferPlan(Map<String, Value>);

/// Added to the summary of a checked run. `plan_index` in each outcome addresses
/// `dry_run_items` in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanReceipt {
    receipt_version: u8,
    plan_id: Value,
    operation: Value,
    pub(super) outcomes: Vec<Value>,
}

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

    /// Starts a receipt if `current` is still exactly what was approved.
    pub(super) fn approve(&self, current: &Self) -> Result<PlanReceipt, EngineError> {
        let changes = self.changes(current);
        if !changes.is_empty() {
            return Err(EngineError::PlanChanged {
                phase: "preflight",
                changes: changes.into(),
            });
        }
        Ok(PlanReceipt {
            receipt_version: PLAN_VERSION,
            plan_id: current.0["plan_id"].clone(),
            operation: current.0["operation"].clone(),
            outcomes: Vec::new(),
        })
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

// One inserted item can shift every later index, so each list reports a bounded number.
fn list_changes(field: &str, before: &[Value], after: &[Value], changes: &mut Vec<Value>) {
    let mut different =
        (0..before.len().max(after.len())).filter(|&i| before.get(i) != after.get(i));
    changes.extend(different.by_ref().take(MAX_ITEM_CHANGES).map(|i| {
        json!({
            "field": field, "index": i, "expected": before.get(i), "actual": after.get(i)
        })
    }));
    let omitted = different.count();
    if omitted > 0 {
        changes.push(json!({ "field": field, "omitted": omitted }));
    }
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
        let saved = plan(json!({"gone": 1, "items": (0..40).collect::<Vec<_>>()}));
        let current = plan(json!({"new": 2, "items": (1..41).collect::<Vec<_>>()}));
        let changes = saved.changes(&current);
        assert_eq!(
            changes[0],
            json!({"field": "gone", "expected": 1, "actual": null})
        );
        assert_eq!(
            changes[1],
            json!({"field": "items", "index": 0, "expected": 0, "actual": 1})
        );
        assert_eq!(
            changes[1 + MAX_ITEM_CHANGES],
            json!({"field": "items", "omitted": 40 - MAX_ITEM_CHANGES})
        );
        assert_eq!(changes.len(), MAX_ITEM_CHANGES + 3);
        assert!(saved.approve(&current).is_err());
        assert!(saved.changes(&saved).is_empty());
    }
}
