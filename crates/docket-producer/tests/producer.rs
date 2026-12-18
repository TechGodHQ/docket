//! Producer contract tests: deterministic mapping, every refusal reason,
//! cursor idempotency and atomic persistence.

use std::fs;

use docket_core::ProducerError;
use docket_producer::{
    map_finding, parse_finding, process, Category, Cursor, FindingRecord, Refusal,
};
use serde_json::json;

fn fixture() -> Vec<serde_json::Value> {
    serde_json::from_str(include_str!("fixtures/findings.json")).expect("fixture is a JSON array")
}

fn record_at(index: usize) -> FindingRecord {
    let mut values = fixture();
    parse_finding(values.remove(index)).expect("fixture record parses")
}

#[test]
fn mapping_is_deterministic_and_decision_ready() {
    let record = record_at(0);
    let first = map_finding(&record).expect("valid record maps");
    let second = map_finding(&record).expect("valid record maps again");

    assert_eq!(first, second);
    assert_eq!(first.source, "plane");
    assert_eq!(first.title, "[DOCKET-3] acceptance_gap: decision needed");
    assert!(first.context.contains("- finding_id: find-0001"));
    assert!(first.context.contains("- category: acceptance_gap"));
    assert!(first.context.contains("## Observation"));
    assert!(first.context.contains("## Consequence"));
    assert!(first
        .context
        .contains("- crates/docket-producer/src/lib.rs"));
    assert_eq!(first.recommendation, record.requested_action);
    assert_eq!(first.action_descriptor.target, "hermes-coding");
    assert_eq!(first.action_descriptor.operation, "review_finding");
    assert_eq!(
        first.action_descriptor.params["finding_id"],
        json!("find-0001")
    );
    assert_eq!(
        first.action_descriptor.params["category"],
        json!("acceptance_gap")
    );
}

#[test]
fn ambiguous_pull_request_maps_with_ownership_category() {
    let record = record_at(1);
    assert_eq!(record.category, Category::OwnershipGap);
    let item = map_finding(&record).expect("valid record maps");
    assert_eq!(item.title, "[DOCKET-7] ownership_gap: decision needed");
    assert_eq!(item.action_descriptor.target, "shiv");
}

#[test]
fn unknown_category_is_refused() {
    let raw = fixture().remove(2);
    match parse_finding(raw) {
        Err(Refusal::UnknownCategory(name)) => assert_eq!(name, "mystery"),
        other => panic!("expected UnknownCategory refusal, got {other:?}"),
    }
}

#[test]
fn malformed_record_is_refused() {
    match parse_finding(json!({ "finding_id": "find-x" })) {
        Err(Refusal::Malformed(_)) => {}
        other => panic!("expected Malformed refusal, got {other:?}"),
    }
}

#[test]
fn empty_observation_is_missing_context() {
    match map_finding(&record_at(3)) {
        Err(Refusal::Producer(ProducerError::MissingContext)) => {}
        other => panic!("expected MissingContext refusal, got {other:?}"),
    }
}

#[test]
fn empty_requested_action_is_missing_recommendation() {
    match map_finding(&record_at(4)) {
        Err(Refusal::Producer(ProducerError::MissingRecommendation)) => {}
        other => panic!("expected MissingRecommendation refusal, got {other:?}"),
    }
}

#[test]
fn empty_responsible_party_is_empty_action_descriptor() {
    match map_finding(&record_at(5)) {
        Err(Refusal::Producer(ProducerError::EmptyActionDescriptor)) => {}
        other => panic!("expected EmptyActionDescriptor refusal, got {other:?}"),
    }
}

#[test]
fn empty_finding_id_is_refused() {
    match map_finding(&record_at(6)) {
        Err(Refusal::EmptyIdentity(field)) => assert_eq!(field, "finding_id"),
        other => panic!("expected EmptyIdentity refusal, got {other:?}"),
    }
}

#[test]
fn empty_identifier_is_refused() {
    match map_finding(&record_at(7)) {
        Err(Refusal::EmptyIdentity(field)) => assert_eq!(field, "identifier"),
        other => panic!("expected EmptyIdentity refusal, got {other:?}"),
    }
}

#[test]
fn cursor_idempotency_second_pass_emits_nothing() {
    let records = fixture();
    let mut cursor = Cursor::new();

    let first = process(&records, &mut cursor);
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.refusals.len(), 6);
    assert_eq!(first.skipped, 1);
    assert_eq!(cursor.filed.len(), 2);

    let second = process(&records, &mut cursor);
    assert!(second.items.is_empty());
    assert_eq!(second.skipped, 3);
    assert_eq!(second.refusals.len(), 6);
}

#[test]
fn changed_revision_is_refiled() {
    let mut cursor = Cursor::new();
    cursor.record("find-0001", "old-revision");

    assert!(!cursor.needs_filing("find-0001", "old-revision"));
    assert!(cursor.needs_filing("find-0001", "new-revision"));
    assert!(cursor.needs_filing("find-9999", "any-revision"));
}

#[test]
fn atomic_cursor_write_leaves_no_temporary_file() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("cursor.json");
    let mut cursor = Cursor::new();
    cursor.record("find-0001", "rev-a");
    cursor.record("find-0002", "rev-b");

    cursor.save(&path).expect("cursor saves");

    let loaded = Cursor::load(&path).expect("cursor loads");
    assert_eq!(loaded, cursor);
    let body = fs::read_to_string(&path).expect("cursor readable");
    assert!(body.contains("\"schema_version\": 1"));

    let leftovers: Vec<String> = fs::read_dir(directory.path())
        .expect("read temp dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temporary files remain: {leftovers:?}"
    );
}

#[test]
fn missing_cursor_file_loads_empty() {
    let directory = tempfile::tempdir().expect("temp dir");
    let path = directory.path().join("absent-cursor.json");

    let cursor = Cursor::load(&path).expect("missing cursor loads empty");
    assert!(cursor.filed.is_empty());
    assert_eq!(cursor.schema_version, 1);
}

#[test]
fn refused_record_leaves_no_cursor_entry() {
    let values = fixture();
    let mut cursor = Cursor::new();

    let report = process(&[values[0].clone(), values[3].clone()], &mut cursor);

    assert_eq!(report.items.len(), 1);
    assert_eq!(report.refusals.len(), 1);
    assert!(cursor.filed.contains_key("find-0001"));
    assert_eq!(cursor.filed.len(), 1);
}
