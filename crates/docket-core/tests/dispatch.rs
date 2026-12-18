//! Integration tests for the source-only dispatch seam (DOCKET-6).
//! Uses only an in-process fake worker; no network access.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use docket_core::{
    dispatch_item, ActionDescriptor, AdapterRegistry, DecisionLogEntry, DispatchError,
    DispatchReceipt, InMemoryStore, ItemStatus, ItemStore, WorkerAdapter,
};
use serde_json::Value;

fn descriptor(target: &str, operation: &str) -> ActionDescriptor {
    ActionDescriptor {
        target: target.to_string(),
        operation: operation.to_string(),
        params: serde_json::json!({ "pr": 7 }),
    }
}

fn create_item(store: &InMemoryStore, target: &str, operation: &str) -> String {
    store
        .create(
            "plane",
            "review PR",
            "CI is green",
            "dispatch it",
            &descriptor(target, operation),
        )
        .expect("create item")
        .id
}

enum FakeResult {
    Delivered,
    Failed(&'static str),
}

struct FakeWorker {
    calls: Arc<AtomicUsize>,
    result: FakeResult,
}

impl WorkerAdapter for FakeWorker {
    fn deliver(&self, descriptor: &ActionDescriptor) -> Result<DispatchReceipt, DispatchError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        match self.result {
            FakeResult::Delivered => Ok(DispatchReceipt {
                target: descriptor.target.clone(),
                operation: descriptor.operation.clone(),
                outcome: "delivered".to_string(),
            }),
            FakeResult::Failed(reason) => Err(DispatchError::WorkerFailed(reason.to_string())),
        }
    }
}

fn fake_worker(result: FakeResult) -> (FakeWorker, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    (
        FakeWorker {
            calls: Arc::clone(&calls),
            result,
        },
        calls,
    )
}

#[test]
fn fake_worker_delivery_appends_one_receipt_and_sets_dispatched() {
    let store = InMemoryStore::new();
    let id = create_item(&store, "fake-worker", "merge_pr");
    let prior = DecisionLogEntry {
        at: "2026-12-17T00:00:00Z".to_string(),
        actor: "shiv".to_string(),
        decision: "approve".to_string(),
        note: Some("go ahead".to_string()),
    };
    store
        .record_decision(&id, prior.clone(), ItemStatus::Pending)
        .expect("prior decision");
    let before = store.get(&id).expect("get").expect("item");

    let (worker, calls) = fake_worker(FakeResult::Delivered);
    let mut registry = AdapterRegistry::new();
    registry.register("fake-worker", worker);

    let receipt =
        dispatch_item(&store, &registry, &id, "docket", "2026-12-18T00:00:00Z").expect("dispatch");
    assert_eq!(receipt.target, "fake-worker");
    assert_eq!(receipt.operation, "merge_pr");
    assert_eq!(receipt.outcome, "delivered");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let after = store.get(&id).expect("get").expect("item");
    assert_eq!(after.status, ItemStatus::Dispatched);
    assert_eq!(after.decision_log.len(), before.decision_log.len() + 1);
    // Every pre-existing decision-log entry is byte-for-byte unchanged.
    assert_eq!(
        &after.decision_log[..before.decision_log.len()],
        before.decision_log.as_slice()
    );
    let entry = after.decision_log.last().expect("receipt entry");
    assert_eq!(entry.at, "2026-12-18T00:00:00Z");
    assert_eq!(entry.actor, "docket");
    assert_eq!(entry.decision, "dispatch_receipt");
    let note: Value =
        serde_json::from_str(entry.note.as_deref().expect("note")).expect("note is compact JSON");
    assert_eq!(note["target"], "fake-worker");
    assert_eq!(note["operation"], "merge_pr");
    assert_eq!(note["outcome"], "delivered");
    assert_eq!(
        after
            .decision_log
            .iter()
            .filter(|entry| entry.decision == "dispatch_error")
            .count(),
        0
    );
}

#[test]
fn unknown_target_returns_typed_error_and_appends_one_error_entry() {
    let store = InMemoryStore::new();
    let id = create_item(&store, "mystery-worker", "merge_pr");
    let registry = AdapterRegistry::new();

    let error = dispatch_item(&store, &registry, &id, "docket", "2026-12-18T00:00:00Z")
        .expect_err("unknown target must fail");
    assert_eq!(
        error,
        DispatchError::UnknownTarget("mystery-worker".to_string())
    );

    let after = store.get(&id).expect("get").expect("item");
    assert_eq!(after.status, ItemStatus::Pending);
    assert_eq!(after.decision_log.len(), 1);
    let entry = &after.decision_log[0];
    assert_eq!(entry.decision, "dispatch_error");
    let note: Value =
        serde_json::from_str(entry.note.as_deref().expect("note")).expect("note is compact JSON");
    assert_eq!(note["target"], "mystery-worker");
    assert!(note["reason"]
        .as_str()
        .is_some_and(|reason| reason.contains("unknown target")));
    assert!(after
        .decision_log
        .iter()
        .all(|entry| entry.decision != "dispatch_receipt"));
}

#[test]
fn failing_fake_worker_is_attempted_once_and_appends_one_error() {
    let store = InMemoryStore::new();
    let id = create_item(&store, "fake-worker", "send_email");
    let (worker, calls) = fake_worker(FakeResult::Failed("worker down"));
    let mut registry = AdapterRegistry::new();
    registry.register("fake-worker", worker);

    let error = dispatch_item(&store, &registry, &id, "docket", "2026-12-18T00:00:00Z")
        .expect_err("failing worker must fail");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        error,
        DispatchError::WorkerFailed("worker down".to_string())
    );

    let after = store.get(&id).expect("get").expect("item");
    assert_eq!(after.status, ItemStatus::Pending);
    assert_eq!(after.decision_log.len(), 1);
    assert_eq!(after.decision_log[0].decision, "dispatch_error");
    let note: Value = serde_json::from_str(after.decision_log[0].note.as_deref().expect("note"))
        .expect("note is compact JSON");
    assert_eq!(note["target"], "fake-worker");
    assert!(note["reason"]
        .as_str()
        .is_some_and(|reason| reason.contains("worker down")));
}

#[test]
fn registered_hermes_coding_and_comms_stubs_return_unsupported() {
    let registry = AdapterRegistry::new();
    for target in ["hermes-coding", "comms"] {
        let adapter = registry.get(target).expect("stub registered");
        let error = adapter
            .deliver(&descriptor(target, "merge_pr"))
            .expect_err("stub must fail closed");
        assert_eq!(error, DispatchError::Unsupported(target.to_string()));
    }

    // Dispatching to a built-in stub records one error and leaves the item pending.
    let store = InMemoryStore::new();
    let id = create_item(&store, "hermes-coding", "merge_pr");
    let error = dispatch_item(&store, &registry, &id, "docket", "2026-12-18T00:00:00Z")
        .expect_err("stub dispatch must fail");
    assert_eq!(
        error,
        DispatchError::Unsupported("hermes-coding".to_string())
    );
    let after = store.get(&id).expect("get").expect("item");
    assert_eq!(after.status, ItemStatus::Pending);
    assert_eq!(after.decision_log.len(), 1);
    assert_eq!(after.decision_log[0].decision, "dispatch_error");
}
