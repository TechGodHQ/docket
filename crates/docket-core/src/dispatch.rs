//! Source-only dispatch seam: an in-process adapter registry and a single
//! one-attempt dispatch entry point.
//!
//! Docket remains a ledger, never an executor (design law 1). This module
//! gives a bounded seam for handing a declarative [`ActionDescriptor`] to a
//! registered [`WorkerAdapter`] at most once per call, recording every
//! outcome through the existing append-only `decision_log` path. No network
//! call, queue write, send, or LLM call happens here.
//!
//! Delivery proof is the `dispatch_receipt` decision-log entry appended
//! after an adapter returns `Ok`; a `dispatched` status by itself is never
//! treated as delivery proof.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::store::{ItemStore, StoreError};
use crate::types::{ActionDescriptor, DecisionLogEntry, ItemStatus};

/// Successful delivery receipt returned by a [`WorkerAdapter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchReceipt {
    /// Worker target that accepted the delivery.
    pub target: String,
    /// Operation the worker accepted.
    pub operation: String,
    /// Outcome reported by the worker; `"delivered"` on success.
    pub outcome: String,
}

/// Typed dispatch failures. Every variant except [`DispatchError::ItemNotFound`]
/// and [`DispatchError::Store`] is recorded as one `dispatch_error` entry on
/// the item by [`dispatch_item`].
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DispatchError {
    /// No adapter is registered for the descriptor target.
    #[error("unknown target: {0}")]
    UnknownTarget(String),
    /// The target is registered but refuses delivery (fail-closed stub).
    #[error("unsupported target: {0}")]
    Unsupported(String),
    /// The worker adapter reported a delivery failure.
    #[error("worker delivery failed: {0}")]
    WorkerFailed(String),
    /// The item does not exist in the ledger.
    #[error("item not found: {0}")]
    ItemNotFound(String),
    /// The underlying store or note serialization failed.
    #[error("store failure: {0}")]
    Store(String),
}

impl From<StoreError> for DispatchError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::NotFound(id) => Self::ItemNotFound(id),
            StoreError::AlreadyDecided { id, status } => Self::Store(format!(
                "item {id} is already decided (current status: {status})"
            )),
            StoreError::Backend(message) => Self::Store(message),
        }
    }
}

/// A target worker adapter. One [`WorkerAdapter::deliver`] call is exactly
/// one delivery attempt; implementations must not retry internally.
pub trait WorkerAdapter {
    /// Attempt delivery once for `descriptor`.
    fn deliver(&self, descriptor: &ActionDescriptor) -> Result<DispatchReceipt, DispatchError>;
}

/// Fail-closed adapter for a real worker target on this source-only lane:
/// refuses with [`DispatchError::Unsupported`] and performs no I/O.
struct UnsupportedAdapter {
    target: &'static str,
}

impl WorkerAdapter for UnsupportedAdapter {
    fn deliver(&self, _descriptor: &ActionDescriptor) -> Result<DispatchReceipt, DispatchError> {
        Err(DispatchError::Unsupported(self.target.to_string()))
    }
}

/// In-process adapter registry keyed by `ActionDescriptor::target`.
pub struct AdapterRegistry {
    adapters: BTreeMap<String, Box<dyn WorkerAdapter>>,
}

impl AdapterRegistry {
    /// Registry with only the fail-closed built-in stubs registered:
    /// `hermes-coding` and `comms` both return [`DispatchError::Unsupported`]
    /// without performing any I/O.
    #[must_use]
    pub fn new() -> Self {
        let mut registry = Self {
            adapters: BTreeMap::new(),
        };
        registry.register(
            "hermes-coding",
            UnsupportedAdapter {
                target: "hermes-coding",
            },
        );
        registry.register("comms", UnsupportedAdapter { target: "comms" });
        registry
    }

    /// Register (or replace) the adapter for `target`.
    pub fn register<A: WorkerAdapter + 'static>(&mut self, target: impl Into<String>, adapter: A) {
        self.adapters.insert(target.into(), Box::new(adapter));
    }

    /// Look up the adapter registered for `target`.
    #[must_use]
    pub fn get(&self, target: &str) -> Option<&dyn WorkerAdapter> {
        self.adapters.get(target).map(|adapter| &**adapter)
    }
}

impl Default for AdapterRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Dispatch one item to the adapter registered for its descriptor target.
///
/// Makes at most one delivery attempt per call. On `Ok(receipt)` it appends
/// exactly one `dispatch_receipt` decision-log entry (`note` = compact JSON
/// `{target, operation, outcome: "delivered"}`) and sets the item status to
/// [`ItemStatus::Dispatched`]. On an unknown target or adapter error it
/// appends exactly one `dispatch_error` decision-log entry (`note` = compact
/// JSON `{target, reason}`), leaves the item status unchanged, and returns
/// the typed error. Existing log entries are never rewritten or deleted.
///
/// # Errors
/// [`DispatchError::ItemNotFound`], [`DispatchError::UnknownTarget`],
/// [`DispatchError::Unsupported`], [`DispatchError::WorkerFailed`] or
/// [`DispatchError::Store`].
pub fn dispatch_item(
    store: &dyn ItemStore,
    registry: &AdapterRegistry,
    item_id: &str,
    actor: &str,
    at: &str,
) -> Result<DispatchReceipt, DispatchError> {
    let item = store
        .get(item_id)?
        .ok_or_else(|| DispatchError::ItemNotFound(item_id.to_string()))?;
    let descriptor = item.action_descriptor.clone();

    let Some(adapter) = registry.get(&descriptor.target) else {
        let error = DispatchError::UnknownTarget(descriptor.target.clone());
        record_error(store, item_id, item.status, &descriptor, actor, at, &error)?;
        return Err(error);
    };

    match adapter.deliver(&descriptor) {
        Ok(receipt) => {
            let note = note_json(&serde_json::json!({
                "target": &descriptor.target,
                "operation": &descriptor.operation,
                "outcome": "delivered",
            }))?;
            store.record_decision(
                item_id,
                DecisionLogEntry {
                    at: at.to_string(),
                    actor: actor.to_string(),
                    decision: "dispatch_receipt".to_string(),
                    note: Some(note),
                },
                ItemStatus::Dispatched,
            )?;
            Ok(receipt)
        }
        Err(error) => {
            record_error(store, item_id, item.status, &descriptor, actor, at, &error)?;
            Err(error)
        }
    }
}

fn record_error(
    store: &dyn ItemStore,
    item_id: &str,
    status: ItemStatus,
    descriptor: &ActionDescriptor,
    actor: &str,
    at: &str,
    error: &DispatchError,
) -> Result<(), DispatchError> {
    let note = note_json(&serde_json::json!({
        "target": &descriptor.target,
        "reason": error.to_string(),
    }))?;
    store.record_decision(
        item_id,
        DecisionLogEntry {
            at: at.to_string(),
            actor: actor.to_string(),
            decision: "dispatch_error".to_string(),
            note: Some(note),
        },
        status,
    )?;
    Ok(())
}

fn note_json(value: &serde_json::Value) -> Result<String, DispatchError> {
    serde_json::to_string(value)
        .map_err(|error| DispatchError::Store(format!("serialize dispatch note: {error}")))
}
