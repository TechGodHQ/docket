#!/usr/bin/env bash
# Source-only container smoke test for docket-http (DOCKET-7).
#
# Builds the image, runs it with a named volume mounted at /data, asserts
# GET /docket, creates an item over the HTTP API, restarts the container and
# asserts the item is still returned. Exits non-zero and prints container logs
# on any failure. This performs no deployment, registry push or live target
# access.
set -euo pipefail

IMAGE="${DOCKET_SMOKE_IMAGE:-docket:ci}"
CONTAINER="${DOCKET_SMOKE_CONTAINER:-docket-smoke-$$}"
VOLUME="${DOCKET_SMOKE_VOLUME:-docket-smoke-data-$$}"
HOST_PORT="${DOCKET_SMOKE_PORT:-18951}"
BASE_URL="http://127.0.0.1:${HOST_PORT}"

log() { printf '[container-smoke] %s\n' "$*"; }

cleanup() {
    status=$?
    if [ "$status" -ne 0 ]; then
        log "FAILED (exit ${status}); container logs:"
        docker logs --tail 200 "${CONTAINER}" 2>&1 || true
    fi
    docker rm -f "${CONTAINER}" >/dev/null 2>&1 || true
    docker volume rm "${VOLUME}" >/dev/null 2>&1 || true
    exit "${status}"
}
trap cleanup EXIT

wait_for_docket() {
    for _ in $(seq 1 60); do
        if curl -fsS "${BASE_URL}/docket" >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    log "docket did not answer GET /docket within 60s"
    return 1
}

if [ "${DOCKET_SMOKE_SKIP_BUILD:-0}" != "1" ]; then
    log "building ${IMAGE}"
    docker build -t "${IMAGE}" .
fi

log "starting ${CONTAINER} with named volume ${VOLUME}"
docker volume create "${VOLUME}" >/dev/null
docker run -d --name "${CONTAINER}" \
    -p "127.0.0.1:${HOST_PORT}:8951" \
    -v "${VOLUME}:/data" \
    "${IMAGE}" >/dev/null
wait_for_docket

log "GET /docket returns 200"
curl -fsS "${BASE_URL}/docket" | grep -q '"service":"docket"'

log "creating an item over POST /items"
item_json=$(curl -fsS -X POST -G "${BASE_URL}/items" \
    --data-urlencode "source=container-smoke" \
    --data-urlencode "title=container restart persistence" \
    --data-urlencode "context=source-only container smoke fixture" \
    --data-urlencode "recommendation=observe restart persistence" \
    --data-urlencode "action_target=hermes-coding" \
    --data-urlencode "action_operation=noop" \
    --data-urlencode 'action_params={"smoke":true}')
item_id=$(printf '%s' "${item_json}" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')
log "created item ${item_id}"

log "restarting ${CONTAINER}"
docker restart "${CONTAINER}" >/dev/null
wait_for_docket

persisted=$(curl -fsS "${BASE_URL}/items/${item_id}")
printf '%s' "${persisted}" | python3 -c '
import json, sys
item = json.load(sys.stdin)
assert item["id"] == sys.argv[1], item
assert item["title"] == "container restart persistence", item
' "${item_id}"

log "PASS: item ${item_id} survived a container restart"
