//! Normative wire-contract fixture for Docket's consumer-facing JSON.
//!
//! A separate UI consumer may depend on the serialized [`Item`],
//! [`ItemStatus`] and `decision_log` shapes pinned here. If any field name,
//! status string or decision-log key changes, this test fails — that failure
//! is the signal that the wire contract changed and any consumer must be told.

use docket_core::{ActionDescriptor, DecisionLogEntry, Item, ItemStatus};
use serde_json::{json, Value};

fn descriptor() -> ActionDescriptor {
    ActionDescriptor {
        target: "hermes-coding".into(),
        operation: "merge_pr".into(),
        params: json!({ "pr": 41 }),
    }
}

fn entry(at: &str, actor: &str, decision: &str, note: Option<&str>) -> DecisionLogEntry {
    DecisionLogEntry {
        at: at.into(),
        actor: actor.into(),
        decision: decision.into(),
        note: note.map(Into::into),
    }
}

fn item(status: ItemStatus, decision_log: Vec<DecisionLogEntry>) -> Item {
    Item {
        id: "dkt-0001".into(),
        source: "plane".into(),
        title: "merge docket#41".into(),
        context: "CI green, reviewed, no open findings".into(),
        recommendation: "merge the PR".into(),
        action_descriptor: descriptor(),
        status,
        decision_log,
    }
}

fn wire(value: &Item) -> Value {
    serde_json::to_value(value).expect("item serializes to JSON")
}

#[test]
fn item_serializes_to_the_pinned_top_level_shape() {
    let value = wire(&item(ItemStatus::Pending, vec![]));

    let object = value.as_object().expect("Item serializes as an object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "action_descriptor",
            "context",
            "decision_log",
            "id",
            "recommendation",
            "source",
            "status",
            "title",
        ],
        "top-level Item keys are part of the wire contract"
    );
    assert_eq!(
        value,
        json!({
            "id": "dkt-0001",
            "source": "plane",
            "title": "merge docket#41",
            "context": "CI green, reviewed, no open findings",
            "recommendation": "merge the PR",
            "action_descriptor": {
                "target": "hermes-coding",
                "operation": "merge_pr",
                "params": { "pr": 41 }
            },
            "status": "pending",
            "decision_log": []
        })
    );
}

#[test]
fn action_descriptor_serializes_to_target_operation_params() {
    let value = serde_json::to_value(descriptor()).expect("descriptor serializes");
    let object = value
        .as_object()
        .expect("descriptor serializes as an object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["operation", "params", "target"],
        "action_descriptor keys are part of the wire contract"
    );
}

#[test]
fn status_serializes_to_snake_case_strings() {
    for (status, wire_status) in [
        (ItemStatus::Pending, "pending"),
        (ItemStatus::Dispatched, "dispatched"),
        (ItemStatus::Dismissed, "dismissed"),
    ] {
        let value = wire(&item(status, vec![]));
        assert_eq!(
            value["status"],
            json!(wire_status),
            "status string is part of the wire contract"
        );
        assert_eq!(
            serde_json::to_value(status).expect("status serializes"),
            json!(wire_status)
        );
    }
}

#[test]
fn decision_log_entry_serializes_at_actor_decision_note() {
    let with_note = entry("2026-12-18T12:00:00Z", "shiv", "approve", Some("go ahead"));
    let without_note = entry("2026-12-18T12:05:00Z", "hermes-coding", "dispatch", None);

    assert_eq!(
        serde_json::to_value(&with_note).expect("entry serializes"),
        json!({
            "at": "2026-12-18T12:00:00Z",
            "actor": "shiv",
            "decision": "approve",
            "note": "go ahead"
        })
    );
    // An unset note is emitted as null so the key stays stable on the wire.
    assert_eq!(
        serde_json::to_value(&without_note).expect("entry serializes"),
        json!({
            "at": "2026-12-18T12:05:00Z",
            "actor": "hermes-coding",
            "decision": "dispatch",
            "note": null
        })
    );
}

#[test]
fn item_with_decision_log_round_trips_through_the_wire_format() {
    let item = item(
        ItemStatus::Dispatched,
        vec![
            entry("2026-12-18T12:00:00Z", "shiv", "approve", Some("go ahead")),
            entry("2026-12-18T12:05:00Z", "hermes-coding", "dispatch", None),
        ],
    );

    assert_eq!(
        wire(&item),
        json!({
            "id": "dkt-0001",
            "source": "plane",
            "title": "merge docket#41",
            "context": "CI green, reviewed, no open findings",
            "recommendation": "merge the PR",
            "action_descriptor": {
                "target": "hermes-coding",
                "operation": "merge_pr",
                "params": { "pr": 41 }
            },
            "status": "dispatched",
            "decision_log": [
                {
                    "at": "2026-12-18T12:00:00Z",
                    "actor": "shiv",
                    "decision": "approve",
                    "note": "go ahead"
                },
                {
                    "at": "2026-12-18T12:05:00Z",
                    "actor": "hermes-coding",
                    "decision": "dispatch",
                    "note": null
                }
            ]
        })
    );

    let serialized = serde_json::to_string(&item).expect("serialize");
    let back: Item = serde_json::from_str(&serialized).expect("deserialize");
    assert_eq!(
        back, item,
        "deserialize(serialize(item)) equals the fixture"
    );
}
