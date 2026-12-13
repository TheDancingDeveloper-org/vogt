#!/usr/bin/env bash
# Contract test for deploy/graft-checkpoint.sh (WI-5564): a fake graft records
# what the checkpoint script asks of it.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
script="$root/graft-checkpoint.sh"
tmp="$(mktemp -d)"
trap 'find "$tmp" -depth -delete 2>/dev/null || true' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir -p "$tmp/bin" "$tmp/work/.graft"
cat >"$tmp/bin/graft" <<'SH'
#!/bin/sh
printf '%s\n' "$*" >>"$CASE_LOG"
case "$1" in
  status) printf 'line rust-2\nbase abc\n%s\n' "${FAKE_STATUS:-clean}" ;;
  commit) [ -z "${FAKE_COMMIT_FAIL:-}" ] || { echo "refused" >&2; exit 3; } ;;
esac
SH
chmod +x "$tmp/bin/graft"
printf 'secret-token' >"$tmp/token"
state="$tmp/state.env"
printf 'dir=%s\ntoken=%s\n' "$tmp/work" "$tmp/token" >"$state"
export PATH="$tmp/bin:$PATH" CASE_LOG="$tmp/log" VOGT_GRAFT_CHECKPOINT_STATE="$state"

run() { : >"$CASE_LOG"; sh "$script" "$@" 2>"$tmp/err"; }

# A clean workspace commits nothing.
FAKE_STATUS=clean run --reason pre-stop || fail "clean run exited non-zero"
grep -q '^commit' "$CASE_LOG" && fail "clean workspace was committed"

# Changes are committed as a draft, by token file, never with the token in argv.
FAKE_STATUS='M src/lib.rs' run --reason pre-stop || fail "dirty run exited non-zero"
grep -q "^commit -C $tmp/work --token-file $tmp/token --author-kind agent --meta vogt.checkpoint=pre-stop -m vogt checkpoint (pre-stop): " "$CASE_LOG" \
  || fail "unexpected commit call: $(cat "$CASE_LOG")"
grep -q secret-token "$CASE_LOG" "$tmp/err" && fail "token leaked"

# A refused commit never fails the hook.
FAKE_STATUS='M a' FAKE_COMMIT_FAIL=1 run || fail "a failed commit failed the hook"
grep -q 'checkpoint commit failed' "$tmp/err" || fail "failure not reported"

# An unsafe reason is replaced.
FAKE_STATUS='M a' run --reason 'x;rm' || fail "unsafe reason run failed"
grep -q 'vogt.checkpoint=checkpoint' "$CASE_LOG" || fail "unsafe reason kept"

# A held lock skips the run.
mkdir "$state.lock"
FAKE_STATUS='M a' run || fail "locked run failed"
grep -q '^status' "$CASE_LOG" && fail "ran while locked"
rmdir "$state.lock"

# No state file, or no workspace: nothing happens.
VOGT_GRAFT_CHECKPOINT_STATE="$tmp/missing" run || fail "missing state failed"
[ -s "$CASE_LOG" ] && fail "ran without state"
rmdir "$tmp/work/.graft"
FAKE_STATUS='M a' run || fail "no workspace failed"
[ -s "$CASE_LOG" ] && fail "ran without a workspace"
mkdir "$tmp/work/.graft"

# The loop is off at interval 0 and refuses a non-number.
VOGT_GRAFT_CHECKPOINT_INTERVAL=0 run --loop || fail "interval 0 loop failed"
VOGT_GRAFT_CHECKPOINT_INTERVAL=abc run --loop || fail "bad interval loop failed"
grep -q 'whole seconds' "$tmp/err" || fail "bad interval not reported"

echo "graft-checkpoint: ok"
