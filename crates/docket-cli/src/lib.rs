//! docket CLI library: the handwritten part of the hydra project.
//!
//! `api/operations.yaml` is the single source of truth; the committed
//! artifacts under `generated/` are produced by `cargo run -p
//! docket-codegen --bin docket-codegen -- write` and gated by `-- check`
//! in CI. Every generated surface funnels into one dispatch:
//! [`execute_operation`].

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use clap::Parser;
use docket_core::{
    validate_item, ActionDescriptor, DecisionLogEntry, DocketConfig, DocketInfo, DocketStats,
    ItemStatus, ItemStore, NewItem, StoreError,
};
use docket_store_sqlite::SqliteStore;
use serde_json::Value;

pub mod generated {
    include!("../generated/http.rs");
}

pub mod generated_cli {
    include!("../generated/cli.rs");
}

/// Constant path to generated MCP tool schemas.
pub const GENERATED_MCP_JSON: &str = include_str!("../generated/mcp.json");

/// Shared application state: the ledger.
#[derive(Clone)]
pub struct AppState {
    store: Arc<dyn ItemStore>,
}

impl AppState {
    /// Build state over any [`ItemStore`] implementation.
    #[must_use]
    pub fn new(store: Arc<dyn ItemStore>) -> Self {
        Self { store }
    }
}

/// Typed operation error carrying an HTTP status, so every surface reports
/// the same status/message pair.
#[derive(Debug)]
pub struct OperationError {
    /// HTTP status for the HTTP surface.
    pub status: StatusCode,
    /// Human-readable message used on all surfaces.
    pub message: String,
}

impl std::fmt::Display for OperationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for OperationError {}

fn bad_request(message: String) -> OperationError {
    OperationError {
        status: StatusCode::BAD_REQUEST,
        message,
    }
}

fn internal_error(message: String) -> OperationError {
    OperationError {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message,
    }
}

fn not_found(id: &str) -> OperationError {
    OperationError {
        status: StatusCode::NOT_FOUND,
        message: format!("item not found: {id}"),
    }
}

fn store_error(err: StoreError) -> OperationError {
    let status = match &err {
        StoreError::NotFound(id) => return not_found(id),
        StoreError::AlreadyDecided { .. } => StatusCode::CONFLICT,
        StoreError::Backend(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    OperationError {
        status,
        message: err.to_string(),
    }
}

fn query_str(
    input: &generated::GeneratedOperationInput,
    key: &str,
) -> Result<String, OperationError> {
    input
        .query
        .get(key)
        .cloned()
        .ok_or_else(|| bad_request(format!("missing query parameter: {key}")))
}

fn query_opt(input: &generated::GeneratedOperationInput, key: &str) -> Option<String> {
    input.query.get(key).cloned()
}

fn parse_status(raw: &str) -> Result<ItemStatus, OperationError> {
    match raw {
        "pending" => Ok(ItemStatus::Pending),
        "dispatched" => Ok(ItemStatus::Dispatched),
        "dismissed" => Ok(ItemStatus::Dismissed),
        other => Err(bad_request(format!(
            "unknown status '{other}'; expected pending|dispatched|dismissed"
        ))),
    }
}

fn path_str(
    input: &generated::GeneratedOperationInput,
    key: &str,
) -> Result<String, OperationError> {
    input
        .path
        .get(key)
        .cloned()
        .ok_or_else(|| bad_request(format!("missing path parameter: {key}")))
}

/// The single dispatch every generated surface funnels through.
///
/// # Errors
/// Returns a typed [`OperationError`] for unknown operations, missing
/// parameters, unknown statuses, producer-law violations, and store
/// failures.
pub async fn execute_operation(
    state: &AppState,
    operation: &str,
    input: generated::GeneratedOperationInput,
) -> Result<Value, OperationError> {
    match operation {
        "docket_info" => {
            let info = DocketInfo {
                service: "docket",
                version: env!("CARGO_PKG_VERSION"),
                role: "decision ledger, never executor",
            };
            serde_json::to_value(info).map_err(|e| internal_error(format!("serialize failed: {e}")))
        }
        "stats" => {
            let items = state.store.list(None, None).map_err(store_error)?;
            let mut by_status: BTreeMap<String, u64> = [
                ItemStatus::Pending,
                ItemStatus::Dispatched,
                ItemStatus::Dismissed,
            ]
            .into_iter()
            .map(|status| (status.as_str().to_string(), 0))
            .collect();
            let mut by_source: BTreeMap<String, u64> = BTreeMap::new();
            for item in &items {
                *by_status
                    .entry(item.status.as_str().to_string())
                    .or_insert(0) += 1;
                *by_source.entry(item.source.clone()).or_insert(0) += 1;
            }
            let stats = DocketStats {
                total: items.len() as u64,
                by_status,
                by_source,
            };
            serde_json::to_value(stats)
                .map_err(|e| internal_error(format!("serialize failed: {e}")))
        }
        "list_items" => {
            let status = match query_opt(&input, "status") {
                Some(raw) => Some(parse_status(&raw)?),
                None => None,
            };
            let source = query_opt(&input, "source");
            let cursor = query_opt(&input, "cursor");
            let limit = match query_opt(&input, "limit") {
                Some(raw) => Some(raw.parse::<usize>().map_err(|_| {
                    bad_request(format!(
                        "invalid limit '{raw}'; expected a non-negative integer"
                    ))
                })?),
                None => None,
            };
            let mut items = state
                .store
                .list(status, source.as_deref())
                .map_err(store_error)?;
            if let Some(cursor) = cursor.as_deref() {
                items.retain(|item| item.id.as_str() > cursor);
            }
            if let Some(limit) = limit {
                items.truncate(limit);
            }
            serde_json::to_value(items)
                .map_err(|e| internal_error(format!("serialize failed: {e}")))
        }
        "get_item" => {
            let id = path_str(&input, "id")?;
            let item = state
                .store
                .get(&id)
                .map_err(store_error)?
                .ok_or_else(|| not_found(&id))?;
            serde_json::to_value(item).map_err(|e| internal_error(format!("serialize failed: {e}")))
        }
        "create_item" => {
            let source = query_str(&input, "source")?;
            let title = query_str(&input, "title")?;
            let context = query_str(&input, "context")?;
            let recommendation = query_str(&input, "recommendation")?;
            let action = ActionDescriptor {
                target: query_str(&input, "action_target")?,
                operation: query_str(&input, "action_operation")?,
                // An absent action_params still means `{}`; a present but
                // unparseable value is a producer bug and must be rejected
                // rather than silently rewritten into a no-parameter action.
                params: match query_opt(&input, "action_params") {
                    Some(raw) => serde_json::from_str(&raw)
                        .map_err(|error| bad_request(format!("invalid action_params: {error}")))?,
                    None => Value::Object(serde_json::Map::new()),
                },
            };
            // Reject producer bugs at the boundary with the same producer-law
            // message the bulk path reports, before any store write happens.
            validate_item(&context, &recommendation, Some(&action))
                .map_err(|error| bad_request(error.to_string()))?;
            let item = state
                .store
                .create(&source, &title, &context, &recommendation, &action)
                .map_err(store_error)?;
            serde_json::to_value(item).map_err(|e| internal_error(format!("serialize failed: {e}")))
        }
        "create_items" => {
            let raw_items = input
                .body
                .get("items")
                .cloned()
                .ok_or_else(|| bad_request("missing body parameter: items".to_string()))?;
            let entries = match raw_items {
                Value::Array(entries) => entries,
                _ => {
                    return Err(bad_request(
                        "body parameter items must be an array".to_string(),
                    ));
                }
            };
            if entries.is_empty() {
                return Err(bad_request(
                    "body parameter items must contain at least one item".to_string(),
                ));
            }
            let mut incoming = Vec::with_capacity(entries.len());
            for (index, entry) in entries.into_iter().enumerate() {
                let parsed: NewItem = match entry {
                    Value::String(raw) => serde_json::from_str(&raw)
                        .map_err(|error| bad_request(format!("invalid item[{index}]: {error}")))?,
                    other => serde_json::from_value(other)
                        .map_err(|error| bad_request(format!("invalid item[{index}]: {error}")))?,
                };
                incoming.push(parsed);
            }
            // Validate the whole batch before any write so a producer bug
            // cannot leave a partially appended batch in the ledger.
            for (index, item) in incoming.iter().enumerate() {
                validate_item(
                    &item.context,
                    &item.recommendation,
                    Some(&item.action_descriptor),
                )
                .map_err(|error| bad_request(format!("invalid item[{index}]: {error}")))?;
            }
            let mut created = Vec::with_capacity(incoming.len());
            for item in incoming {
                created.push(
                    state
                        .store
                        .create(
                            &item.source,
                            &item.title,
                            &item.context,
                            &item.recommendation,
                            &item.action_descriptor,
                        )
                        .map_err(store_error)?,
                );
            }
            serde_json::to_value(created)
                .map_err(|e| internal_error(format!("serialize failed: {e}")))
        }
        "record_decision" => {
            let id = path_str(&input, "id")?;
            let actor = query_str(&input, "actor")?;
            let decision = query_str(&input, "decision")?;
            let note = query_opt(&input, "note");
            let new_status = match query_opt(&input, "new_status") {
                Some(raw) => parse_status(&raw)?,
                None => ItemStatus::Dispatched,
            };
            let entry = DecisionLogEntry {
                at: now_rfc3339(),
                actor,
                decision,
                note,
            };
            // `decide` is the guarded write: the pending-status check and the
            // append happen inside one store transaction, so a retried
            // decision on a decided item is refused atomically with 409.
            let item = state
                .store
                .decide(&id, entry, new_status)
                .map_err(store_error)?;
            serde_json::to_value(item).map_err(|e| internal_error(format!("serialize failed: {e}")))
        }
        other => Err(bad_request(format!("unknown operation: {other}"))),
    }
}

/// Current UTC time in RFC 3339 (second precision, no external deps).
fn now_rfc3339() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default();
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{d:02}T{h:02}:{m:02}:{s:02}Z")
}

/// HTTP adapter: run the operation and map typed errors to status codes.
///
/// # Panics
/// Never.
#[allow(clippy::unused_async)]
pub async fn execute_operation_http(
    state: &AppState,
    operation: &str,
    input: generated::GeneratedOperationInput,
) -> Response {
    match execute_operation(state, operation, input).await {
        Ok(value) => axum::Json(value).into_response(),
        Err(err) => (
            err.status,
            axum::Json(serde_json::json!({ "error": err.message })),
        )
            .into_response(),
    }
}

/// Extract the generated parameter-location table used by the MCP transport.
/// The table is emitted by Hydra; no parameter-name inference is performed
/// here.
#[must_use]
pub fn mcp_locations(tools: &Value) -> Value {
    tools
        .get("locations")
        .and_then(|locations| locations.get("tools"))
        .cloned()
        .unwrap_or_else(|| tools.get("locations").cloned().unwrap_or(Value::Null))
}

/// Adapt a generated MCP tool call to the one Docket operation dispatcher.
///
/// This function is deliberately the only MCP parameter-routing
/// implementation: the transport closure cannot grow a second one. Absent or
/// null arguments are skipped rather than serialized, so optional parameters
/// keep the dispatcher's own defaults (the Hydra Notes example writes a
/// literal `"null"` query value for absent optionals, which would make
/// `record_decision`'s default `new_status` and `list_items`' filters fail).
///
/// # Errors
/// Returns a message when the tool arguments are not an object or the
/// operation itself fails.
pub async fn dispatch_mcp_tool(
    state: &AppState,
    locations: &Value,
    name: String,
    args: Value,
) -> Result<Value, String> {
    let Some(args) = args.as_object() else {
        return Err("tool arguments must be an object".to_owned());
    };
    let mut path = BTreeMap::new();
    let mut query = BTreeMap::new();
    let mut body = Value::Null;
    let op_locations = locations
        .as_object()
        .and_then(|object| object.get(&name))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut body_map = serde_json::Map::new();
    for (key, location) in &op_locations {
        let Some(value) = args.get(key) else {
            continue;
        };
        if value.is_null() {
            continue;
        }
        match location.as_str().unwrap_or("body") {
            "path" => {
                path.insert(key.clone(), value.as_str().unwrap_or_default().to_owned());
            }
            "query" => {
                // Query values are text, so a JSON string must reach the
                // dispatcher verbatim: `to_string()` would JSON-encode it
                // (adding quotes and escapes) and corrupt free-text content.
                // Non-strings use their JSON rendering (`limit` -> `5`).
                query.insert(
                    key.clone(),
                    value
                        .as_str()
                        .map_or_else(|| value.to_string(), str::to_string),
                );
            }
            _ => {
                body_map.insert(key.clone(), value.clone());
            }
        }
    }
    if !body_map.is_empty() {
        body = Value::Object(body_map);
    }
    let input = generated::GeneratedOperationInput { path, query, body };
    execute_operation(state, &name, input)
        .await
        .map_err(|error| error.message)
}

/// Build the Docket MCP-over-HTTP router without binding a listener.
///
/// The router serves the generated tool manifest over the stateless MCP
/// HTTP transport with server name `docket` and an explicit
/// [`hydra_mcp_http::OriginPolicy::RejectPresented`] policy.
///
/// # Errors
/// Returns a configuration error when the generated manifest or the Origin
/// policy cannot be safely represented by the transport.
pub fn mcp_http_router(state: AppState) -> anyhow::Result<axum::Router> {
    let tools: Value = serde_json::from_str(GENERATED_MCP_JSON)?;
    let locations = mcp_locations(&tools);
    let config = hydra_mcp_http::ServerConfig::new(
        "docket",
        env!("CARGO_PKG_VERSION"),
        tools,
        hydra_mcp_http::OriginPolicy::RejectPresented,
    );
    let runtime = hydra_mcp_http::router(config, move |name, args| {
        let state = state.clone();
        let locations = locations.clone();
        async move { dispatch_mcp_tool(&state, &locations, name, args).await }
    })
    .map_err(|error| anyhow::anyhow!("mcp HTTP configuration error: {error}"))?;
    Ok(axum::Router::new().nest("/mcp", runtime))
}

/// Build the HTTP router for docket: the REST surface and the MCP surface
/// share one listener, one process and one store.
///
/// # Errors
/// Returns a configuration error when the MCP router cannot be built from
/// the generated manifest.
pub fn http_router(state: AppState) -> anyhow::Result<axum::Router> {
    Ok(generated::generated_router()
        .with_state(state.clone())
        .merge(mcp_http_router(state)?))
}

fn apply_data_dir_override(config: &mut DocketConfig, override_dir: Option<OsString>) {
    if let Some(data_dir) = override_dir {
        config.data_dir = PathBuf::from(data_dir);
    }
}

fn apply_http_host_override(config: &mut DocketConfig, override_host: Option<OsString>) {
    if let Some(http_host) = override_host {
        config.http_host = http_host.to_string_lossy().into_owned();
    }
}

fn runtime_config() -> DocketConfig {
    let mut config = DocketConfig::default();
    apply_data_dir_override(&mut config, std::env::var_os("DOCKET_DATA_DIR"));
    apply_http_host_override(&mut config, std::env::var_os("DOCKET_HTTP_HOST"));
    config
}

fn open_store(config: &DocketConfig) -> anyhow::Result<Arc<dyn ItemStore>> {
    let store: Arc<dyn ItemStore> = Arc::new(SqliteStore::open(&config.data_dir)?);
    Ok(store)
}

/// HTTP entry: serve the clean API surface (design law (c)) on the configured
/// bind host. Defaults to loopback; `DOCKET_HTTP_HOST=0.0.0.0` makes the
/// container's published port reachable.
///
/// # Errors
/// Propagates listener/serve failures.
pub async fn run_http() -> anyhow::Result<()> {
    let config = runtime_config();
    let state = AppState::new(open_store(&config)?);
    let app = http_router(state)?;
    let addr = format!("{}:{}", config.http_host, config.http_port);
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("listening on http://{addr}");
    axum::serve(listener, app).await?;
    Ok(())
}

/// CLI entry: parse args, dispatch through the same operation path.
///
/// # Errors
/// Propagates dispatch failures.
pub async fn run_cli() -> anyhow::Result<()> {
    #[derive(Parser)]
    #[command(
        name = "docket",
        about = "Decision ledger: items arrive decision-ready"
    )]
    struct Cli {
        #[command(subcommand)]
        command: generated_cli::GeneratedCommand,
    }

    let cli = Cli::parse();
    let config = runtime_config();
    let state = AppState::new(open_store(&config)?);

    let operation = cli.command.operation_name();
    let params = cli.command.parameters_json();
    let mut query_map: BTreeMap<String, String> = params
        .as_object()
        .map(|o| {
            o.iter()
                .filter(|(_, v)| v.is_string() || v.is_number() || v.is_boolean())
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_str().map_or_else(|| v.to_string(), str::to_string),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let mut path_map = BTreeMap::new();
    if let Some(v) = query_map.remove("id") {
        path_map.insert("id".to_string(), v);
    }
    let input = generated::GeneratedOperationInput {
        path: path_map,
        query: query_map,
        body: params.clone(),
    };

    let value = execute_operation(&state, operation, input)
        .await
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
    println!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use docket_core::InMemoryStore;

    #[test]
    fn data_dir_environment_override_takes_precedence() {
        let mut config = DocketConfig::default();
        apply_data_dir_override(
            &mut config,
            Some(OsString::from("/opt/data/tmp/docket-config-override")),
        );
        assert_eq!(
            config.data_dir,
            PathBuf::from("/opt/data/tmp/docket-config-override")
        );
        assert_eq!(config.http_port, 8951);
        assert_eq!(config.http_host, "127.0.0.1");
    }

    #[test]
    fn missing_data_dir_override_preserves_default() {
        let mut config = DocketConfig::default();
        apply_data_dir_override(&mut config, None);
        assert_eq!(config.data_dir, PathBuf::from("/data"));
    }

    #[test]
    fn http_host_environment_override_takes_precedence() {
        let mut config = DocketConfig::default();
        apply_http_host_override(&mut config, Some(OsString::from("0.0.0.0")));
        assert_eq!(config.http_host, "0.0.0.0");
    }

    #[test]
    fn missing_http_host_override_preserves_loopback() {
        let mut config = DocketConfig::default();
        apply_http_host_override(&mut config, None);
        assert_eq!(config.http_host, "127.0.0.1");
    }

    fn state() -> AppState {
        AppState::new(Arc::new(InMemoryStore::new()))
    }

    fn input(path: &[(&str, &str)], query: &[(&str, &str)]) -> generated::GeneratedOperationInput {
        generated::GeneratedOperationInput {
            path: path
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            query: query
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            body: Value::Null,
        }
    }

    async fn seed(state: &AppState) -> String {
        let value = execute_operation(
            state,
            "create_item",
            input(
                &[],
                &[
                    ("source", "plane"),
                    ("title", "merge docket#1"),
                    ("context", "CI green; reviewer approved"),
                    ("recommendation", "merge now"),
                    ("action_target", "hermes-coding"),
                    ("action_operation", "merge_pr"),
                    ("action_params", "{\"pr\":1}"),
                ],
            ),
        )
        .await
        .expect("create");
        value["id"].as_str().expect("id").to_string()
    }

    fn input_with_body(query: &[(&str, &str)], body: Value) -> generated::GeneratedOperationInput {
        generated::GeneratedOperationInput {
            path: BTreeMap::new(),
            query: query
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            body,
        }
    }

    fn new_item(source: &str, title: &str) -> Value {
        serde_json::json!({
            "source": source,
            "title": title,
            "context": "synthetic context",
            "recommendation": "inspect",
            "action_descriptor": {
                "target": "hermes-coding",
                "operation": "inspect_fixture",
                "params": { "fixture": title }
            }
        })
    }

    #[tokio::test]
    async fn docket_info_states_the_invariant() {
        let value = execute_operation(&state(), "docket_info", input(&[], &[]))
            .await
            .expect("dispatch");
        assert_eq!(value["service"], "docket");
        assert_eq!(value["role"], "decision ledger, never executor");
    }

    #[tokio::test]
    async fn create_and_get_item_roundtrip() {
        let st = state();
        let id = seed(&st).await;
        let value = execute_operation(&st, "get_item", input(&[("id", &id)], &[]))
            .await
            .expect("get");
        assert_eq!(value["status"], "pending");
        assert_eq!(value["action_descriptor"]["target"], "hermes-coding");
        assert_eq!(value["context"], "CI green; reviewer approved");
    }

    #[tokio::test]
    async fn create_without_context_is_rejected() {
        let st = state();
        let err = execute_operation(
            &st,
            "create_item",
            input(
                &[],
                &[
                    ("source", "plane"),
                    ("title", "t"),
                    ("context", "  "),
                    ("recommendation", "rec"),
                    ("action_target", "comms"),
                    ("action_operation", "send_email"),
                ],
            ),
        )
        .await
        .expect_err("producer bug must be rejected");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.message, "producer bug: item has no injected context");
        let all = execute_operation(&st, "list_items", input(&[], &[]))
            .await
            .expect("list");
        assert_eq!(all.as_array().expect("array").len(), 0);
    }

    #[tokio::test]
    async fn create_without_recommendation_is_rejected() {
        let st = state();
        let err = execute_operation(
            &st,
            "create_item",
            input(
                &[],
                &[
                    ("source", "plane"),
                    ("title", "t"),
                    ("context", "real context"),
                    ("recommendation", "  "),
                    ("action_target", "comms"),
                    ("action_operation", "send_email"),
                ],
            ),
        )
        .await
        .expect_err("producer bug must be rejected");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert_eq!(err.message, "producer bug: item has no recommended action");
        let all = execute_operation(&st, "list_items", input(&[], &[]))
            .await
            .expect("list");
        assert_eq!(all.as_array().expect("array").len(), 0);
    }

    #[tokio::test]
    async fn single_create_uses_the_bulk_producer_error_message() {
        let st = state();
        let single = execute_operation(
            &st,
            "create_item",
            input(
                &[],
                &[
                    ("source", "plane"),
                    ("title", "t"),
                    ("context", "  "),
                    ("recommendation", "rec"),
                    ("action_target", "comms"),
                    ("action_operation", "send_email"),
                ],
            ),
        )
        .await
        .expect_err("single producer bug must be rejected");

        let mut invalid = new_item("plane", "bad");
        invalid["context"] = serde_json::json!("  ");
        let body = serde_json::json!({ "items": [invalid] });
        let bulk = execute_operation(&st, "create_items", input_with_body(&[], body))
            .await
            .expect_err("bulk producer bug must be rejected");

        assert_eq!(single.status, StatusCode::BAD_REQUEST);
        assert_eq!(bulk.status, StatusCode::BAD_REQUEST);
        assert_eq!(single.message, "producer bug: item has no injected context");
        assert!(
            bulk.message.ends_with(&single.message),
            "bulk message {bulk:?} should carry the same producer-law text as single {single:?}"
        );
    }

    #[test]
    fn serialize_failure_maps_to_internal_server_error() {
        let err = internal_error("serialize failed: test".to_string());
        assert_eq!(err.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(err.message, "serialize failed: test");
    }

    #[tokio::test]
    async fn record_decision_appends_log() {
        let st = state();
        let id = seed(&st).await;
        let value = execute_operation(
            &st,
            "record_decision",
            input(
                &[("id", &id)],
                &[("actor", "shiv"), ("decision", "approve")],
            ),
        )
        .await
        .expect("decide");
        assert_eq!(value["status"], "dispatched");
        assert_eq!(value["decision_log"][0]["actor"], "shiv");
    }

    #[tokio::test]
    async fn second_decision_is_409_and_log_stays_one() {
        let st = state();
        let id = seed(&st).await;
        let first = execute_operation_http(
            &st,
            "record_decision",
            input(
                &[("id", &id)],
                &[("actor", "shiv"), ("decision", "approve")],
            ),
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);

        let second = execute_operation_http(
            &st,
            "record_decision",
            input(
                &[("id", &id)],
                &[("actor", "shiv"), ("decision", "dismiss")],
            ),
        )
        .await;
        assert_eq!(second.status(), StatusCode::CONFLICT);
        let body = axum::body::to_bytes(second.into_body(), 1024 * 1024)
            .await
            .expect("read refusal body");
        let body: Value = serde_json::from_slice(&body).expect("refusal body JSON");
        let message = body["error"].as_str().expect("refusal message");
        assert!(
            message.contains(&id),
            "refusal should name the item: {message}"
        );
        assert!(
            message.contains("dispatched"),
            "refusal should name the current status: {message}"
        );

        let item = execute_operation(&st, "get_item", input(&[("id", &id)], &[]))
            .await
            .expect("get item");
        assert_eq!(item["decision_log"].as_array().expect("log").len(), 1);
        assert_eq!(item["status"], "dispatched");
    }

    #[tokio::test]
    async fn decision_on_unknown_item_is_404() {
        let st = state();
        let err = execute_operation(
            &st,
            "record_decision",
            input(
                &[("id", "dkt-999999")],
                &[("actor", "shiv"), ("decision", "approve")],
            ),
        )
        .await
        .expect_err("should 404");
        assert_eq!(err.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn list_filters_by_status() {
        let st = state();
        seed(&st).await;
        let value = execute_operation(
            &st,
            "list_items",
            input(&[], &[("status", "pending"), ("source", "plane")]),
        )
        .await
        .expect("list");
        assert_eq!(value.as_array().expect("array").len(), 1);
    }

    #[tokio::test]
    async fn stats_counts_by_status_and_source() {
        let st = state();
        let plane_id = seed(&st).await;
        execute_operation(
            &st,
            "create_item",
            input(
                &[],
                &[
                    ("source", "telegram"),
                    ("title", "second"),
                    ("context", "synthetic context"),
                    ("recommendation", "inspect"),
                    ("action_target", "comms"),
                    ("action_operation", "send_email"),
                ],
            ),
        )
        .await
        .expect("create second");
        execute_operation(
            &st,
            "record_decision",
            input(
                &[("id", &plane_id)],
                &[("actor", "shiv"), ("decision", "approve")],
            ),
        )
        .await
        .expect("decide");

        let stats = execute_operation(&st, "stats", input(&[], &[]))
            .await
            .expect("stats");
        assert_eq!(stats["total"], 2);
        assert_eq!(stats["by_status"]["pending"], 1);
        assert_eq!(stats["by_status"]["dispatched"], 1);
        assert_eq!(stats["by_status"]["dismissed"], 0);
        assert_eq!(stats["by_source"]["plane"], 1);
        assert_eq!(stats["by_source"]["telegram"], 1);
    }

    #[tokio::test]
    async fn list_items_supports_cursor_and_limit() {
        let st = state();
        for _ in 0..3 {
            seed(&st).await;
        }
        let first_page = execute_operation(&st, "list_items", input(&[], &[("limit", "2")]))
            .await
            .expect("first page");
        let first_ids: Vec<&str> = first_page
            .as_array()
            .expect("array")
            .iter()
            .map(|item| item["id"].as_str().expect("id"))
            .collect();
        assert_eq!(first_ids, vec!["dkt-000001", "dkt-000002"]);

        let second_page = execute_operation(
            &st,
            "list_items",
            input(&[], &[("cursor", "dkt-000002"), ("limit", "2")]),
        )
        .await
        .expect("second page");
        let second_ids: Vec<&str> = second_page
            .as_array()
            .expect("array")
            .iter()
            .map(|item| item["id"].as_str().expect("id"))
            .collect();
        assert_eq!(second_ids, vec!["dkt-000003"]);
    }

    #[tokio::test]
    async fn create_items_appends_the_whole_valid_batch() {
        let st = state();
        let body = serde_json::json!({
            "items": [new_item("plane", "one"), new_item("telegram", "two")]
        });
        let created = execute_operation(&st, "create_items", input_with_body(&[], body))
            .await
            .expect("bulk create");
        let created = created.as_array().expect("array");
        assert_eq!(created.len(), 2);
        assert_eq!(created[0]["id"], "dkt-000001");
        assert_eq!(created[0]["source"], "plane");
        assert_eq!(created[1]["id"], "dkt-000002");
        assert_eq!(created[1]["status"], "pending");
        let all = execute_operation(&st, "list_items", input(&[], &[]))
            .await
            .expect("list");
        assert_eq!(all.as_array().expect("array").len(), 2);
    }

    #[tokio::test]
    async fn create_items_rejects_invalid_batch_before_any_write() {
        let st = state();
        let mut invalid = new_item("plane", "bad");
        invalid["context"] = serde_json::json!("  ");
        let body = serde_json::json!({
            "items": [new_item("plane", "good"), invalid]
        });
        let err = execute_operation(&st, "create_items", input_with_body(&[], body))
            .await
            .expect_err("invalid batch must be rejected");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("no injected context"));
        let all = execute_operation(&st, "list_items", input(&[], &[]))
            .await
            .expect("list");
        assert_eq!(all.as_array().expect("array").len(), 0);
    }

    #[tokio::test]
    async fn create_item_defaults_absent_action_params_to_empty_object() {
        let st = state();
        let created = execute_operation(
            &st,
            "create_item",
            input(
                &[],
                &[
                    ("source", "plane"),
                    ("title", "no params"),
                    ("context", "synthetic context"),
                    ("recommendation", "inspect"),
                    ("action_target", "hermes-coding"),
                    ("action_operation", "inspect_fixture"),
                ],
            ),
        )
        .await
        .expect("create without params");
        assert_eq!(
            created["action_descriptor"]["params"],
            serde_json::json!({})
        );
    }

    #[tokio::test]
    async fn create_item_stores_valid_action_params_as_given() {
        let st = state();
        let created = execute_operation(
            &st,
            "create_item",
            input(
                &[],
                &[
                    ("source", "plane"),
                    ("title", "with params"),
                    ("context", "synthetic context"),
                    ("recommendation", "inspect"),
                    ("action_target", "hermes-coding"),
                    ("action_operation", "merge_pr"),
                    ("action_params", "{\"pr\": 7, \"repo\": \"docket\"}"),
                ],
            ),
        )
        .await
        .expect("create with params");
        assert_eq!(
            created["action_descriptor"]["params"],
            serde_json::json!({"pr": 7, "repo": "docket"})
        );
    }

    #[tokio::test]
    async fn create_item_rejects_malformed_action_params_without_writing() {
        let st = state();
        let err = execute_operation(
            &st,
            "create_item",
            input(
                &[],
                &[
                    ("source", "plane"),
                    ("title", "bad params"),
                    ("context", "synthetic context"),
                    ("recommendation", "inspect"),
                    ("action_target", "hermes-coding"),
                    ("action_operation", "merge_pr"),
                    ("action_params", "{not json"),
                ],
            ),
        )
        .await
        .expect_err("malformed params must be rejected");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("action_params"));
        assert!(err.message.contains("line 1"));
        let all = execute_operation(&st, "list_items", input(&[], &[]))
            .await
            .expect("list");
        assert_eq!(all.as_array().expect("array").len(), 0);
    }

    #[tokio::test]
    async fn create_items_stores_typed_params_and_rejects_missing_params() {
        let st = state();
        let created = execute_operation(
            &st,
            "create_items",
            input_with_body(
                &[],
                serde_json::json!({ "items": [new_item("plane", "typed")] }),
            ),
        )
        .await
        .expect("bulk create");
        assert_eq!(
            created[0]["action_descriptor"]["params"],
            serde_json::json!({"fixture": "typed"})
        );

        let st = state();
        let mut missing = new_item("plane", "missing");
        missing["action_descriptor"]
            .as_object_mut()
            .expect("descriptor object")
            .remove("params");
        let err = execute_operation(
            &st,
            "create_items",
            input_with_body(&[], serde_json::json!({ "items": [missing] })),
        )
        .await
        .expect_err("missing params must be rejected");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
        assert!(err.message.contains("invalid item[0]"));
        let all = execute_operation(&st, "list_items", input(&[], &[]))
            .await
            .expect("list");
        assert_eq!(all.as_array().expect("array").len(), 0);
    }

    #[tokio::test]
    async fn create_items_accepts_cli_json_string_entries() {
        let st = state();
        let item = serde_json::to_string(&new_item("plane", "cli item")).expect("serialize");
        let body = serde_json::json!({ "items": [item] });
        let created = execute_operation(&st, "create_items", input_with_body(&[], body))
            .await
            .expect("bulk create");
        assert_eq!(created.as_array().expect("array").len(), 1);
    }

    #[tokio::test]
    async fn invalid_limit_is_bad_request() {
        let err = execute_operation(&state(), "list_items", input(&[], &[("limit", "abc")]))
            .await
            .expect_err("invalid limit must be rejected");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unknown_status_is_bad_request() {
        let err = execute_operation(&state(), "list_items", input(&[], &[("status", "nope")]))
            .await
            .expect_err("should reject");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn unknown_operation_is_rejected() {
        let err = execute_operation(&state(), "nope", input(&[], &[]))
            .await
            .expect_err("should reject");
        assert_eq!(err.status, StatusCode::BAD_REQUEST);
    }

    #[test]
    fn generated_mcp_manifest_is_embedded() {
        assert!(GENERATED_MCP_JSON.contains("create_item"));
        assert!(GENERATED_MCP_JSON.contains("create_items"));
        assert!(GENERATED_MCP_JSON.contains("stats"));
    }

    #[test]
    fn now_rfc3339_shape() {
        let ts = now_rfc3339();
        assert_eq!(ts.len(), 20);
        assert!(ts.ends_with('Z'));
        assert_eq!(ts.as_bytes()[10], b'T');
    }
}
