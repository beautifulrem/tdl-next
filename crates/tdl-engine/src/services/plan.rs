//! A saved preview is a precondition, never a source of executable options or paths.

use std::io::Read as _;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tdl_protocol::encode_hex_lower;

use crate::transfer_lock::TransferLocks;
use crate::{CancelToken, EngineError, EngineHandle};

pub const PLAN_VERSION: u8 = 1;
const MAX_PLAN_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ITEM_CHANGES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct TransferPlan(Value);

/// Only checked executions add these fields to the final summary. Indices address
/// dry_run_items, independently of worker completion order and retry task IDs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanReceipt {
    receipt_version: u8,
    plan_id: String,
    operation: String,
    pub(super) outcomes: Vec<Value>,
}

pub(crate) fn fingerprint(value: impl Serialize) -> String {
    let bytes = serde_json::to_vec(&value).expect("serializable plan fields");
    encode_hex_lower(&Sha256::digest(bytes))
}

impl TransferPlan {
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
            let mut fields: serde_json::Map<String, Value> = serde_json::from_slice(&bytes)
                .map_err(|_| EngineError::InvalidPlan("expected one JSON object"))?;
            drop(bytes);
            let id = fields
                .remove("plan_id")
                .ok_or(EngineError::InvalidPlan("missing plan_id"))?;
            let doc = Value::Object(fields);
            Self::validate(&doc, operation)?;
            // Reject edited snapshots before including any saved values in diagnostics.
            let plan = Self::with_id(doc);
            if id != plan.0["plan_id"] {
                return Err(EngineError::InvalidPlan(
                    "plan_id does not match the preview",
                ));
            }
            Ok(Some(plan))
        })
        .await
        .map_err(|e| EngineError::Io(format!("reading expected plan: {e}")))?
    }

    fn validate(doc: &Value, operation: &str) -> Result<(), EngineError> {
        #[derive(Deserialize)]
        struct Header<'a> {
            plan_version: u8,
            operation: &'a str,
            dry_run: bool,
            account_id: i64,
        }
        let header = Header::deserialize(doc)
            .map_err(|_| EngineError::InvalidPlan("expected a versioned authenticated dry run"))?;
        if header.plan_version != PLAN_VERSION {
            return Err(EngineError::InvalidPlan("unsupported plan_version"));
        }
        if header.operation != operation || !header.dry_run || header.account_id <= 0 {
            return Err(EngineError::InvalidPlan(
                "expected a matching authenticated dry run",
            ));
        }
        if !doc["dry_run_items"].is_array() {
            return Err(EngineError::InvalidPlan("missing preview items"));
        }
        if operation == "download" && !doc["failed"].as_array().is_some_and(Vec::is_empty) {
            return Err(EngineError::InvalidPlan("download preview has failures"));
        }
        Ok(())
    }

    pub(super) fn new(engine: &EngineHandle, operation: &str, mut doc: Value) -> Self {
        doc["plan_version"] = PLAN_VERSION.into();
        doc["operation"] = operation.into();
        Self::bind_account(&mut doc, engine);
        doc["dry_run"] = true.into();
        Self::with_id(doc)
    }

    fn with_id(mut doc: Value) -> Self {
        doc["plan_id"] = fingerprint(&doc).into();
        Self(doc)
    }

    fn bind_account(doc: &mut Value, engine: &EngineHandle) {
        doc["namespace"] = engine.config().app.namespace.as_str().into();
        doc["account_id"] = engine.session_owner().into();
    }

    pub(crate) fn check_account(&self, engine: &EngineHandle) -> Result<(), EngineError> {
        let mut account = json!({});
        Self::bind_account(&mut account, engine);
        self.compare_fields(&account)
    }

    /// A cleanup-only approval must never reach normal file discovery, even
    /// when another process already removed every input and its journal.
    pub(super) fn check_upload_allowed(&self) -> Result<(), EngineError> {
        if let Some(id) = self.0.get("cleanup_id") {
            return Err(EngineError::PlanChanged {
                phase: "preflight",
                changes: json!([{"field":"cleanup_id", "expected":id, "actual":null}]),
            });
        }
        Ok(())
    }

    pub(super) async fn begin(
        &self,
        current: Self,
        engine: &EngineHandle,
        cancel: &CancelToken,
    ) -> Result<(PlanReceipt, TransferLocks), EngineError> {
        let operation = current.0["operation"].as_str().expect("operation");
        Self::validate(&self.0, operation)?;
        self.compare_fields(&current.0)?;
        // Reconcile reviewed publications under their own destination locks.
        // A global scan here could retire their retry IDs before execution.
        let reserved = current.0["dry_run_items"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("verify_task_id")?.as_str()?.parse().ok())
            .collect();
        let receipt = PlanReceipt {
            receipt_version: PLAN_VERSION,
            plan_id: current.0["plan_id"].as_str().expect("plan ID").to_owned(),
            operation: operation.to_owned(),
            outcomes: Vec::new(),
        };
        drop(current);
        if cancel.is_cancelled() {
            return Err(EngineError::Canceled);
        }
        engine.ensure_current_session().await?;
        engine.reconcile_or_warn(&reserved).await;
        let locks = engine
            .acquire_transfer_locks(&engine.config().app.namespace, cancel)
            .await?;
        // A local login can update both the stored revision and the live
        // binding while this plan waits. The approved owner must still match.
        self.check_account(engine)?;
        Ok((receipt, locks))
    }

    fn compare_fields(&self, actual: &Value) -> Result<(), EngineError> {
        let mut changes = Vec::new();
        for (field, value) in actual.as_object().expect("plan object") {
            if field == "plan_id" || self.0.get(field) == Some(value) {
                continue;
            }
            match (self.0[field].as_array(), value.as_array()) {
                (Some(before), Some(after)) => compare_items(field, before, after, &mut changes),
                _ => changes.push(json!({
                    "field": field, "expected": self.0[field], "actual": value
                })),
            }
        }
        // Account checks compare a subset. A complete plan also rejects fields
        // that disappeared since the preview.
        if actual.get("plan_id").is_some() {
            for field in self
                .0
                .as_object()
                .expect("saved plan")
                .keys()
                .filter(|key| actual.get(*key).is_none())
                .take(MAX_ITEM_CHANGES)
            {
                changes.push(json!({"field":field, "missing":true}));
            }
        }
        if !changes.is_empty() {
            return Err(EngineError::PlanChanged {
                phase: "preflight",
                changes: Value::Array(changes),
            });
        }
        if let Some(id) = actual.get("plan_id")
            && self.0["plan_id"] != *id
        {
            return Err(EngineError::InvalidPlan(
                "plan_id does not match the preview",
            ));
        }
        Ok(())
    }
}

// A shifted or reordered batch can differ at every index. Bound the diagnostic
// without letting a truncated list turn into a successful comparison.
fn compare_items(field: &str, before: &[Value], after: &[Value], changes: &mut Vec<Value>) {
    let mut different =
        (0..before.len().max(after.len())).filter(|&i| before.get(i) != after.get(i));
    for i in different.by_ref().take(MAX_ITEM_CHANGES) {
        changes.push(json!({
            "field": field, "index": i,
            "expected": before.get(i), "actual": after.get(i)
        }));
    }
    let omitted = different.count();
    if omitted != 0 {
        changes.push(json!({ "field": field, "omitted": omitted }));
    }
}
