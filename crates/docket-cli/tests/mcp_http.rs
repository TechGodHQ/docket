//! Loopback MCP-over-HTTP acceptance for the Docket surface.
//!
//! Modeled on Hydra's `examples/notes/tests/mcp_http.rs` at tag `v0.4.0`:
//! an independent raw-socket client drives the router the `docket-http`
//! binary serves, proving the generated tool manifest, the shared operation
//! dispatcher, the Origin rejection policy and the REST surface on one
//! listener. Protocol revision `2026-07-28` discovers through
//! `server/discover`.

use std::{fmt::Write as _, net::SocketAddr, sync::Arc, time::Duration};

use docket_cli::{http_router, AppState, GENERATED_MCP_JSON};
use docket_core::InMemoryStore;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

async fn send_raw_request(address: SocketAddr, request: Vec<u8>) -> Vec<u8> {
    tokio::time::timeout(REQUEST_TIMEOUT, async {
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(&request).await.unwrap();
        let mut response = Vec::new();
        stream
            .take((MAX_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut response)
            .await
            .unwrap();
        response
    })
    .await
    .expect("HTTP request exceeded its per-request timeout")
}

fn split_response(response: Vec<u8>) -> (u16, String, Vec<u8>) {
    assert!(
        response.len() <= MAX_RESPONSE_BYTES,
        "HTTP response exceeded the configured size limit"
    );
    let separator = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP response headers");
    let header_text = String::from_utf8(response[..separator].to_vec()).unwrap();
    let status = header_text
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, header_text, response[separator + 4..].to_vec())
}

async fn post_json_with_origin(
    address: SocketAddr,
    method: &str,
    name: Option<&str>,
    params: Value,
    id: u64,
    origin: Option<&str>,
) -> (u16, String, Value) {
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    })
    .to_string();
    let mut request = format!(
        "POST /mcp HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nMCP-Protocol-Version: 2026-07-28\r\nMcp-Method: {method}\r\nContent-Length: {}\r\n",
        body.len()
    );
    if let Some(name) = name {
        let _ = write!(request, "Mcp-Name: {name}\r\n");
    }
    if let Some(origin) = origin {
        let _ = write!(request, "Origin: {origin}\r\n");
    }
    request.push_str("\r\n");
    let mut bytes = request.into_bytes();
    bytes.extend_from_slice(body.as_bytes());

    let response = send_raw_request(address, bytes).await;
    let (status, headers, body_bytes) = split_response(response);
    let value = serde_json::from_slice(&body_bytes).unwrap();
    (status, headers, value)
}

async fn post_json(
    address: SocketAddr,
    method: &str,
    name: Option<&str>,
    params: Value,
    id: u64,
) -> (u16, String, Value) {
    post_json_with_origin(address, method, name, params, id, None).await
}

async fn get_docket_info(address: SocketAddr) -> (u16, Value) {
    let request = format!("GET /docket HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    let response = send_raw_request(address, request.into_bytes()).await;
    let (status, _headers, body_bytes) = split_response(response);
    (status, serde_json::from_slice(&body_bytes).unwrap())
}

fn metadata() -> Value {
    json!({
        "_meta": {
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        }
    })
}

fn tool_call_params(name: &str, arguments: Value) -> Value {
    let mut params = metadata();
    params["name"] = json!(name);
    params["arguments"] = arguments;
    params
}

fn tool_arguments(extra: Value) -> Value {
    assert!(extra.is_object(), "tool arguments must be a JSON object");
    extra
}

#[tokio::test]
async fn independent_loopback_client_discovers_lists_and_round_trips_docket_tools() {
    let state = AppState::new(Arc::new(InMemoryStore::new()));
    let app = http_router(state).expect("docket HTTP router");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, shutdown_signal) = oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_signal.await;
            })
            .await
            .unwrap();
    });

    // The REST surface still answers on the same listener.
    let (rest_status, docket_info) = get_docket_info(address).await;
    assert_eq!(rest_status, 200);
    assert_eq!(docket_info["service"], "docket");
    assert_eq!(docket_info["role"], "decision ledger, never executor");
    println!("GET /docket => HTTP {rest_status}; {docket_info}");

    // Discovery for protocol revision 2026-07-28 names the server and the
    // supported protocol revision.
    let (discover_status, discover_headers, discover) =
        post_json(address, "server/discover", None, metadata(), 1).await;
    assert_eq!(discover_status, 200);
    assert!(discover_headers.contains("content-type: application/json"));
    assert!(!discover_headers
        .to_ascii_lowercase()
        .contains("mcp-session-id"));
    assert_eq!(discover["result"]["resultType"], "complete");
    assert_eq!(
        discover["result"]["supportedVersions"],
        json!(["2026-07-28"])
    );
    assert_eq!(
        discover["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "docket"
    );
    assert_eq!(discover["result"]["capabilities"]["tools"], json!({}));
    println!("POST server/discover => HTTP {discover_status}; {discover}");

    // tools/list returns exactly the generated tool set.
    let (list_status, _list_headers, list) =
        post_json(address, "tools/list", None, metadata(), 2).await;
    assert_eq!(list_status, 200);
    let generated: Value = serde_json::from_str(GENERATED_MCP_JSON).unwrap();
    assert_eq!(list["result"]["tools"], generated["tools"]);
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 7);
    println!("POST tools/list => HTTP {list_status}; {list}");

    // create_item -> get_item -> record_decision round-trip through the same
    // dispatcher the REST surface uses.
    let create_arguments = tool_arguments(json!({
        "source": "synthetic",
        "title": "mcp fixture item",
        "context": "loopback fixture context only",
        "recommendation": "record a fixture decision",
        "action_target": "hermes-coding",
        "action_operation": "inspect_fixture",
        // The generated tool schema declares `action_params` as a string
        // carrying a JSON object, so the schema-conforming client form is the
        // JSON-encoded string below (not a bare object).
        "action_params": "{\"fixture\": true}"
    }));
    let (create_status, _create_headers, create) = post_json(
        address,
        "tools/call",
        Some("create_item"),
        tool_call_params("create_item", create_arguments.clone()),
        3,
    )
    .await;
    assert_eq!(create_status, 200);
    assert_eq!(create["result"]["resultType"], "complete");
    assert_eq!(create["result"]["isError"], Value::Null);
    let item = &create["result"]["structuredContent"];
    assert_eq!(item["id"], "dkt-000001");
    assert_eq!(item["status"], "pending");
    assert_eq!(
        item["action_descriptor"]["params"],
        json!({"fixture": true})
    );
    let item_id = item["id"].as_str().expect("created item id").to_string();
    println!("POST tools/call create_item => HTTP {create_status}; {create}");

    let (get_status, _get_headers, get) = post_json(
        address,
        "tools/call",
        Some("get_item"),
        tool_call_params("get_item", tool_arguments(json!({ "id": item_id }))),
        4,
    )
    .await;
    assert_eq!(get_status, 200);
    assert_eq!(
        get["result"]["structuredContent"]["title"],
        "mcp fixture item"
    );
    assert_eq!(
        get["result"]["structuredContent"]["context"],
        "loopback fixture context only"
    );
    println!("POST tools/call get_item => HTTP {get_status}; {get}");

    let (decision_status, _decision_headers, decision) = post_json(
        address,
        "tools/call",
        Some("record_decision"),
        tool_call_params(
            "record_decision",
            tool_arguments(json!({
                "id": item_id,
                "actor": "synthetic-fixture",
                "decision": "approve"
            })),
        ),
        5,
    )
    .await;
    println!("POST tools/call record_decision => HTTP {decision_status}; {decision}");
    assert_eq!(decision_status, 200);
    assert_eq!(
        decision["result"]["structuredContent"]["status"],
        "dispatched"
    );
    assert_eq!(
        decision["result"]["structuredContent"]["decision_log"][0]["actor"],
        "synthetic-fixture"
    );

    // A second decision on the now-decided item is a tool error and appends
    // nothing: the guarded store write refuses it atomically.
    let (repeat_status, _repeat_headers, repeat) = post_json(
        address,
        "tools/call",
        Some("record_decision"),
        tool_call_params(
            "record_decision",
            tool_arguments(json!({
                "id": item_id,
                "actor": "synthetic-fixture",
                "decision": "dismiss"
            })),
        ),
        60,
    )
    .await;
    println!("POST tools/call record_decision (second) => HTTP {repeat_status}; {repeat}");
    assert_eq!(repeat_status, 200);
    assert_eq!(repeat["result"]["isError"], true);
    let refusal = repeat["result"]["content"][0]["text"]
        .as_str()
        .expect("refusal text");
    assert!(
        refusal.contains(&item_id),
        "refusal should name the item: {refusal}"
    );
    assert!(
        refusal.contains("dispatched"),
        "refusal should name the current status: {refusal}"
    );

    let (after_status, _after_headers, after) = post_json(
        address,
        "tools/call",
        Some("get_item"),
        tool_call_params("get_item", tool_arguments(json!({ "id": item_id }))),
        61,
    )
    .await;
    assert_eq!(after_status, 200);
    assert_eq!(
        after["result"]["structuredContent"]["decision_log"]
            .as_array()
            .expect("decision log")
            .len(),
        1
    );
    println!("POST tools/call get_item (after refusal) => HTTP {after_status}; {after}");

    // A presented Origin is rejected by the transport policy and dispatches
    // nothing.
    let (origin_status, origin_headers, origin_rejected) = post_json_with_origin(
        address,
        "tools/call",
        Some("create_item"),
        tool_call_params("create_item", create_arguments.clone()),
        6,
        Some("https://untrusted.example"),
    )
    .await;
    assert_eq!(origin_status, 403);
    assert_eq!(origin_rejected["error"]["code"], -32600);
    assert_eq!(origin_rejected["error"]["message"], "Origin rejected");
    assert!(!origin_headers
        .to_ascii_lowercase()
        .contains("access-control-"));
    assert!(!origin_headers
        .to_ascii_lowercase()
        .contains("mcp-session-id"));
    println!(
        "POST tools/call create_item (rejected Origin) => HTTP {origin_status} {origin_rejected}"
    );

    // An undeclared tool is a JSON-RPC error and dispatches nothing.
    let (unknown_status, _unknown_headers, unknown) = post_json(
        address,
        "tools/call",
        Some("undeclared_fixture_tool"),
        tool_call_params("undeclared_fixture_tool", tool_arguments(json!({}))),
        7,
    )
    .await;
    assert_eq!(unknown_status, 400);
    assert_eq!(unknown["error"]["code"], -32602);
    assert_eq!(
        unknown["error"]["message"],
        "tools/call names an undeclared tool"
    );
    println!("POST tools/call undeclared_fixture_tool => HTTP {unknown_status} {unknown}");

    // The rejected calls left the ledger untouched.
    let (stats_status, _stats_headers, stats) = post_json(
        address,
        "tools/call",
        Some("stats"),
        tool_call_params("stats", tool_arguments(json!({}))),
        8,
    )
    .await;
    assert_eq!(stats_status, 200);
    assert_eq!(stats["result"]["structuredContent"]["total"], 1);
    assert_eq!(
        stats["result"]["structuredContent"]["by_status"]["dispatched"],
        1
    );
    println!("POST tools/call stats => HTTP {stats_status}; {stats}");

    shutdown.send(()).unwrap();
    server.await.unwrap();
}

/// Regression for query-located argument encoding: JSON-significant
/// characters must reach the one operation dispatcher verbatim.
///
/// The generated manifest places every free-text `create_item` and
/// `record_decision` field in the query location, and declares
/// `action_params` as a JSON-encoded string. Encoding a JSON string with
/// `Value::to_string()` and trimming quote characters corrupts quotes,
/// backslashes and control characters and breaks the schema-typed
/// `action_params` form.
#[tokio::test]
async fn quoted_escaped_and_schema_typed_arguments_round_trip_verbatim() {
    let state = AppState::new(Arc::new(InMemoryStore::new()));
    let app = http_router(state).expect("docket HTTP router");
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, shutdown_signal) = oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async {
                let _ = shutdown_signal.await;
            })
            .await
            .unwrap();
    });

    let title = "He said \"hi\"";
    let context = "path C:\\tmp\\fixture\\context";
    let recommendation = "approve \"now\"\nfinal line";
    let (create_status, _create_headers, create) = post_json(
        address,
        "tools/call",
        Some("create_item"),
        tool_call_params(
            "create_item",
            tool_arguments(json!({
                "source": "synthetic",
                "title": title,
                "context": context,
                "recommendation": recommendation,
                "action_target": "hermes-coding",
                "action_operation": "inspect_fixture",
                "action_params": "{\"quoted\": \"value\"}"
            })),
        ),
        1,
    )
    .await;
    assert_eq!(create_status, 200);
    assert_eq!(create["result"]["isError"], Value::Null);
    let item = &create["result"]["structuredContent"];
    assert_eq!(item["title"], title);
    assert_eq!(item["context"], context);
    assert_eq!(item["recommendation"], recommendation);
    assert_eq!(
        item["action_descriptor"]["params"],
        json!({"quoted": "value"})
    );
    let item_id = item["id"].as_str().expect("created item id").to_string();
    println!("POST tools/call create_item (quoted text) => HTTP {create_status}; {create}");

    let actor = "actor \"quoted\"";
    let decision = "approve \\ path";
    let note = "note with \"quotes\" and C:\\tmp\\x";
    let (decision_status, _decision_headers, recorded) = post_json(
        address,
        "tools/call",
        Some("record_decision"),
        tool_call_params(
            "record_decision",
            tool_arguments(json!({
                "id": item_id,
                "actor": actor,
                "decision": decision,
                "note": note
            })),
        ),
        2,
    )
    .await;
    assert_eq!(decision_status, 200);
    assert_eq!(recorded["result"]["isError"], Value::Null);
    let entry = &recorded["result"]["structuredContent"]["decision_log"][0];
    assert_eq!(entry["actor"], actor);
    assert_eq!(entry["decision"], decision);
    assert_eq!(entry["note"], note);
    println!("POST tools/call record_decision (quoted text) => HTTP {decision_status}; {recorded}");

    shutdown.send(()).unwrap();
    server.await.unwrap();
}
