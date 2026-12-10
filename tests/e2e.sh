#!/usr/bin/env bash
#
# Strøm Phase 1 E2E test
#
# Usage: ./tests/e2e.sh
#
# Starts docker-compose, triggers a workflow, verifies execution, and tears down.
# Requires: docker compose, curl, jq, git
#
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
BASE_URL="http://localhost:8080"
# Detect docker compose command (v2 plugin vs standalone)
if docker compose version &>/dev/null; then
    COMPOSE="docker compose -f $PROJECT_DIR/docker-compose.yml"
else
    COMPOSE="docker-compose -f $PROJECT_DIR/docker-compose.yml"
fi

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m'

pass() { echo -e "${GREEN}PASS${NC}: $1"; }
fail() { echo -e "${RED}FAIL${NC}: $1"; exit 1; }
info() { echo -e "${YELLOW}----${NC}: $1"; }

cleanup() {
    info "Tearing down containers..."
    $COMPOSE down -v --remove-orphans 2>/dev/null || true
    rm -rf "$PROJECT_DIR/tests/.e2e-refs"
}

# Always clean up on exit
trap cleanup EXIT

# --- 0. Pre-flight checks ---
for cmd in docker curl jq git; do
    command -v "$cmd" >/dev/null 2>&1 || fail "Required command '$cmd' not found"
done

# --- 0b. Git workspace for the `ref:` tests (spec 2026-10-02) ---
# A bare repo with main, a `release/1` branch and a `v1.0.0` tag. Each ref
# carries its own data/version.txt, so the outputs prove which commit ran.
REFS_DIR="$PROJECT_DIR/tests/.e2e-refs"
rm -rf "$REFS_DIR"
mkdir -p "$REFS_DIR"
REFS_WORK="$REFS_DIR/work"
git init -q -b main "$REFS_WORK"
git -C "$REFS_WORK" config user.email e2e@stroem.local
git -C "$REFS_WORK" config user.name e2e
mkdir -p "$REFS_WORK/.workflows" "$REFS_WORK/data"
cat > "$REFS_WORK/.workflows/refs.yaml" <<'YAML'
actions:
  which-version:
    type: script
    runner: local
    script: |
      echo "VERSION=$(cat data/version.txt)"
      echo "OUTPUT: {\"version\": \"$(cat data/version.txt)\"}"
  run-version-task:
    type: task
    task: version-task
    ref: release/1

tasks:
  version-task:
    mode: distributed
    flow:
      v:
        action: which-version
  release-matrix:
    mode: distributed
    flow:
      from-main:
        action: which-version
      from-branch:
        action: which-version
        ref: release/1
      from-tag:
        action: which-version
        ref: v1.0.0
      child:
        action: run-version-task
  pick-version:
    mode: distributed
    input:
      branch:
        type: string
        default: main
    flow:
      run:
        action: which-version
        ref: "{{ input.branch }}"
YAML
echo "main" > "$REFS_WORK/data/version.txt"
git -C "$REFS_WORK" add -A && git -C "$REFS_WORK" commit -q -m "main"
git -C "$REFS_WORK" checkout -q -b release/1
echo "tag-v1" > "$REFS_WORK/data/version.txt"
git -C "$REFS_WORK" commit -qam "v1.0.0" && git -C "$REFS_WORK" tag v1.0.0
echo "branch-r1" > "$REFS_WORK/data/version.txt"
git -C "$REFS_WORK" commit -qam "release/1 hotfix"
REFS_R1_SHA=$(git -C "$REFS_WORK" rev-parse release/1)
REFS_TAG_SHA=$(git -C "$REFS_WORK" rev-parse 'v1.0.0^{commit}')
git -C "$REFS_WORK" checkout -q main
git clone -q --bare "$REFS_WORK" "$REFS_DIR/refs-ws.git"

# libgit2 rejects a repo owned by another uid ("dubious ownership"); the bind
# mount keeps the host owner, so trust it via the container's system gitconfig.
printf '[safe]\n\tdirectory = *\n' > "$REFS_DIR/gitconfig"

REFS_OVERRIDE="$REFS_DIR/compose.override.yml"
cat > "$REFS_OVERRIDE" <<YAML
services:
  server:
    volumes:
      - $REFS_DIR/refs-ws.git:/git/refs-ws.git
      - $REFS_DIR/gitconfig:/etc/gitconfig:ro
    environment:
      STROEM__WORKSPACES__REFS__TYPE: git
      STROEM__WORKSPACES__REFS__URL: file:///git/refs-ws.git
      STROEM__WORKSPACES__REFS__REF: main
      # Task step retry (section 23): a short sweep so the retry loop wakes
      # the waiting step within seconds.
      STROEM__RECOVERY__SWEEP_INTERVAL_SECS: "5"
YAML
COMPOSE="$COMPOSE -f $REFS_OVERRIDE"

# --- 1. Build and start services ---
info "Building images (this may take a few minutes on first run)..."
$COMPOSE build --quiet

info "Starting services..."
$COMPOSE up -d

info "Waiting for server to become healthy..."
MAX_WAIT=120
WAITED=0
until curl -sf "$BASE_URL/healthz" >/dev/null 2>&1; do
    sleep 2
    WAITED=$((WAITED + 2))
    if [ "$WAITED" -ge "$MAX_WAIT" ]; then
        echo ""
        info "Server logs:"
        $COMPOSE logs server | tail -30
        fail "Server did not become healthy within ${MAX_WAIT}s"
    fi
    printf "."
done
echo ""
pass "Server is healthy (${WAITED}s)"

# Wait a moment for worker to register
sleep 3

# --- 1b. Authenticate ---
info "Logging in..."
AUTH_RESP=$(curl -sf -X POST "$BASE_URL/api/auth/login" \
    -H "Content-Type: application/json" \
    -d '{"email": "admin@stroem.local", "password": "admin"}')
TOKEN=$(echo "$AUTH_RESP" | jq -r '.access_token')
if [ -z "$TOKEN" ] || [ "$TOKEN" = "null" ]; then
    fail "Login failed: $AUTH_RESP"
fi
pass "Authenticated"

AUTH="-H \"Authorization: Bearer $TOKEN\""
# Helper: authenticated curl
acurl() { curl -sf -H "Authorization: Bearer $TOKEN" "$@"; }

# --- 2. List tasks ---
info "Listing tasks..."
TASKS=$(acurl "$BASE_URL/api/workspaces/default/tasks")
TASK_COUNT=$(echo "$TASKS" | jq 'length')

if [ "$TASK_COUNT" -lt 1 ]; then
    fail "Expected at least 1 task, got $TASK_COUNT"
fi
pass "Found $TASK_COUNT tasks"

# Check hello-world task exists
HAS_HELLO=$(echo "$TASKS" | jq '[.[] | select(.id == "hello-world")] | length')
if [ "$HAS_HELLO" -ne 1 ]; then
    fail "hello-world task not found"
fi
pass "hello-world task is registered"

# --- 3. Execute hello-world task ---
info "Triggering hello-world task..."
EXEC_RESP=$(acurl -X POST "$BASE_URL/api/workspaces/default/tasks/hello-world/execute" \
    -H "Content-Type: application/json" \
    -d '{"input": {"name": "E2E Test"}}')

JOB_ID=$(echo "$EXEC_RESP" | jq -r '.job_id')
if [ -z "$JOB_ID" ] || [ "$JOB_ID" = "null" ]; then
    fail "No job_id returned: $EXEC_RESP"
fi
pass "Job created: $JOB_ID"

# --- 4. Poll until job completes ---
info "Waiting for job to complete..."
MAX_POLL=60
POLLED=0
JOB_STATUS="pending"

while [ "$JOB_STATUS" != "completed" ] && [ "$JOB_STATUS" != "failed" ]; do
    sleep 2
    POLLED=$((POLLED + 2))
    if [ "$POLLED" -ge "$MAX_POLL" ]; then
        JOB_DETAIL=$(acurl "$BASE_URL/api/jobs/$JOB_ID")
        echo "$JOB_DETAIL" | jq .
        fail "Job did not complete within ${MAX_POLL}s (status: $JOB_STATUS)"
    fi

    JOB_DETAIL=$(acurl "$BASE_URL/api/jobs/$JOB_ID")
    JOB_STATUS=$(echo "$JOB_DETAIL" | jq -r '.status')
    printf "."
done
echo ""

if [ "$JOB_STATUS" != "completed" ]; then
    echo "$JOB_DETAIL" | jq .
    fail "Job failed (status: $JOB_STATUS)"
fi
pass "Job completed successfully (${POLLED}s)"

# --- 5. Verify steps ---
info "Verifying step statuses..."
STEPS=$(echo "$JOB_DETAIL" | jq '.steps')
STEP_COUNT=$(echo "$STEPS" | jq 'length')

if [ "$STEP_COUNT" -ne 2 ]; then
    fail "Expected 2 steps, got $STEP_COUNT"
fi
pass "Job has 2 steps"

# Check all steps completed
COMPLETED_STEPS=$(echo "$STEPS" | jq '[.[] | select(.status == "completed")] | length')
if [ "$COMPLETED_STEPS" -ne 2 ]; then
    echo "$STEPS" | jq .
    fail "Expected 2 completed steps, got $COMPLETED_STEPS"
fi
pass "All steps completed"

# --- 6. Verify logs ---
info "Checking hello-world job logs..."
LOGS_RESP=$(acurl "$BASE_URL/api/jobs/$JOB_ID/logs")
LOGS=$(echo "$LOGS_RESP" | jq -r '.logs')

if [ -z "$LOGS" ] || [ "$LOGS" = "null" ]; then
    echo "Logs response:"
    echo "$LOGS_RESP" | jq .
    fail "No logs returned for hello-world job"
fi

# Verify step 1 output (greet: "echo Hello E2E Test")
if echo "$LOGS" | grep -q "Hello E2E Test"; then
    pass "Logs contain greet step output ('Hello E2E Test')"
else
    echo "Logs:"
    echo "$LOGS"
    fail "Logs missing greet step output ('Hello E2E Test')"
fi

# Verify step 2 output (shout: uppercased greeting from step 1 output)
# The greet step emits OUTPUT: {"greeting": "Hello E2E Test"}
# The shout step receives {{ say-hello.output.greeting }} = "Hello E2E Test"
# and uppercases it to "HELLO E2E TEST"
# This proves: job input -> step 1 -> OUTPUT parsing -> step 2 input templating
if echo "$LOGS" | grep -q "HELLO E2E TEST"; then
    pass "Logs contain shout step output ('HELLO E2E TEST') - proves step-to-step data flow"
else
    echo "Logs:"
    echo "$LOGS"
    fail "Logs missing shout step output ('HELLO E2E TEST') - step-to-step data flow broken"
fi

# Tail envelope and full stream (log-tail-streaming spec § 3.1)
if [ "$(echo "$LOGS_RESP" | jq -r '.truncated')" != "false" ]; then
    echo "$LOGS_RESP" | jq .
    fail "A small log must not be reported as truncated"
fi
pass "Log tail envelope reports truncated=false for a small log"

FULL_LOGS=$(acurl "$BASE_URL/api/jobs/$JOB_ID/logs?full=true")
if echo "$FULL_LOGS" | grep -q "Hello E2E Test"; then
    pass "Full log stream (?full=true) contains the greet output"
else
    echo "$FULL_LOGS"
    fail "Full log stream (?full=true) is missing the greet output"
fi

# --- 7. Test list jobs endpoint ---
info "Testing jobs list endpoint..."
JOBS_RESP=$(acurl "$BASE_URL/api/jobs?limit=10")
JOBS_COUNT=$(echo "$JOBS_RESP" | jq '.items | length')

if [ "$JOBS_COUNT" -lt 1 ]; then
    fail "Expected at least 1 job in list, got $JOBS_COUNT"
fi
pass "Jobs list returned $JOBS_COUNT job(s)"

# --- 8. Run deploy-pipeline task ---
info "Triggering deploy-pipeline task..."
EXEC_RESP2=$(acurl -X POST "$BASE_URL/api/workspaces/default/tasks/deploy-pipeline/execute" \
    -H "Content-Type: application/json" \
    -d '{"input": {"env": "test"}}')

JOB_ID2=$(echo "$EXEC_RESP2" | jq -r '.job_id')
if [ -z "$JOB_ID2" ] || [ "$JOB_ID2" = "null" ]; then
    fail "No job_id returned for deploy-pipeline: $EXEC_RESP2"
fi
pass "Deploy pipeline job created: $JOB_ID2"

info "Waiting for deploy-pipeline to complete..."
POLLED=0
JOB_STATUS2="pending"

while [ "$JOB_STATUS2" != "completed" ] && [ "$JOB_STATUS2" != "failed" ]; do
    sleep 2
    POLLED=$((POLLED + 2))
    if [ "$POLLED" -ge "$MAX_POLL" ]; then
        JOB_DETAIL2=$(acurl "$BASE_URL/api/jobs/$JOB_ID2")
        echo "$JOB_DETAIL2" | jq .
        fail "Deploy pipeline did not complete within ${MAX_POLL}s"
    fi

    JOB_DETAIL2=$(acurl "$BASE_URL/api/jobs/$JOB_ID2")
    JOB_STATUS2=$(echo "$JOB_DETAIL2" | jq -r '.status')
    printf "."
done
echo ""

if [ "$JOB_STATUS2" != "completed" ]; then
    echo "$JOB_DETAIL2" | jq .
    fail "Deploy pipeline failed (status: $JOB_STATUS2)"
fi
pass "Deploy pipeline completed (${POLLED}s)"

# --- 9. Verify deploy-pipeline logs ---
info "Checking deploy-pipeline job logs..."
LOGS_RESP2=$(acurl "$BASE_URL/api/jobs/$JOB_ID2/logs")
LOGS2=$(echo "$LOGS_RESP2" | jq -r '.logs')

if [ -z "$LOGS2" ] || [ "$LOGS2" = "null" ]; then
    echo "Logs response:"
    echo "$LOGS_RESP2" | jq .
    fail "No logs returned for deploy-pipeline job"
fi

# Verify health check step ran
if echo "$LOGS2" | grep -q "Checking system status"; then
    pass "Deploy logs contain health-check output"
else
    echo "Logs:"
    echo "$LOGS2"
    fail "Deploy logs missing health-check output"
fi

# Verify deploy step ran (from actions/deploy.sh)
if echo "$LOGS2" | grep -q "Deployment complete"; then
    pass "Deploy logs contain deployment output"
else
    echo "Logs:"
    echo "$LOGS2"
    fail "Deploy logs missing deployment output"
fi

# Verify notify step ran AND received the correct input value
# The notify cmd is: "echo 'Notification: Deployment to {{ input.env }} completed...'"
# We passed env="test", so it should contain "Deployment to test"
if echo "$LOGS2" | grep -q "Deployment to test completed"; then
    pass "Deploy logs contain notification with correct env input ('test')"
else
    echo "Logs:"
    echo "$LOGS2"
    fail "Deploy logs missing notification with env input - input propagation broken"
fi

# --- 10. Test hooks with Python crash ---
info "Triggering python-crash-with-hook task (expects failure + hook)..."
EXEC_RESP3=$(acurl -X POST "$BASE_URL/api/workspaces/default/tasks/python-crash-with-hook/execute" \
    -H "Content-Type: application/json" \
    -d '{"input": {}}')

JOB_ID3=$(echo "$EXEC_RESP3" | jq -r '.job_id')
if [ -z "$JOB_ID3" ] || [ "$JOB_ID3" = "null" ]; then
    fail "No job_id returned for python-crash-with-hook: $EXEC_RESP3"
fi
pass "Python crash job created: $JOB_ID3"

info "Waiting for python-crash job to fail..."
POLLED=0
JOB_STATUS3="pending"

while [ "$JOB_STATUS3" != "completed" ] && [ "$JOB_STATUS3" != "failed" ]; do
    sleep 2
    POLLED=$((POLLED + 2))
    if [ "$POLLED" -ge "$MAX_POLL" ]; then
        JOB_DETAIL3=$(acurl "$BASE_URL/api/jobs/$JOB_ID3")
        echo "$JOB_DETAIL3" | jq .
        fail "Python crash job did not reach terminal state within ${MAX_POLL}s (status: $JOB_STATUS3)"
    fi

    JOB_DETAIL3=$(acurl "$BASE_URL/api/jobs/$JOB_ID3")
    JOB_STATUS3=$(echo "$JOB_DETAIL3" | jq -r '.status')
    printf "."
done
echo ""

if [ "$JOB_STATUS3" != "failed" ]; then
    echo "$JOB_DETAIL3" | jq .
    fail "Expected python-crash job to fail, got status: $JOB_STATUS3"
fi
pass "Python crash job failed as expected (${POLLED}s)"

# --- 11. Verify Python traceback in error message ---
info "Checking crash step error message..."
STEP_ERROR=$(echo "$JOB_DETAIL3" | jq -r '.steps[] | select(.step_name == "crash") | .error_message')

if echo "$STEP_ERROR" | grep -q "KeyError"; then
    pass "Error message contains Python KeyError exception"
else
    echo "Step error:"
    echo "$STEP_ERROR"
    fail "Error message missing Python KeyError exception"
fi

if echo "$STEP_ERROR" | grep -q "missing_key"; then
    pass "Error message contains the missing key name"
else
    echo "Step error:"
    echo "$STEP_ERROR"
    fail "Error message missing the key name 'missing_key'"
fi

# --- 12. Verify Python traceback in logs ---
info "Checking crash job logs for traceback..."
LOGS_RESP3=$(acurl "$BASE_URL/api/jobs/$JOB_ID3/logs")
LOGS3=$(echo "$LOGS_RESP3" | jq -r '.logs')

if echo "$LOGS3" | grep -q "Traceback"; then
    pass "Logs contain Python Traceback header"
else
    echo "Logs:"
    echo "$LOGS3"
    info "Note: traceback may be in error_message only (stderr captured by worker)"
fi

# --- 13. Verify hook job was created and completed ---
info "Waiting for hook job to appear and complete..."
POLLED=0
HOOK_FOUND=false

while [ "$POLLED" -lt "$MAX_POLL" ]; do
    sleep 2
    POLLED=$((POLLED + 2))

    ALL_JOBS=$(acurl "$BASE_URL/api/jobs?limit=50")
    HOOK_JOB=$(echo "$ALL_JOBS" | jq -r '[.items[] | select(.source_type == "hook")] | if length > 0 then .[0] else null end')

    if [ "$HOOK_JOB" != "null" ] && [ -n "$HOOK_JOB" ]; then
        HOOK_JOB_ID=$(echo "$HOOK_JOB" | jq -r '.job_id')
        HOOK_STATUS=$(echo "$HOOK_JOB" | jq -r '.status')

        if [ "$HOOK_STATUS" = "completed" ] || [ "$HOOK_STATUS" = "failed" ]; then
            HOOK_FOUND=true
            break
        fi
    fi
    printf "."
done
echo ""

if [ "$HOOK_FOUND" != "true" ]; then
    info "All jobs:"
    acurl "$BASE_URL/api/jobs?limit=50" | jq '.items'
    fail "Hook job not found or did not reach terminal state within ${MAX_POLL}s"
fi
pass "Hook job $HOOK_JOB_ID reached status: $HOOK_STATUS"

# Verify hook job has correct source_type and source_id
HOOK_SOURCE_TYPE=$(echo "$HOOK_JOB" | jq -r '.source_type')
if [ "$HOOK_SOURCE_TYPE" = "hook" ]; then
    pass "Hook job source_type is 'hook'"
else
    fail "Hook job source_type should be 'hook', got: $HOOK_SOURCE_TYPE"
fi

# --- 14. Verify hook job logs contain the error context ---
info "Checking hook job logs for error context..."
HOOK_LOGS_RESP=$(acurl "$BASE_URL/api/jobs/$HOOK_JOB_ID/logs")
HOOK_LOGS=$(echo "$HOOK_LOGS_RESP" | jq -r '.logs')

if echo "$HOOK_LOGS" | grep -q "HOOK_FIRED"; then
    pass "Hook job logs contain HOOK_FIRED marker"
else
    echo "Hook logs:"
    echo "$HOOK_LOGS"
    fail "Hook job logs missing HOOK_FIRED marker"
fi

if echo "$HOOK_LOGS" | grep -q "status=failed"; then
    pass "Hook job logs contain status=failed"
else
    echo "Hook logs:"
    echo "$HOOK_LOGS"
    fail "Hook job logs missing status=failed"
fi

if echo "$HOOK_LOGS" | grep -q "KeyError"; then
    pass "Hook job error_message contains Python KeyError (full traceback passed to hook)"
else
    echo "Hook logs:"
    echo "$HOOK_LOGS"
    fail "Hook job error_message missing Python KeyError - traceback not propagated to hook"
fi

# --- 15. State upload + read ---
info "Test: state upload"

# Create a known tarball with a single file
TMPDIR_STATE=$(mktemp -d)
echo "hello from state" > "$TMPDIR_STATE/hello.txt"
tar -czf "$TMPDIR_STATE/state.tar.gz" -C "$TMPDIR_STATE" hello.txt

# Upload the snapshot for the read-state task with a query-param state value
UPLOAD_RESP=$(curl -sf -X POST \
    -H "Authorization: Bearer $TOKEN" \
    -H "Content-Type: application/gzip" \
    --data-binary "@$TMPDIR_STATE/state.tar.gz" \
    "$BASE_URL/api/workspaces/default/tasks/read-state/state?greeting=hi")

SNAP_ID=$(echo "$UPLOAD_RESP" | jq -r '.snapshot_id')
UPLOAD_JOB_ID=$(echo "$UPLOAD_RESP" | jq -r '.job_id')

if [ -z "$SNAP_ID" ] || [ "$SNAP_ID" = "null" ]; then
    fail "State upload failed: $UPLOAD_RESP"
fi
pass "State uploaded: snapshot_id=$SNAP_ID, synthetic job_id=$UPLOAD_JOB_ID"

# Verify the synthetic job is queryable with source_type=upload
JOB_DETAIL_UPLOAD=$(acurl "$BASE_URL/api/jobs/$UPLOAD_JOB_ID")
JOB_SOURCE_TYPE=$(echo "$JOB_DETAIL_UPLOAD" | jq -r '.source_type')
if [ "$JOB_SOURCE_TYPE" != "upload" ]; then
    fail "Expected upload job source_type=upload, got $JOB_SOURCE_TYPE"
fi
pass "Synthetic upload job has source_type=upload"

# Trigger the read-state task and verify it reads the file + state.greeting
EXEC_STATE_RESP=$(acurl -X POST "$BASE_URL/api/workspaces/default/tasks/read-state/execute" \
    -H "Content-Type: application/json" \
    -d '{"input": {}}')
READ_JOB_ID=$(echo "$EXEC_STATE_RESP" | jq -r '.job_id')
if [ -z "$READ_JOB_ID" ] || [ "$READ_JOB_ID" = "null" ]; then
    fail "read-state execute failed: $EXEC_STATE_RESP"
fi

# Poll for completion (use the same MAX_POLL pattern as earlier tests)
READ_POLLED=0
READ_STATUS="pending"
while [ "$READ_POLLED" -lt 60 ]; do
    READ_DETAIL=$(acurl "$BASE_URL/api/jobs/$READ_JOB_ID")
    READ_STATUS=$(echo "$READ_DETAIL" | jq -r '.status')
    if [ "$READ_STATUS" = "completed" ] || [ "$READ_STATUS" = "failed" ]; then
        break
    fi
    sleep 2
    READ_POLLED=$((READ_POLLED + 2))
done

if [ "$READ_STATUS" != "completed" ]; then
    fail "read-state job did not complete: status=$READ_STATUS"
fi
pass "read-state job completed"

# Check job logs for the expected lines
READ_LOGS=$(acurl "$BASE_URL/api/jobs/$READ_JOB_ID/logs")
if ! echo "$READ_LOGS" | grep -q "hello from state"; then
    info "Logs:"
    echo "$READ_LOGS"
    fail "read-state job logs did not contain uploaded file content"
fi
pass "read-state job read uploaded file from \$STATE_DIR"

if ! echo "$READ_LOGS" | grep -q "TEMPLATE_GREETING: hi"; then
    info "Logs:"
    echo "$READ_LOGS"
    fail "read-state job logs did not render state.greeting from query params"
fi
pass "read-state job rendered state.greeting from query param"

# Cleanup
rm -rf "$TMPDIR_STATE"

# --- 15b. STATE: / GLOBAL_STATE: lines printed before a worker log flush ---
# The emit step prints its state lines, sleeps 2 s (past the worker's 1 s log
# push) and exits 0; the next step renders what the snapshot stored.
info "Test: STATE: lines printed before a log flush reach the snapshot"
SL_TOKEN="sl-$(date +%s)-$$"
SL_RESP=$(acurl -X POST "$BASE_URL/api/workspaces/default/tasks/state-lines/execute" \
    -H "Content-Type: application/json" -d "{\"input\": {\"token\": \"$SL_TOKEN\"}}")
SL_JOB_ID=$(echo "$SL_RESP" | jq -r '.job_id')
[ -n "$SL_JOB_ID" ] && [ "$SL_JOB_ID" != "null" ] || fail "state-lines execute failed: $SL_RESP"
SL_POLLED=0; SL_STATUS="pending"
while [ "$SL_STATUS" != "completed" ] && [ "$SL_STATUS" != "failed" ]; do
    sleep 2; SL_POLLED=$((SL_POLLED + 2))
    [ "$SL_POLLED" -lt "$MAX_POLL" ] || { acurl "$BASE_URL/api/jobs/$SL_JOB_ID" | jq .; fail "state-lines did not finish"; }
    SL_DETAIL=$(acurl "$BASE_URL/api/jobs/$SL_JOB_ID"); SL_STATUS=$(echo "$SL_DETAIL" | jq -r '.status'); printf "."
done; echo ""
[ "$SL_STATUS" = "completed" ] || { echo "$SL_DETAIL" | jq .; fail "state-lines failed"; }
SL_LOGS=$(acurl "$BASE_URL/api/jobs/$SL_JOB_ID/logs" | jq -r '.logs')
echo "$SL_LOGS" | grep -q "EARLY_STATE=$SL_TOKEN" \
    || { echo "$SL_LOGS"; fail "task state lost the STATE: line printed before a log flush"; }
echo "$SL_LOGS" | grep -q "EARLY_GLOBAL=$SL_TOKEN" \
    || { echo "$SL_LOGS"; fail "global state lost the GLOBAL_STATE: line printed before a log flush"; }
pass "STATE: and GLOBAL_STATE: lines printed 2 s before the step ended reached the snapshot"

# --- 16. Artifacts: produce, list, download ---
info "Triggering produce-artifacts task..."
EXEC_RESP_ART=$(acurl -X POST "$BASE_URL/api/workspaces/test/tasks/produce-artifacts/execute" \
    -H "Content-Type: application/json" \
    -d '{"input": {}}')

ART_JOB_ID=$(echo "$EXEC_RESP_ART" | jq -r '.job_id')
if [ -z "$ART_JOB_ID" ] || [ "$ART_JOB_ID" = "null" ]; then
    fail "produce-artifacts execute failed: $EXEC_RESP_ART"
fi
pass "produce-artifacts job created: $ART_JOB_ID"

info "Waiting for produce-artifacts job to complete..."
ART_POLLED=0
ART_STATUS="pending"
while [ "$ART_STATUS" != "completed" ] && [ "$ART_STATUS" != "failed" ]; do
    sleep 2
    ART_POLLED=$((ART_POLLED + 2))
    if [ "$ART_POLLED" -ge "$MAX_POLL" ]; then
        acurl "$BASE_URL/api/jobs/$ART_JOB_ID" | jq .
        fail "produce-artifacts did not reach terminal state within ${MAX_POLL}s (status: $ART_STATUS)"
    fi
    ART_DETAIL=$(acurl "$BASE_URL/api/jobs/$ART_JOB_ID")
    ART_STATUS=$(echo "$ART_DETAIL" | jq -r '.status')
    printf "."
done
echo ""

if [ "$ART_STATUS" != "completed" ]; then
    echo "$ART_DETAIL" | jq .
    fail "produce-artifacts job failed (status: $ART_STATUS)"
fi
pass "produce-artifacts job completed (${ART_POLLED}s)"

info "Listing artifacts for job $ART_JOB_ID..."
ARTIFACTS=$(acurl "$BASE_URL/api/jobs/$ART_JOB_ID/artifacts")
ART_COUNT=$(echo "$ARTIFACTS" | jq 'length')
if [ -z "$ART_COUNT" ] || [ "$ART_COUNT" = "null" ] || [ "$ART_COUNT" -lt 1 ]; then
    echo "Artifacts response: $ARTIFACTS"
    fail "Expected >=1 artifact, got: $ART_COUNT"
fi
pass "Found $ART_COUNT artifact(s)"

info "Downloading first artifact..."
ART_URL=$(echo "$ARTIFACTS" | jq -r '.[0].url')
ART_NAME=$(echo "$ARTIFACTS" | jq -r '.[0].name')
if [ -z "$ART_URL" ] || [ "$ART_URL" = "null" ]; then
    echo "Artifacts response: $ARTIFACTS"
    fail "Artifact URL missing from listing"
fi

# URL may be relative (e.g. /api/...) or absolute; prepend $BASE_URL if relative.
case "$ART_URL" in
    http://*|https://*) DL_URL="$ART_URL" ;;
    *) DL_URL="${BASE_URL}${ART_URL}" ;;
esac

DL_PATH="/tmp/stroem-e2e-${ART_JOB_ID}-${ART_NAME//\//_}"
acurl -o "$DL_PATH" "$DL_URL"
if [ ! -s "$DL_PATH" ]; then
    fail "Downloaded artifact is empty: $DL_PATH"
fi
pass "Downloaded artifact '$ART_NAME' ($(wc -c < "$DL_PATH") bytes)"
rm -f "$DL_PATH"

# --- 17. Cross-workspace action reference ---
# xref (in "default") has a single step whose action is "test.remote-cat":
# it must execute using the "test" workspace's files (data/marker.txt),
# which does not exist in "default". This proves the worker executed
# the step with the owner workspace's tarball, not the caller's.
info "Triggering xref task (cross-workspace action reference)..."
EXEC_RESP_XREF=$(acurl -X POST "$BASE_URL/api/workspaces/default/tasks/xref/execute" \
    -H "Content-Type: application/json" \
    -d '{"input": {}}')

XREF_JOB_ID=$(echo "$EXEC_RESP_XREF" | jq -r '.job_id')
if [ -z "$XREF_JOB_ID" ] || [ "$XREF_JOB_ID" = "null" ]; then
    fail "xref execute failed: $EXEC_RESP_XREF"
fi
pass "xref job created: $XREF_JOB_ID"

info "Waiting for xref job to complete..."
XREF_POLLED=0
XREF_STATUS="pending"
while [ "$XREF_STATUS" != "completed" ] && [ "$XREF_STATUS" != "failed" ]; do
    sleep 2
    XREF_POLLED=$((XREF_POLLED + 2))
    if [ "$XREF_POLLED" -ge "$MAX_POLL" ]; then
        acurl "$BASE_URL/api/jobs/$XREF_JOB_ID" | jq .
        fail "xref job did not reach terminal state within ${MAX_POLL}s (status: $XREF_STATUS)"
    fi
    XREF_DETAIL=$(acurl "$BASE_URL/api/jobs/$XREF_JOB_ID")
    XREF_STATUS=$(echo "$XREF_DETAIL" | jq -r '.status')
    printf "."
done
echo ""

if [ "$XREF_STATUS" != "completed" ]; then
    echo "$XREF_DETAIL" | jq .
    fail "xref job failed (status: $XREF_STATUS)"
fi
pass "xref job completed (${XREF_POLLED}s)"

info "Checking xref job logs for cross-workspace file content..."
XREF_LOGS_RESP=$(acurl "$BASE_URL/api/jobs/$XREF_JOB_ID/logs")
XREF_LOGS=$(echo "$XREF_LOGS_RESP" | jq -r '.logs')

if echo "$XREF_LOGS" | grep -q "CROSS_WS_OK"; then
    pass "xref logs contain CROSS_WS_OK - proves the step ran with the 'test' workspace's files"
else
    echo "Logs:"
    echo "$XREF_LOGS"
    fail "xref logs missing CROSS_WS_OK - cross-workspace action did not use owner workspace's files"
fi

# --- 18. Cross-workspace connection reference (shared flag) ---
# xref-conn (in "default") declares `type: test.demo` and defaults to
# `test.demo-shared`; neither the type nor the connection exists in "default".
info "Triggering xref-conn task (cross-workspace shared connection)..."
EXEC_RESP_XCONN=$(acurl -X POST "$BASE_URL/api/workspaces/default/tasks/xref-conn/execute" \
    -H "Content-Type: application/json" \
    -d '{"input": {}}')
XCONN_JOB_ID=$(echo "$EXEC_RESP_XCONN" | jq -r '.job_id')
if [ -z "$XCONN_JOB_ID" ] || [ "$XCONN_JOB_ID" = "null" ]; then
    fail "xref-conn execute failed: $EXEC_RESP_XCONN"
fi
pass "xref-conn job created: $XCONN_JOB_ID"

XCONN_POLLED=0
XCONN_STATUS="pending"
while [ "$XCONN_STATUS" != "completed" ] && [ "$XCONN_STATUS" != "failed" ]; do
    sleep 2
    XCONN_POLLED=$((XCONN_POLLED + 2))
    if [ "$XCONN_POLLED" -ge "$MAX_POLL" ]; then
        acurl "$BASE_URL/api/jobs/$XCONN_JOB_ID" | jq .
        fail "xref-conn job did not reach terminal state within ${MAX_POLL}s"
    fi
    XCONN_DETAIL=$(acurl "$BASE_URL/api/jobs/$XCONN_JOB_ID")
    XCONN_STATUS=$(echo "$XCONN_DETAIL" | jq -r '.status')
    printf "."
done
echo ""
if [ "$XCONN_STATUS" != "completed" ]; then
    echo "$XCONN_DETAIL" | jq .
    fail "xref-conn job failed"
fi
pass "xref-conn job completed (${XCONN_POLLED}s)"

XCONN_LOGS=$(acurl "$BASE_URL/api/jobs/$XCONN_JOB_ID/logs" | jq -r '.logs')
if echo "$XCONN_LOGS" | grep -q "HOST=SHARED_CONN_OK"; then
    pass "xref-conn resolved test.demo-shared in the owner workspace"
else
    echo "$XCONN_LOGS"
    fail "xref-conn logs missing HOST=SHARED_CONN_OK"
fi

if echo "$XCONN_DETAIL" | grep -q "e2e-demo-secret-token-value"; then
    echo "$XCONN_DETAIL" | jq .
    fail "job detail leaked the owner's secret-marked connection token"
else
    pass "job detail redacts the owner's secret-marked token"
fi

info "Triggering xref-conn with an UNSHARED foreign connection (expect 400)..."
# plain curl: `acurl` passes -f, which suppresses output on a 4xx.
XCONN_PRIV_CODE=$(curl -s -o /dev/null -w '%{http_code}' -H "Authorization: Bearer $TOKEN" -X POST \
    "$BASE_URL/api/workspaces/default/tasks/xref-conn/execute" \
    -H "Content-Type: application/json" \
    -d '{"input": {"conn": "test.demo-private"}}')
if [ "$XCONN_PRIV_CODE" = "400" ]; then
    pass "unshared foreign connection rejected with 400"
else
    fail "expected 400 for unshared foreign connection, got $XCONN_PRIV_CODE"
fi

# --- per-edge accept (0.18, replaces the retired continue_when_skipped flag):
# --- a dependent with a tolerant accept set runs past an upstream skip; a
# --- dependent with the default accept set is omitted (unreachable) ---
info "Triggering conditional-report task (per-edge accept)..."
EXEC_RESP_CWS=$(acurl -X POST "$BASE_URL/api/workspaces/test/tasks/conditional-report/execute" \
    -H "Content-Type: application/json" \
    -d '{"input": {}}')
CWS_JOB_ID=$(echo "$EXEC_RESP_CWS" | jq -r '.job_id')
if [ -z "$CWS_JOB_ID" ] || [ "$CWS_JOB_ID" = "null" ]; then
    fail "conditional-report execute failed: $EXEC_RESP_CWS"
fi
pass "conditional-report job created: $CWS_JOB_ID"

info "Waiting for conditional-report job to complete..."
CWS_POLLED=0
CWS_STATUS="pending"
while [ "$CWS_STATUS" != "completed" ] && [ "$CWS_STATUS" != "failed" ]; do
    sleep 2
    CWS_POLLED=$((CWS_POLLED + 2))
    if [ "$CWS_POLLED" -ge "$MAX_POLL" ]; then
        acurl "$BASE_URL/api/jobs/$CWS_JOB_ID" | jq .
        fail "conditional-report did not reach terminal state within ${MAX_POLL}s (status: $CWS_STATUS)"
    fi
    CWS_DETAIL=$(acurl "$BASE_URL/api/jobs/$CWS_JOB_ID")
    CWS_STATUS=$(echo "$CWS_DETAIL" | jq -r '.status')
    printf "."
done
echo ""
if [ "$CWS_STATUS" != "completed" ]; then
    echo "$CWS_DETAIL" | jq .
    fail "conditional-report job failed (status: $CWS_STATUS)"
fi
pass "conditional-report job completed (${CWS_POLLED}s)"

CWS_CHECK=$(echo "$CWS_DETAIL" | jq -r '.steps[] | select(.step_name == "optional-check") | "\(.status)/\(.skip_reason)"')
CWS_REPORT=$(echo "$CWS_DETAIL" | jq -r '.steps[] | select(.step_name == "report") | "\(.status)/\(.skip_reason)"')
CWS_FOLLOW=$(echo "$CWS_DETAIL" | jq -r '.steps[] | select(.step_name == "follow-up") | "\(.status)/\(.skip_reason)"')
CWS_PLAIN=$(echo "$CWS_DETAIL" | jq -r '.steps[] | select(.step_name == "plain-check") | "\(.status)/\(.skip_reason)"')
[ "$CWS_CHECK" = "skipped/condition" ] || { echo "$CWS_DETAIL" | jq .steps; fail "optional-check expected skipped/condition, got $CWS_CHECK"; }
[ "$CWS_PLAIN" = "skipped/condition" ] || { echo "$CWS_DETAIL" | jq .steps; fail "plain-check expected skipped/condition, got $CWS_PLAIN"; }
[ "$CWS_REPORT" = "completed/null" ] || { echo "$CWS_DETAIL" | jq .steps; fail "report expected completed/null, got $CWS_REPORT"; }
[ "$CWS_FOLLOW" = "skipped/unreachable" ] || { echo "$CWS_DETAIL" | jq .steps; fail "follow-up expected skipped/unreachable, got $CWS_FOLLOW"; }
pass "per-edge accept: dependent with a tolerant accept set ran, dependent with the default accept set was omitted"

CWS_PMERGE=$(echo "$CWS_DETAIL" | jq -r '.steps[] | select(.step_name == "plain-merge") | "\(.status)/\(.skip_reason)"')
CWS_CMERGE=$(echo "$CWS_DETAIL" | jq -r '.steps[] | select(.step_name == "cws-merge") | "\(.status)/\(.skip_reason)"')
[ "$CWS_PMERGE" = "skipped/unreachable" ] || { echo "$CWS_DETAIL" | jq .steps; fail "plain-merge expected skipped/unreachable, got $CWS_PMERGE"; }
[ "$CWS_CMERGE" = "completed/null" ] || { echo "$CWS_DETAIL" | jq .steps; fail "cws-merge expected completed/null, got $CWS_CMERGE"; }
pass "strict AND: merge with the default-accept skipped branch omitted, tolerant-accept branch ran"

# --- dependency-conditions `any`/`all` grouping, end to end ---
# fanin-demo: `ranked` depends on `audit` (accept: any, ordering only)
# and an `any: [mirror-a, mirror-b]` group. mirror-a always fails (with its
# own continue_on_failure so that failure alone doesn't fail the job) and
# mirror-b always completes — the any group is satisfied by mirror-b alone,
# so ranked still runs and the job still completes.
info "Triggering fanin-demo task (any/all dependency grouping)..."
EXEC_RESP_FANIN=$(acurl -X POST "$BASE_URL/api/workspaces/test/tasks/fanin-demo/execute" \
    -H "Content-Type: application/json" \
    -d '{"input": {}}')
FANIN_JOB_ID=$(echo "$EXEC_RESP_FANIN" | jq -r '.job_id')
if [ -z "$FANIN_JOB_ID" ] || [ "$FANIN_JOB_ID" = "null" ]; then
    fail "fanin-demo execute failed: $EXEC_RESP_FANIN"
fi
pass "fanin-demo job created: $FANIN_JOB_ID"

info "Waiting for fanin-demo job to complete..."
FANIN_POLLED=0
FANIN_STATUS="pending"
while [ "$FANIN_STATUS" != "completed" ] && [ "$FANIN_STATUS" != "failed" ]; do
    sleep 2
    FANIN_POLLED=$((FANIN_POLLED + 2))
    if [ "$FANIN_POLLED" -ge "$MAX_POLL" ]; then
        acurl "$BASE_URL/api/jobs/$FANIN_JOB_ID" | jq .
        fail "fanin-demo did not reach terminal state within ${MAX_POLL}s (status: $FANIN_STATUS)"
    fi
    FANIN_DETAIL=$(acurl "$BASE_URL/api/jobs/$FANIN_JOB_ID")
    FANIN_STATUS=$(echo "$FANIN_DETAIL" | jq -r '.status')
    printf "."
done
echo ""
if [ "$FANIN_STATUS" != "completed" ]; then
    echo "$FANIN_DETAIL" | jq .
    fail "fanin-demo job failed (status: $FANIN_STATUS)"
fi
pass "fanin-demo job completed (${FANIN_POLLED}s)"

FANIN_MIRROR_A=$(echo "$FANIN_DETAIL" | jq -r '.steps[] | select(.step_name == "mirror-a") | .status')
FANIN_MIRROR_B=$(echo "$FANIN_DETAIL" | jq -r '.steps[] | select(.step_name == "mirror-b") | .status')
FANIN_RANKED=$(echo "$FANIN_DETAIL" | jq -r '.steps[] | select(.step_name == "ranked") | .status')
[ "$FANIN_MIRROR_A" = "failed" ] || { echo "$FANIN_DETAIL" | jq .steps; fail "mirror-a expected failed, got $FANIN_MIRROR_A"; }
[ "$FANIN_MIRROR_B" = "completed" ] || { echo "$FANIN_DETAIL" | jq .steps; fail "mirror-b expected completed, got $FANIN_MIRROR_B"; }
[ "$FANIN_RANKED" = "completed" ] || { echo "$FANIN_DETAIL" | jq .steps; fail "ranked expected completed, got $FANIN_RANKED"; }
pass "any-group fan-in: ranked ran off mirror-b alone, job completed despite mirror-a's failure"

# --- 19. Cross-workspace type: task action ---
# xtask (in "default") calls test.xtask-target; the child must run as a
# "test" job (its files and its secret), and its output must reach the
# parent's next step.
info "Triggering xtask task (cross-workspace type: task)..."
EXEC_RESP_XT=$(acurl -X POST "$BASE_URL/api/workspaces/default/tasks/xtask/execute" \
    -H "Content-Type: application/json" -d '{"input": {}}')
XT_JOB_ID=$(echo "$EXEC_RESP_XT" | jq -r '.job_id')
[ -n "$XT_JOB_ID" ] && [ "$XT_JOB_ID" != "null" ] || fail "xtask execute failed: $EXEC_RESP_XT"
XT_POLLED=0; XT_STATUS="pending"
while [ "$XT_STATUS" != "completed" ] && [ "$XT_STATUS" != "failed" ]; do
    sleep 2; XT_POLLED=$((XT_POLLED + 2))
    [ "$XT_POLLED" -lt "$MAX_POLL" ] || { acurl "$BASE_URL/api/jobs/$XT_JOB_ID" | jq .; fail "xtask did not finish"; }
    XT_DETAIL=$(acurl "$BASE_URL/api/jobs/$XT_JOB_ID"); XT_STATUS=$(echo "$XT_DETAIL" | jq -r '.status'); printf "."
done; echo ""
[ "$XT_STATUS" = "completed" ] || { echo "$XT_DETAIL" | jq .; fail "xtask failed"; }
pass "xtask completed"

XT_CHILD_ID=$(echo "$XT_DETAIL" | jq -r '.steps[] | select(.step_name=="call") | .child_jobs[0].id')
XT_CHILD_WS=$(echo "$XT_DETAIL" | jq -r '.steps[] | select(.step_name=="call") | .child_jobs[0].workspace')
[ "$XT_CHILD_WS" = "test" ] || fail "child workspace is '$XT_CHILD_WS', expected 'test'"
pass "child job $XT_CHILD_ID runs in workspace test"

XT_CHILD_LOGS=$(acurl "$BASE_URL/api/jobs/$XT_CHILD_ID/logs" | jq -r '.logs')
echo "$XT_CHILD_LOGS" | grep -q "XTASK_FILE=CROSS_WS_OK" || fail "child did not read the test workspace's file"
echo "$XT_CHILD_LOGS" | grep -q "XTASK_SECRET=only-in-test-ws" || fail "child did not render the test workspace's secret"
XT_LOGS=$(acurl "$BASE_URL/api/jobs/$XT_JOB_ID/logs" | jq -r '.logs')
echo "$XT_LOGS" | grep -qi "child said yes" || fail "child output did not reach the parent's next step"
pass "cross-workspace task: owner files, owner secret and output propagation verified"

# --- 20. Git refs: action + branch ref, action + tag ref, type: task + ref ---
info "Triggering release-matrix (git workspace 'refs', ref: on steps and a task action)..."
EXEC_RESP_RM=$(acurl -X POST "$BASE_URL/api/workspaces/refs/tasks/release-matrix/execute" \
    -H "Content-Type: application/json" -d '{"input": {}}')
RM_JOB_ID=$(echo "$EXEC_RESP_RM" | jq -r '.job_id')
[ -n "$RM_JOB_ID" ] && [ "$RM_JOB_ID" != "null" ] || fail "release-matrix execute failed: $EXEC_RESP_RM"
RM_POLLED=0; RM_STATUS="pending"
while [ "$RM_STATUS" != "completed" ] && [ "$RM_STATUS" != "failed" ]; do
    sleep 2; RM_POLLED=$((RM_POLLED + 2))
    [ "$RM_POLLED" -lt "$MAX_POLL" ] || { acurl "$BASE_URL/api/jobs/$RM_JOB_ID" | jq .; fail "release-matrix did not finish"; }
    RM_DETAIL=$(acurl "$BASE_URL/api/jobs/$RM_JOB_ID"); RM_STATUS=$(echo "$RM_DETAIL" | jq -r '.status'); printf "."
done; echo ""
[ "$RM_STATUS" = "completed" ] || { echo "$RM_DETAIL" | jq .; fail "release-matrix failed"; }
pass "release-matrix completed"

rm_out() { echo "$RM_DETAIL" | jq -r --arg s "$1" '.steps[] | select(.step_name==$s) | .output.version'; }
[ "$(rm_out from-main)" = "main" ] || fail "from-main ran '$(rm_out from-main)', expected main"
[ "$(rm_out from-branch)" = "branch-r1" ] || fail "from-branch ran '$(rm_out from-branch)', expected branch-r1"
[ "$(rm_out from-tag)" = "tag-v1" ] || fail "from-tag ran '$(rm_out from-tag)', expected tag-v1"
pass "each step ran its own ref's files (main / release/1 / v1.0.0)"

RM_BRANCH_REF=$(echo "$RM_DETAIL" | jq -r '.steps[] | select(.step_name=="from-branch") | .action_ref')
RM_BRANCH_REV=$(echo "$RM_DETAIL" | jq -r '.steps[] | select(.step_name=="from-branch") | .action_revision')
RM_TAG_REV=$(echo "$RM_DETAIL" | jq -r '.steps[] | select(.step_name=="from-tag") | .action_revision')
[ "$RM_BRANCH_REF" = "release/1" ] || fail "from-branch action_ref is '$RM_BRANCH_REF'"
[ "$RM_BRANCH_REV" = "$REFS_R1_SHA" ] || fail "from-branch pinned $RM_BRANCH_REV, expected $REFS_R1_SHA"
[ "$RM_TAG_REV" = "$REFS_TAG_SHA" ] || fail "from-tag pinned $RM_TAG_REV, expected $REFS_TAG_SHA (peeled tag)"
pass "steps are stamped with the resolved commits"

RM_CHILD_ID=$(echo "$RM_DETAIL" | jq -r '.steps[] | select(.step_name=="child") | .child_jobs[0].id')
RM_CHILD=$(acurl "$BASE_URL/api/jobs/$RM_CHILD_ID")
[ "$(echo "$RM_CHILD" | jq -r '.ref')" = "release/1" ] || { echo "$RM_CHILD" | jq .; fail "child job.ref is not release/1"; }
[ "$(echo "$RM_CHILD" | jq -r '.revision')" = "$REFS_R1_SHA" ] || fail "child revision is not release/1's tip"
[ "$(echo "$RM_CHILD" | jq -r '.steps[0].output.version')" = "branch-r1" ] || fail "child did not run release/1's files"
pass "type: task + ref: child job pinned to release/1 ($REFS_R1_SHA)"

# --- 20b. Templated ref: the Run-form input chooses the branch (spec 2026-10-15) ---
info "Triggering pick-version with branch=release/1 (templated ref:)..."
EXEC_RESP_PV=$(acurl -X POST "$BASE_URL/api/workspaces/refs/tasks/pick-version/execute" \
    -H "Content-Type: application/json" -d '{"input": {"branch": "release/1"}}')
PV_JOB_ID=$(echo "$EXEC_RESP_PV" | jq -r '.job_id')
[ -n "$PV_JOB_ID" ] && [ "$PV_JOB_ID" != "null" ] || fail "pick-version execute failed: $EXEC_RESP_PV"
PV_POLLED=0; PV_STATUS="pending"
while [ "$PV_STATUS" != "completed" ] && [ "$PV_STATUS" != "failed" ]; do
    sleep 2; PV_POLLED=$((PV_POLLED + 2))
    [ "$PV_POLLED" -lt "$MAX_POLL" ] || { acurl "$BASE_URL/api/jobs/$PV_JOB_ID" | jq .; fail "pick-version did not finish"; }
    PV_DETAIL=$(acurl "$BASE_URL/api/jobs/$PV_JOB_ID"); PV_STATUS=$(echo "$PV_DETAIL" | jq -r '.status'); printf "."
done; echo ""
[ "$PV_STATUS" = "completed" ] || { echo "$PV_DETAIL" | jq .; fail "pick-version failed"; }
PV_STEP() { echo "$PV_DETAIL" | jq -r --arg f "$1" '.steps[] | select(.step_name=="run") | .[$f]'; }
[ "$(echo "$PV_DETAIL" | jq -r '.steps[] | select(.step_name=="run") | .output.version')" = "branch-r1" ] \
    || fail "pick-version ran '$(echo "$PV_DETAIL" | jq -r '.steps[0].output.version')', expected branch-r1"
[ "$(PV_STEP action_ref)" = "release/1" ] || fail "pick-version action_ref is '$(PV_STEP action_ref)'"
[ "$(PV_STEP action_revision)" = "$REFS_R1_SHA" ] || fail "pick-version pinned $(PV_STEP action_revision), expected $REFS_R1_SHA"
[ "$(PV_STEP ref_template)" = "{{ input.branch }}" ] || fail "pick-version ref_template is '$(PV_STEP ref_template)'"
pass "templated ref: the input chose release/1 ($REFS_R1_SHA)"

info "Triggering pick-version with branch='' (an empty templated ref is no ref)..."
EXEC_RESP_PE=$(acurl -X POST "$BASE_URL/api/workspaces/refs/tasks/pick-version/execute" \
    -H "Content-Type: application/json" -d '{"input": {"branch": ""}}')
PE_JOB_ID=$(echo "$EXEC_RESP_PE" | jq -r '.job_id')
[ -n "$PE_JOB_ID" ] && [ "$PE_JOB_ID" != "null" ] || fail "pick-version (empty) execute failed: $EXEC_RESP_PE"
PE_POLLED=0; PE_STATUS="pending"
while [ "$PE_STATUS" != "completed" ] && [ "$PE_STATUS" != "failed" ]; do
    sleep 2; PE_POLLED=$((PE_POLLED + 2))
    [ "$PE_POLLED" -lt "$MAX_POLL" ] || { acurl "$BASE_URL/api/jobs/$PE_JOB_ID" | jq .; fail "pick-version (empty) did not finish"; }
    PE_DETAIL=$(acurl "$BASE_URL/api/jobs/$PE_JOB_ID"); PE_STATUS=$(echo "$PE_DETAIL" | jq -r '.status'); printf "."
done; echo ""
[ "$PE_STATUS" = "completed" ] || { echo "$PE_DETAIL" | jq .; fail "pick-version (empty) failed"; }
PE_STEP() { echo "$PE_DETAIL" | jq -r --arg f "$1" '.steps[] | select(.step_name=="run") | .[$f]'; }
[ "$(echo "$PE_DETAIL" | jq -r '.steps[] | select(.step_name=="run") | .output.version')" = "main" ] \
    || fail "pick-version (empty) ran '$(echo "$PE_DETAIL" | jq -r '.steps[0].output.version')', expected main"
[ "$(PE_STEP action_ref)" = "null" ] || fail "pick-version (empty) action_ref is '$(PE_STEP action_ref)', expected none"
[ "$(PE_STEP action_revision)" = "null" ] || fail "pick-version (empty) pinned $(PE_STEP action_revision), expected none"
[ "$(echo "$PE_DETAIL" | jq -r '.ref')" = "null" ] || fail "pick-version (empty) job.ref is '$(echo "$PE_DETAIL" | jq -r '.ref')'"
pass "templated ref: an empty value ran the default branch's files, with no pin"

# --- 21. json input type: native values between steps, API object input ---
info "Triggering json-demo (json input type)..."
EXEC_RESP_JS=$(acurl -X POST "$BASE_URL/api/workspaces/default/tasks/json-demo/execute" \
    -H "Content-Type: application/json" -d '{"input": {"payload": {"key": "from-api"}}}')
JS_JOB_ID=$(echo "$EXEC_RESP_JS" | jq -r '.job_id')
[ -n "$JS_JOB_ID" ] && [ "$JS_JOB_ID" != "null" ] || fail "json-demo execute failed: $EXEC_RESP_JS"
JS_POLLED=0; JS_STATUS="pending"
while [ "$JS_STATUS" != "completed" ] && [ "$JS_STATUS" != "failed" ]; do
    sleep 2; JS_POLLED=$((JS_POLLED + 2))
    [ "$JS_POLLED" -lt "$MAX_POLL" ] || { acurl "$BASE_URL/api/jobs/$JS_JOB_ID" | jq .; fail "json-demo did not finish"; }
    JS_DETAIL=$(acurl "$BASE_URL/api/jobs/$JS_JOB_ID"); JS_STATUS=$(echo "$JS_DETAIL" | jq -r '.status'); printf "."
done; echo ""
[ "$JS_STATUS" = "completed" ] || { echo "$JS_DETAIL" | jq .; fail "json-demo failed"; }
JS_LOGS=$(acurl "$BASE_URL/api/jobs/$JS_JOB_ID/logs" | jq -r '.logs')
echo "$JS_LOGS" | grep -q "REGION=eu" || fail "object did not reach the json field"
echo "$JS_LOGS" | grep -q "NEXT=4" || fail "nested number was not native"
echo "$JS_LOGS" | grep -q "COUNT_PLUS=4" || fail "| length did not arrive as a number"
echo "$JS_LOGS" | grep -q "PAYLOAD_KEY=from-api" || fail "API object input did not pass through"
[ "$(echo "$JS_DETAIL" | jq -r '.steps[] | select(.step_name=="use") | .input.count')" = "3" ] \
    || fail "persisted step input count is not the number 3"
pass "json input: native object, number and API object verified end to end"

# --- 22. File inputs: upload, execute, read, download, re-run ---
# No docker step here: the compose worker has only the `script` capability.
info "File inputs: uploading report.csv..."
FI_DIR=$(mktemp -d)
printf 'id,name,score\n1,alpha,10\n2,beta,20\n' > "$FI_DIR/report.csv"
if command -v sha256sum >/dev/null 2>&1; then
    FI_SHA=$(sha256sum "$FI_DIR/report.csv" | cut -d' ' -f1)
else
    FI_SHA=$(shasum -a 256 "$FI_DIR/report.csv" | cut -d' ' -f1)
fi
FI_SIZE=$(wc -c < "$FI_DIR/report.csv" | tr -d ' ')
# Plain curl (not acurl): acurl uses -f, which hides the status code and body of a 4xx.
FI_UP_CODE=$(curl -s -o "$FI_DIR/upload.json" -w '%{http_code}' -X POST \
    -H "Authorization: Bearer $TOKEN" -H "Content-Type: text/csv" \
    --data-binary @"$FI_DIR/report.csv" \
    "$BASE_URL/api/workspaces/default/tasks/file-demo/files?name=report.csv")
[ "$FI_UP_CODE" = "201" ] || { cat "$FI_DIR/upload.json"; fail "file upload answered $FI_UP_CODE, expected 201"; }
FI_ID=$(jq -r '.file_id' "$FI_DIR/upload.json")
echo "$FI_ID" | grep -Eq '^file_[0-9a-f]{32}$' || fail "unexpected file_id: $FI_ID"
[ "$(jq -r '.size_bytes' "$FI_DIR/upload.json")" = "$FI_SIZE" ] || fail "upload size_bytes differs from $FI_SIZE"
[ "$(jq -r '.sha256' "$FI_DIR/upload.json")" = "$FI_SHA" ] || fail "upload sha256 differs from $FI_SHA"
pass "file uploaded: $FI_ID"

# fi_run <input-json> <source_job_id or empty>: execute file-demo, wait, set FI_RUN_JOB / FI_RUN_DETAIL
fi_run() {
    local body resp polled=0 status=pending
    if [ -n "$2" ]; then
        body="{\"input\": $1, \"source_job_id\": \"$2\"}"
    else
        body="{\"input\": $1}"
    fi
    resp=$(acurl -X POST "$BASE_URL/api/workspaces/default/tasks/file-demo/execute" \
        -H "Content-Type: application/json" -d "$body")
    FI_RUN_JOB=$(echo "$resp" | jq -r '.job_id')
    [ -n "$FI_RUN_JOB" ] && [ "$FI_RUN_JOB" != "null" ] || fail "file-demo execute failed: $resp"
    while [ "$status" != "completed" ] && [ "$status" != "failed" ]; do
        sleep 2; polled=$((polled + 2))
        [ "$polled" -lt "$MAX_POLL" ] || { acurl "$BASE_URL/api/jobs/$FI_RUN_JOB" | jq .; fail "file-demo did not finish"; }
        FI_RUN_DETAIL=$(acurl "$BASE_URL/api/jobs/$FI_RUN_JOB"); status=$(echo "$FI_RUN_DETAIL" | jq -r '.status'); printf "."
    done; echo ""
    [ "$status" = "completed" ] || { echo "$FI_RUN_DETAIL" | jq .; fail "file-demo job failed"; }
}

info "Executing file-demo with the uploaded file..."
fi_run "{\"data_file\": \"$FI_ID\"}" ""
FI_JOB1="$FI_RUN_JOB"
FI_LOGS=$(acurl "$BASE_URL/api/jobs/$FI_JOB1/logs" | jq -r '.logs')
echo "$FI_LOGS" | grep -q "$FI_SHA" || fail "step log does not contain the file's SHA-256"
echo "$FI_LOGS" | grep -q "id,name,score" || fail "step log does not contain the file's first line"
pass "step read the file (sha256 and content in the log)"

[ "$(echo "$FI_RUN_DETAIL" | jq -r '.input_files[0].field')" = "data_file" ] || fail "input_files[0].field is not data_file"
[ "$(echo "$FI_RUN_DETAIL" | jq -r '.input_files[0].name')" = "report.csv" ] || fail "input_files[0].name is not report.csv"
pass "job detail lists the input file"

acurl -o "$FI_DIR/downloaded.csv" "$BASE_URL/api/jobs/$FI_JOB1/input-files/data_file"
cmp "$FI_DIR/report.csv" "$FI_DIR/downloaded.csv" || fail "downloaded input file differs from the upload"
pass "input file downloaded byte for byte"

info "Re-running without a new upload..."
fi_run "{\"data_file\": \"$FI_ID\"}" "$FI_JOB1"
[ "$(echo "$FI_RUN_DETAIL" | jq -r '.input_files[0].file_id')" = "$FI_ID" ] || fail "Re-run job has a different file_id"
pass "Re-run completed with the same file_id"

info "Executing with an unknown file id..."
FI_BAD_CODE=$(curl -s -o "$FI_DIR/bad.json" -w '%{http_code}' -X POST \
    -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
    -d '{"input": {"data_file": "file_00000000000000000000000000000000"}}' \
    "$BASE_URL/api/workspaces/default/tasks/file-demo/execute")
[ "$FI_BAD_CODE" = "400" ] || { cat "$FI_DIR/bad.json"; fail "bogus file id answered $FI_BAD_CODE, expected 400"; }
grep -q "Input field 'data_file': the file cannot be used" "$FI_DIR/bad.json" \
    || { cat "$FI_DIR/bad.json"; fail "bogus file id error text unexpected"; }
pass "unknown file id rejected with 400"
rm -rf "$FI_DIR"

# --- 23. Task step retry: a `type: task` step retries with a new child ---
# test.task-retry's `call` step has `retry: { max_attempts: 2 }`. Its child
# fails on the first run (no marker file yet) and passes on the second, so
# the retry loop (`retry_wake`) creates a second child: the parent completes
# with two children, attempts 0 and 1 (spec 2026-12-09, T34).
TR_MARKER="e2e-$(date +%s)-$RANDOM"
info "Triggering task-retry (retry on a type: task step, marker $TR_MARKER)..."
EXEC_RESP_TR=$(acurl -X POST "$BASE_URL/api/workspaces/test/tasks/task-retry/execute" \
    -H "Content-Type: application/json" -d "{\"input\": {\"marker\": \"$TR_MARKER\"}}")
TR_JOB_ID=$(echo "$EXEC_RESP_TR" | jq -r '.job_id')
[ -n "$TR_JOB_ID" ] && [ "$TR_JOB_ID" != "null" ] || fail "task-retry execute failed: $EXEC_RESP_TR"
TR_POLLED=0; TR_STATUS="pending"
while [ "$TR_STATUS" != "completed" ] && [ "$TR_STATUS" != "failed" ]; do
    sleep 2; TR_POLLED=$((TR_POLLED + 2))
    [ "$TR_POLLED" -lt "$MAX_POLL" ] || { acurl "$BASE_URL/api/jobs/$TR_JOB_ID" | jq .; fail "task-retry did not finish"; }
    TR_DETAIL=$(acurl "$BASE_URL/api/jobs/$TR_JOB_ID"); TR_STATUS=$(echo "$TR_DETAIL" | jq -r '.status'); printf "."
done; echo ""
[ "$TR_STATUS" = "completed" ] || { echo "$TR_DETAIL" | jq .; fail "task-retry failed"; }
pass "task-retry completed after a retry"

TR_STEP=$(echo "$TR_DETAIL" | jq '.steps[] | select(.step_name=="call")')
[ "$(echo "$TR_STEP" | jq -r '.retry_attempt')" = "1" ] || { echo "$TR_STEP" | jq .; fail "call step retry_attempt is not 1"; }
[ "$(echo "$TR_STEP" | jq '.retry_history | length')" = "1" ] || { echo "$TR_STEP" | jq .; fail "call step has no retry_history entry"; }
# child_jobs is newest first: attempt 1 (completed), then attempt 0 (failed).
TR_CHILDREN=$(echo "$TR_STEP" | jq -c '[.child_jobs[] | {attempt, status}]')
[ "$TR_CHILDREN" = '[{"attempt":1,"status":"completed"},{"attempt":0,"status":"failed"}]' ] \
    || { echo "$TR_STEP" | jq .; fail "task-retry children are $TR_CHILDREN"; }
pass "two child jobs: attempt 0 failed, attempt 1 completed"

TR_FIRST=$(echo "$TR_STEP" | jq -r '.child_jobs[1].id')
TR_SECOND=$(echo "$TR_STEP" | jq -r '.child_jobs[0].id')
acurl "$BASE_URL/api/jobs/$TR_FIRST/logs" | jq -r '.logs' | grep -q "FLAKY_FIRST_RUN" \
    || fail "the first child did not run the failing branch"
acurl "$BASE_URL/api/jobs/$TR_SECOND/logs" | jq -r '.logs' | grep -q "FLAKY_SECOND_RUN" \
    || fail "the second child did not find the marker file"
pass "task step retry: the first child failed, the retry child passed"

# --- Summary ---
echo ""
echo -e "${GREEN}========================================${NC}"
echo -e "${GREEN}  All E2E tests passed!${NC}"
echo -e "${GREEN}========================================${NC}"
