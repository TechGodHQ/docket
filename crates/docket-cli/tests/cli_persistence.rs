use serde_json::{json, Value};
use std::process::{Command, Output};
use tempfile::tempdir;

fn run_cli(data_dir: &std::path::Path, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_docket"))
        .args(args)
        .env("DOCKET_DATA_DIR", data_dir)
        .output()
        .expect("run isolated docket CLI process");
    assert!(
        output.status.success(),
        "CLI failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn run_cli_expect_failure(data_dir: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_docket"))
        .args(args)
        .env("DOCKET_DATA_DIR", data_dir)
        .output()
        .expect("run isolated docket CLI process")
}

fn output_json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).expect("CLI emits JSON")
}

#[test]
fn cli_reopens_the_same_isolated_sqlite_ledger_and_honors_data_dir_override() {
    let directory = tempdir().expect("isolated fixture home");
    let created = output_json(&run_cli(
        directory.path(),
        &[
            "create-item",
            "--source",
            "synthetic",
            "--title",
            "restart persistence fixture",
            "--context",
            "synthetic context only",
            "--recommendation",
            "verify across process restart",
            "--action-target",
            "hermes-coding",
            "--action-operation",
            "inspect_fixture",
            "--action-params",
            r#"{"opaque":{"value":[1,true,null]}}"#,
        ],
    ));
    let id = created["id"].as_str().expect("created item ID");
    assert_eq!(id, "dkt-000001");
    assert_eq!(
        created["action_descriptor"]["params"],
        json!({"opaque":{"value":[1,true,null]}})
    );
    assert!(directory.path().join("docket.sqlite3").is_file());

    let reopened = output_json(&run_cli(directory.path(), &["get-item", id]));
    assert_eq!(reopened["id"], id);
    assert_eq!(reopened["status"], "pending");
    assert_eq!(
        reopened["action_descriptor"]["params"],
        json!({"opaque":{"value":[1,true,null]}})
    );
    assert_eq!(reopened["context"], "synthetic context only");
}

#[test]
fn cli_bulk_cursor_and_stats_surface_the_durable_ledger() {
    let directory = tempdir().expect("isolated fixture home");
    let alpha = r#"{"source":"plane","title":"alpha","context":"synthetic context","recommendation":"inspect","action_descriptor":{"target":"hermes-coding","operation":"inspect_fixture","params":{}}}"#;
    let beta = r#"{"source":"telegram","title":"beta","context":"synthetic context","recommendation":"inspect","action_descriptor":{"target":"comms","operation":"send_email","params":{"fixture":true}}}"#;
    let created = output_json(&run_cli(
        directory.path(),
        &["create-items", "--item", alpha, "--item", beta],
    ));
    let created = created.as_array().expect("created array");
    assert_eq!(created.len(), 2);
    assert_eq!(created[0]["id"], "dkt-000001");
    assert_eq!(created[1]["source"], "telegram");

    let first_page = output_json(&run_cli(directory.path(), &["list-items", "--limit", "1"]));
    let first_page = first_page.as_array().expect("first page array");
    assert_eq!(first_page.len(), 1);
    let cursor = first_page[0]["id"].as_str().expect("cursor id");
    let second_page = output_json(&run_cli(
        directory.path(),
        &["list-items", "--cursor", cursor, "--limit", "1"],
    ));
    let second_page = second_page.as_array().expect("second page array");
    assert_eq!(second_page.len(), 1);
    assert_eq!(second_page[0]["id"], "dkt-000002");

    let stats = output_json(&run_cli(directory.path(), &["stats"]));
    assert_eq!(stats["total"], 2);
    assert_eq!(stats["by_status"]["pending"], 2);
    assert_eq!(stats["by_source"]["plane"], 1);
    assert_eq!(stats["by_source"]["telegram"], 1);
}

#[test]
fn cli_refuses_a_second_decision_with_nonzero_exit_and_same_text() {
    let directory = tempdir().expect("isolated fixture home");
    let created = output_json(&run_cli(
        directory.path(),
        &[
            "create-item",
            "--source",
            "synthetic",
            "--title",
            "duplicate decision fixture",
            "--context",
            "synthetic context only",
            "--recommendation",
            "record one fixture decision",
            "--action-target",
            "hermes-coding",
            "--action-operation",
            "inspect_fixture",
        ],
    ));
    let id = created["id"].as_str().expect("created item ID");

    let first = output_json(&run_cli(
        directory.path(),
        &[
            "record-decision",
            id,
            "--actor",
            "synthetic-fixture",
            "--decision",
            "approve",
        ],
    ));
    assert_eq!(first["status"], "dispatched");

    let second = run_cli_expect_failure(
        directory.path(),
        &[
            "record-decision",
            id,
            "--actor",
            "synthetic-fixture",
            "--decision",
            "dismiss",
        ],
    );
    assert!(
        !second.status.success(),
        "a second decision must exit non-zero"
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("already decided"),
        "refusal text should reach stderr: {stderr}"
    );
    assert!(
        stderr.contains(id),
        "refusal should name the item: {stderr}"
    );
    assert!(
        stderr.contains("dispatched"),
        "refusal should name the current status: {stderr}"
    );

    let reopened = output_json(&run_cli(directory.path(), &["get-item", id]));
    assert_eq!(
        reopened["decision_log"]
            .as_array()
            .expect("decision log")
            .len(),
        1
    );
    assert_eq!(reopened["status"], "dispatched");
}
