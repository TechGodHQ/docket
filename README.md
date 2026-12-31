# docket

A **decision ledger** for the TechGodHQ fleet. Docket holds items that need
a ruling and nothing else: it is a ledger, never an executor. Every item
arrives decision-ready — injected context, a stated recommendation, and a
declarative action descriptor naming an existing worker that will carry out
the decision (e.g. `hermes-coding` for merges, `comms` for email).

**North-star metric:** throughput per minute of Shiv's attention. Items that
arrive half-formed cost attention, so half-formed items are producer bugs
and are rejected at the boundary.

## Design laws

1. **Ledger, never executor.** Core performs no actions and contains no
   LLM. `action_descriptor`s are declarative; dispatch layers hand them to
   existing workers.
2. **Decision-ready or rejected.** Every item must ship with context and a
   recommendation plus an action descriptor. Missing any of these is a
   producer bug (`validate_item` rejects it).
3. **Core/UI strictly separated.** The HTTP surface is a clean API
   (`api/operations.yaml` → hydra projections: CLI/HTTP/MCP/TS client) that
   a separate UI repo consumes. The initial UI is the Alice Board; the
   long-term product is a real UI with self-host / paid-hosting model.
4. **Append-only decisions.** `decision_log` records who decided what and
   when; history is never rewritten.

## Layout

| Crate | Purpose |
|-------|---------|
| `crates/docket-core` | Domain model: `Item`, `ActionDescriptor`, `DecisionLogEntry`, producer-boundary validation, store trait (+ in-memory store) |
| `crates/docket-store-sqlite` | Durable SQLite `ItemStore` backend; `docket.sqlite3` lives under the configured data directory |
| `crates/docket-cli` | Hydra-projected operations: CLI, HTTP (axum), MCP manifest, TS client |
| `crates/docket-codegen` | Codegen shim over the pinned `hydra-codegen` |

Hydra is the sole projection mechanism, pinned to the immutable
[`v0.4.0` tag](https://github.com/TechGodHQ/hydra) of TechGodHQ/hydra.
`api/operations.yaml` is the single source of truth; generated artifacts are
committed and CI fails if they go stale.

## Development

```sh
cargo build --locked --all-targets
cargo test --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --all -- --check
# regenerate committed hydra artifacts (run from crates/docket-cli):
cd crates/docket-cli && cargo run -p docket-codegen --bin docket-codegen -- write
```

## Configuration

| Variable | Default | Purpose |
|----------|---------|---------|
| `DOCKET_DATA_DIR` | `/data` | Directory holding the SQLite database (`docket.sqlite3`). The default targets the deployment `/data` volume; local runs should point it inside the working tree, e.g. `./.docket-data`. |

## HTTP surface

```sh
# Local run: keep the data directory inside the working tree, never /data.
DOCKET_DATA_DIR=./.docket-data cargo run -p docket-cli --bin docket-http   # listens on 127.0.0.1:8951
curl -s localhost:8951/docket
curl -s "localhost:8951/items?status=pending"
```

`POST /items` enforces design law 2: no context, recommendation, or action
descriptor → the create is rejected as a producer bug.

## Decisions

`POST /items/{id}/decision` — and the generated CLI/MCP equivalents — accept
a decision only while the item is `pending`. A second decision on a decided
item is refused with HTTP 409 naming the item and its current status; the MCP
tool returns an error result and the CLI exits non-zero with the same text,
and nothing is appended. The status check and the append run inside the store
transaction (SQLite immediate transaction / in-memory mutex), so two
concurrent decisions on one pending item cannot both append; the dispatch
seam's receipt and error entries keep using the unguarded append path.

`new_status` defaults to `dispatched`. A `defer` that should leave the item
decidable must pass `new_status=pending`.

## Container (source-only)

The repository ships a source-only container definition. These commands
build and run the service locally; **nothing is deployed, published or
pushed to a registry by them**.

```sh
docker build -t docket:ci .
docker run -d --name docket -p 127.0.0.1:8951:8951 \
  -v docket-data:/data docket:ci
curl -s localhost:8951/docket
```

The image runs as a non-root user, stores SQLite under the `/data` volume
(`DOCKET_DATA_DIR`), and binds `0.0.0.0` inside the container
(`DOCKET_HTTP_HOST`; the published port above stays loopback-only). The
Dockerfile declares a healthcheck against `GET /docket`.

`bash scripts/container-smoke.sh` builds the image, creates an item over the
HTTP API, restarts the container with the same named volume, and asserts the
item persists; it exits non-zero and prints container logs on failure.

## Wire contract

The generated TypeScript client types in
`crates/docket-cli/generated/ts-client/index.ts` are deliberately
`Record<string, unknown>` (opaque payloads emitted by the pinned
`hydra-codegen`), refined by the consumer rather than by Docket. The
normative statement of the wire contract is the fixture test
`crates/docket-core/tests/wire_contract.rs`: it pins the serialized `Item`
and `decision_log` field names and the `status` strings
(`pending`, `dispatched`, `dismissed`). A consumer may depend on exactly
those names; any change to them is intentional contract change and updates
that fixture.

## MCP surface

The same `docket-http` process also serves Docket's generated MCP tools at
`POST http://127.0.0.1:8951/mcp` through the `hydra-mcp-http` runtime
(protocol revision `2026-07-28`). One listener, one process, one store:

- `server/discover` — server identity (`docket`) and supported protocol
  revision.
- `tools/list` — exactly the seven generated tools: `docket_info`, `stats`,
  `list_items`, `get_item`, `create_item`, `create_items`,
  `record_decision`.
- `tools/call` — dispatches through the same `execute_operation` the REST
  and CLI surfaces use; write tools apply the same producer-boundary
  validation.

The transport defaults to `OriginPolicy::RejectPresented`: requests without
an `Origin` header are served, and every request presenting one is rejected
with HTTP 403 before dispatch. `POST /items` etc. remain available on the
same listener.

## License

MIT — see [LICENSE](LICENSE).
