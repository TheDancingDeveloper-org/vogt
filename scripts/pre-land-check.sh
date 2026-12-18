#!/usr/bin/env bash
# The CI gates a worker skips by running only its touched tests.
#
# Batches 131-134 each landed and then turned the line red on a gate nobody
# ran locally: cargo deny, the engine/MCP route parity test, ruff, or mypy.
# This script runs those gates in the order the workflows run them and stops
# at the first failure with one line and a log path.
#
#     scripts/pre-land-check.sh              # quick: default, no workspace test
#     scripts/pre-land-check.sh --targeted   # path-keyed lint/type/tests for workers
#     scripts/pre-land-check.sh --rust       # add fmt, clippy and nextest
#     scripts/pre-land-check.sh --self-test  # prove a failed gate exits non-zero
#
# `--targeted` is the worker verification tier for 6 GiB pods: it inspects the
# changed paths (from graft, git, or PRE_LAND_CHANGED_FILES) and runs only the
# lint, typecheck, and touched-package/test gates for those surfaces. CI owns
# the full workspace suites.
#
# The commands are copied from `.github/workflows/rust-core.yml` and
# `.github/workflows/ci.yml`; keep them in step by hand.
#
# Environment:
#   CARGO_BUILD_JOBS           cargo parallelism (default 4)
#   PRE_LAND_NICE              nice level for every gate (default 10)
#   PRE_LAND_BASE              git base for changed-file scope
#   PRE_LAND_CHANGED_FILES     newline-separated changed paths (overrides diff)
#   PRE_LAND_RUST_PACKAGES     space-separated crates for --rust/--targeted
#                              (when the committed draft diff cannot be read)
#   PRE_LAND_FORCE_FAIL=<id>   make one gate fail (used by --self-test)
#   PRE_LAND_FORCE_FAIL_STEP=<id>
#                              make one command inside a gate fail (used by
#                              --self-test to prove the gate propagates it)

set -uo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "$0")" && pwd) || exit 1
ROOT=$(cd -- "$SCRIPT_DIR/.." && pwd) || exit 1

MODE=quick
SELF_TEST=0
while [ $# -gt 0 ]; do
    case "$1" in
    --quick)
        MODE=quick
        ;;
    --targeted)
        MODE=targeted
        ;;
    --rust)
        MODE=rust
        ;;
    --self-test)
        SELF_TEST=1
        ;;
    -h | --help)
        sed -n '2,36p' "$0" | sed 's/^# \{0,1\}//'
        exit 0
        ;;
    *)
        echo "pre-land: unknown argument: $1 (expected --quick, --targeted, --rust or --self-test)" >&2
        exit 64
        ;;
    esac
    shift
done

export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}"
NICE_LEVEL="${PRE_LAND_NICE:-10}"
NICE=(nice -n "$NICE_LEVEL")
LOG_DIR=$(mktemp -d "${TMPDIR:-/tmp}/vogt-pre-land.XXXXXX") || {
    echo "pre-land: cannot create a log directory" >&2
    exit 1
}

if [ "$SELF_TEST" -eq 1 ]; then
    output=$(PRE_LAND_FORCE_FAIL=cargo-deny "$0" --quick 2>&1)
    rc=$?
    if [ "$rc" -eq 0 ]; then
        echo "self-test: a forced cargo-deny failure exited 0" >&2
        exit 1
    fi
    if ! printf '%s\n' "$output" | grep -q 'FAIL cargo-deny'; then
        echo "self-test: the failure was not reported as FAIL cargo-deny:" >&2
        printf '%s\n' "$output" >&2
        exit 1
    fi
    echo "self-test: ok (forced cargo-deny failure exited $rc)"

    # --targeted on a docs-only change skips all heavy gates and exits 0.
    output=$(PRE_LAND_CHANGED_FILES="docs/CONTRIBUTING.md" "$0" --targeted 2>&1)
    rc=$?
    if [ "$rc" -ne 0 ]; then
        echo "self-test: --targeted on docs-only change exited $rc:" >&2
        printf '%s\n' "$output" >&2
        exit 1
    fi
    if ! printf '%s\n' "$output" | grep -q 'no targeted code gates matched'; then
        echo "self-test: --targeted on docs-only change did not report no matching gates:" >&2
        printf '%s\n' "$output" >&2
        exit 1
    fi
    echo "self-test: ok (--targeted docs-only skipped heavy gates)"

    # --targeted on a Python file runs ruff-check and skips cargo-deny.
    output=$(PRE_LAND_CHANGED_FILES="src/vogt/cli.py" PRE_LAND_FORCE_FAIL=ruff-check \
        "$0" --targeted 2>&1)
    rc=$?
    if [ "$rc" -eq 0 ] || ! printf '%s\n' "$output" | grep -q 'FAIL ruff-check'; then
        echo "self-test: --targeted on Python file did not run/fail ruff-check:" >&2
        printf '%s\n' "$output" >&2
        exit 1
    fi
    if printf '%s\n' "$output" | grep -q 'cargo-deny'; then
        echo "self-test: --targeted on Python file unexpectedly ran cargo-deny:" >&2
        printf '%s\n' "$output" >&2
        exit 1
    fi
    echo "self-test: ok (--targeted python selected ruff-check, skipped cargo-deny)"

    # --targeted on engine/Cargo.toml runs cargo-deny.
    output=$(PRE_LAND_CHANGED_FILES="engine/Cargo.toml" PRE_LAND_FORCE_FAIL=cargo-deny \
        "$0" --targeted 2>&1)
    rc=$?
    if [ "$rc" -eq 0 ] || ! printf '%s\n' "$output" | grep -q 'FAIL cargo-deny'; then
        echo "self-test: --targeted on engine/Cargo.toml did not run/fail cargo-deny:" >&2
        printf '%s\n' "$output" >&2
        exit 1
    fi
    echo "self-test: ok (--targeted engine/Cargo.toml selected cargo-deny)"
    exit 0
fi

# A one-line reason from a captured log: an error-shaped line when there is
# one, otherwise the last line that is not blank.
gate_reason() {
    local log="$1"
    local reason
    reason=$(grep -E '^pre-land: step failed:' "$log" | tail -n 1)
    if [ -z "$reason" ]; then
        reason=$(grep -E '^(error:|Error:|FAILED|Traceback|KeyError|[A-Za-z]+Error|.*: error:)' "$log" | tail -n 1)
    fi
    if [ -z "$reason" ]; then
        reason=$(grep -v '^[[:space:]]*$' "$log" | tail -n 1)
    fi
    printf '%s' "${reason:0:240}"
}

run_gate() {
    local gate="$1"
    shift
    if [ "${PRE_LAND_FORCE_FAIL:-}" = "$gate" ]; then
        echo "pre-land: $gate: forced failure (PRE_LAND_FORCE_FAIL)" >&2
        echo "pre-land: FAIL $gate: forced failure" >&2
        exit 1
    fi
    printf 'pre-land: %-14s ... ' "$gate"
    local log="$LOG_DIR/$gate.log"
    "$@" >"$log" 2>&1
    local rc=$?
    if [ "$rc" -eq 0 ]; then
        echo "ok"
        return 0
    fi
    echo "FAILED"
    local reason
    reason=$(gate_reason "$log")
    echo "pre-land: FAIL $gate (exit $rc): ${reason:-no output}" >&2
    echo "pre-land: log: $log" >&2
    exit 1
}

# Run one command of a multi-command gate. A non-zero exit is reported with
# the step's name and returned to the gate, so the gate cannot accidentally
# return the status of a later command instead.
run_step() {
    local step="$1"
    shift
    if [ "${PRE_LAND_FORCE_FAIL_STEP:-}" = "$step" ]; then
        echo "pre-land: step failed: $step (forced failure)" >&2
        return 1
    fi
    "$@"
    local rc=$?
    if [ "$rc" -ne 0 ]; then
        echo "pre-land: step failed: $step (exit $rc)" >&2
        return 1
    fi
    return 0
}

cargo_deny_gate() {
    cd "$ROOT/engine" || return 1
    "${NICE[@]}" cargo deny --all-features check || return 1
}

rust_core_image_gate() {
    cd "$ROOT" || return 1
    "${NICE[@]}" python3 scripts/check_rust_core_dockerfile.py || return 1
}

engine_parity_gate() {
    cd "$ROOT" || return 1
    "${NICE[@]}" node scripts/check-engine-files.mjs || return 1
}

route_map_gate() {
    cd "$ROOT" || return 1
    "${NICE[@]}" node web/scripts/check-route-map.mjs || return 1
}

ruff_check_gate() {
    cd "$ROOT" || return 1
    ensure_venv || return 1
    "${NICE[@]}" uv run --no-sync ruff check . || return 1
}

ruff_format_gate() {
    cd "$ROOT" || return 1
    "${NICE[@]}" uv run --no-sync ruff format --check . || return 1
}

mypy_gate() {
    cd "$ROOT" || return 1
    "${NICE[@]}" uv run --no-sync mypy || return 1
}

changed_files() {
    if [ "${PRE_LAND_CHANGED_FILES+x}" = "x" ]; then
        printf '%s\n' "$PRE_LAND_CHANGED_FILES"
        return 0
    fi
    if [ -d "$ROOT/.graft" ] && command -v graft >/dev/null 2>&1; then
        local status_json head base
        status_json=$(cd "$ROOT" && graft status --json 2>/dev/null) || return 1
        head=$(printf '%s' "$status_json" | python3 -c \
            'import json,sys; print(json.load(sys.stdin).get("head") or "")' 2>/dev/null)
        base=$(printf '%s' "$status_json" | python3 -c \
            'import json,sys; print(json.load(sys.stdin).get("base") or "")' 2>/dev/null)
        {
            if [ -n "$head" ] && [ -n "$base" ]; then
                ( cd "$ROOT" && graft diff --json "$base" "$head" 2>/dev/null ) | python3 -c '
import json, sys
try:
    data = json.load(sys.stdin)
except ValueError:
    sys.exit(0)
for key in ("files", "changes"):
    for item in data.get(key) or []:
        if isinstance(item, dict) and item.get("path"):
            print(item["path"])
' 2>/dev/null
            fi
            printf '%s' "$status_json" | python3 -c '
import json, sys
try:
    data = json.load(sys.stdin)
except ValueError:
    sys.exit(0)
for item in data.get("changes") or []:
    if isinstance(item, dict) and item.get("path"):
        print(item["path"])
' 2>/dev/null
        } | awk 'NF && !seen[$0]++'
        return 0
    fi
    if [ -d "$ROOT/.git" ]; then
        local base="${PRE_LAND_BASE:-}"
        if [ -z "$base" ]; then
            base=$(git -C "$ROOT" merge-base HEAD origin/integrate/vogt-next 2>/dev/null ||
                git -C "$ROOT" merge-base HEAD origin/main 2>/dev/null ||
                git -C "$ROOT" rev-parse HEAD~1 2>/dev/null || true)
        fi
        if [ -n "$base" ]; then
            git -C "$ROOT" diff --name-only "$base"
            return 0
        fi
    fi
    return 1
}

ensure_venv() {
    if [ ! -d "$ROOT/.venv" ]; then
        ( cd "$ROOT" && uv sync --locked ) || return 1
    fi
}

python_targeted_pytest_gate() {
    cd "$ROOT" || return 1
    ensure_venv || return 1
    # shellcheck disable=SC2086  # space-separated test paths
    "${NICE[@]}" uv run --no-sync pytest $TARGETED_PYTEST_FILES --no-cov -q || return 1
}

web_typecheck_gate() {
    cd "$ROOT/web" || return 1
    "${NICE[@]}" pnpm typecheck || return 1
}

web_targeted_test_gate() {
    cd "$ROOT/web" || return 1
    # shellcheck disable=SC2086  # space-separated test paths relative to web/
    "${NICE[@]}" pnpm vitest run $TARGETED_WEB_TESTS || return 1
}

shell_syntax_gate() {
    cd "$ROOT" || return 1
    # shellcheck disable=SC2086  # space-separated shell scripts
    for script in $TARGETED_SH_FILES; do
        bash -n "$script" || return 1
    done
}

rust_packages() {
    local files="$1"
    local unknown=0
    local found=()
    local file
    while IFS= read -r file; do
        case "$file" in
        engine/core/*) found+=("vogt-core") ;;
        engine/contract/*) found+=("vogt-engine-contract") ;;
        engine/server/*) found+=("vogt-engine-server") ;;
        engine/session-agent/*) found+=("vogt-session-agent") ;;
        engine/*) unknown=1 ;;
        esac
    done <<<"$files"
    if [ "$unknown" -eq 1 ] || [ "${#found[@]}" -eq 0 ]; then
        printf '%s' "--workspace"
        return
    fi
    printf '%s\n' "${found[@]}" | sort -u | sed 's/^/-p /' | tr '\n' ' '
}

rust_gate() {
    cd "$ROOT/engine" || return 1
    "${NICE[@]}" cargo fmt --all -- --check || return 1
    local files scope
    if [ -n "${PRE_LAND_RUST_PACKAGES:-}" ]; then
        scope=""
        # shellcheck disable=SC2086  # a space-separated package list on purpose
        for package in $PRE_LAND_RUST_PACKAGES; do
            scope="$scope -p $package"
        done
    else
        if ! files=$(changed_files); then
            echo "cannot read the changed files (graft auth for a committed draft);" >&2
            echo "set PRE_LAND_RUST_PACKAGES or run --rust before g commit" >&2
            return 1
        fi
        if ! printf '%s\n' "$files" | grep -q '^engine/'; then
            echo "no engine files changed; clippy and nextest skipped" >&2
            return 0
        fi
        scope=$(rust_packages "$files")
    fi
    # shellcheck disable=SC2086  # the -p list is cargo's own words on purpose
    "${NICE[@]}" cargo clippy --locked $scope --all-targets -- -D warnings || return 1
    if ! command -v cargo-nextest >/dev/null 2>&1; then
        echo "cargo-nextest is not installed (cargo install --locked cargo-nextest --version 0.9.103)" >&2
        return 1
    fi
    case " $scope " in
    *" --workspace "* | *" -p vogt-engine-server "*)
        "${NICE[@]}" cargo build --locked -p vogt-core || return 1
        ;;
    esac
    # shellcheck disable=SC2086  # the -p list is cargo's own words on purpose
    "${NICE[@]}" cargo nextest run --locked $scope --no-fail-fast || return 1
}

run_targeted_gates() {
    local files
    if ! files=$(changed_files); then
        echo "pre-land: cannot read changed files; set PRE_LAND_CHANGED_FILES or run --quick" >&2
        exit 1
    fi

    local run_python=0
    local run_engine_parity=0
    local run_route_map=0
    local run_rust=0
    local run_cargo_deny=0
    local run_rust_core_image=0
    local run_web=0
    local gates_ran=0
    TARGETED_PYTEST_FILES=""
    TARGETED_WEB_TESTS=""
    TARGETED_SH_FILES=""

    local file
    while IFS= read -r file; do
        [ -n "$file" ] || continue
        case "$file" in
        tests/fixtures/engine_parity.json)
            run_engine_parity=1
            ;;
        tests/fixtures/registry.json)
            run_engine_parity=1
            run_route_map=1
            ;;
        scripts/check-engine-files.mjs)
            run_engine_parity=1
            ;;
        src/vogt/registry/*)
            run_python=1
            run_engine_parity=1
            ;;
        src/vogt/* | pyproject.toml | uv.lock | scripts/*.py)
            run_python=1
            ;;
        tests/*)
            run_python=1
            case "$file" in
            tests/test_*.py | tests/*/test_*.py)
                if [ -f "$ROOT/$file" ]; then
                    TARGETED_PYTEST_FILES="$TARGETED_PYTEST_FILES $file"
                fi
                ;;
            esac
            ;;
        engine/Cargo.toml | engine/Cargo.lock | engine/deny.toml | engine/*/Cargo.toml)
            run_rust=1
            run_cargo_deny=1
            ;;
        engine/Dockerfile*)
            run_rust_core_image=1
            ;;
        engine/core/*)
            run_rust=1
            ;;
        engine/server/*)
            run_rust=1
            run_engine_parity=1
            ;;
        engine/*)
            run_rust=1
            ;;
        web/*)
            run_web=1
            run_route_map=1
            case "$file" in
            web/*.test.ts | web/*.test.tsx | web/*/*.test.ts | web/*/*.test.tsx | web/*/*/*.test.ts | web/*/*/*.test.tsx | web/*/*/*/*.test.ts | web/*/*/*/*.test.tsx)
                if [ -f "$ROOT/$file" ]; then
                    TARGETED_WEB_TESTS="$TARGETED_WEB_TESTS ${file#web/}"
                fi
                ;;
            esac
            ;;
        scripts/*.sh)
            if [ -f "$ROOT/$file" ]; then
                TARGETED_SH_FILES="$TARGETED_SH_FILES $file"
            fi
            ;;
        esac
        case "$file" in
        scripts/check_rust_core_dockerfile.py)
            run_rust_core_image=1
            ;;
        esac
    done <<<"$files"

    if [ -n "$TARGETED_SH_FILES" ]; then
        run_gate shell-syntax shell_syntax_gate
        gates_ran=1
    fi
    if [ "$run_cargo_deny" -eq 1 ]; then
        run_gate cargo-deny cargo_deny_gate
        gates_ran=1
    fi
    if [ "$run_rust_core_image" -eq 1 ]; then
        run_gate rust-core-image rust_core_image_gate
        gates_ran=1
    fi
    if [ "$run_engine_parity" -eq 1 ]; then
        run_gate engine-parity engine_parity_gate
        gates_ran=1
    fi
    if [ "$run_route_map" -eq 1 ]; then
        run_gate route-map route_map_gate
        gates_ran=1
    fi
    if [ "$run_python" -eq 1 ]; then
        ensure_venv || exit 1
        run_gate ruff-check ruff_check_gate
        run_gate ruff-format ruff_format_gate
        run_gate mypy mypy_gate
        gates_ran=1
        if [ -n "$TARGETED_PYTEST_FILES" ]; then
            run_gate pytest-targeted python_targeted_pytest_gate
        fi
    fi
    if [ "$run_rust" -eq 1 ]; then
        run_gate rust rust_gate
        gates_ran=1
    fi
    if [ "$run_web" -eq 1 ]; then
        run_gate web-typecheck web_typecheck_gate
        gates_ran=1
        if [ -n "$TARGETED_WEB_TESTS" ]; then
            run_gate web-test web_targeted_test_gate
        fi
    fi

    if [ "$gates_ran" -eq 0 ]; then
        echo "pre-land: no targeted code gates matched changed paths"
    fi
}

echo "pre-land: $MODE mode, CARGO_BUILD_JOBS=$CARGO_BUILD_JOBS, nice $NICE_LEVEL"

if [ "$MODE" = targeted ]; then
    run_targeted_gates
else
    run_gate cargo-deny cargo_deny_gate
    run_gate rust-core-image rust_core_image_gate
    run_gate engine-parity engine_parity_gate
    run_gate route-map route_map_gate
    run_gate ruff-check ruff_check_gate
    run_gate ruff-format ruff_format_gate
    run_gate mypy mypy_gate

    if [ "$MODE" = rust ]; then
        run_gate rust rust_gate
    fi
fi

echo "pre-land: every gate passed"
