#!/usr/bin/env bash
# Entrypoint contract test: fake curl (bootstrap JSON), fake graft, fake agent.
# The real-engine counterpart is pod_stream::real_entrypoint_* in
# server/tests/integration.rs.
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
entry="$root/session-entrypoint.sh"
tmp="$(mktemp -d)"
trap 'find "$tmp" -depth -delete 2>/dev/null || true' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
BOOT=bootstrap-secret-value
SESSION=session-secret-value

make_bin() {
  local dir=$1
  mkdir -p "$dir/bin"
  cat >"$dir/bin/curl" <<'SH'
#!/bin/sh
# Records the request body and bearer config; answers like the engine would.
body=""; cfg=""
while [ $# -gt 0 ]; do
  case "$1" in
    --data-binary) body=${2#@}; shift ;;
    --config) cfg=$2; shift ;;
  esac
  shift
done
[ -n "$body" ] && cp "$body" "$CASE_DIR/request.json"
[ -n "$cfg" ] && cp "$cfg" "$CASE_DIR/auth.cfg"
if [ -n "${REFUSE_FIRST:-}" ]; then
  n=$(cat "$CASE_DIR/attempts" 2>/dev/null || echo 0); n=$((n + 1)); echo "$n" >"$CASE_DIR/attempts"
  [ "$n" -gt "$REFUSE_FIRST" ] || { echo "connection refused" >&2; exit 7; }
fi
[ "${BOOT_MODE:-ok}" != 401 ] || { echo unauthorized >&2; exit 22; }
graft=""; [ -z "${GRAFT_TOKEN:-}" ] || graft=$(printf ',"source_token":"%s"' "$GRAFT_TOKEN")
[ -z "${GRAFT_SESSION:-}" ] || graft="$graft,$(printf '"graft_session":"%s"' "$GRAFT_SESSION")"
[ -z "${MCP_CONFIG:-}" ] || graft="$graft,\"mcp_config\":$MCP_CONFIG"
[ -z "${CODEX_CONFIG:-}" ] || graft="$graft,\"codex_config\":$(printf %s "$CODEX_CONFIG" | jq -Rs .)"
[ -z "${OPENCODE_CONFIG:-}" ] || graft="$graft,\"opencode_config\":$OPENCODE_CONFIG"
bundle=${BUNDLE_JSON:-"{\"sub/.credentials.json\":\"$(printf bundle | base64)\"}"}
env_json=${ENV_JSON:-"{\"VOGT_SESSION_ID\":\"s1\",\"VOGT_BOOTSTRAP_TOKEN\":\"$(cat "$CASE_DIR/boot")\"}"}
printf '{"session_token":"%s"%s,"source":%s,"bundle":%s,"env":%s,"agent_env":{"EXTRA":"yes","VOGT_SESSION_ID":"caller"},"brief":"hello brief"}' \
  "$(cat "$CASE_DIR/session")" "$graft" "$SOURCE_JSON" "$bundle" "$env_json"
SH
  cat >"$dir/bin/graft" <<'SH'
#!/bin/sh
[ "${CLONE_FAIL:-0}" = 0 ] || exit 9
case " $* " in *" clone "*)
  printf '%s\n' "$*" >"$CASE_DIR/graft.args"
  # What the clone step's shell sees: the caller's own environment must not
  # be in it yet (WI-3883 review: GRAFT_ENDPOINT would steal the token).
  env >"$CASE_DIR/graft.env"
  if [ "$1" = --token-file ]; then cp "$2" "$CASE_DIR/graft.token"; fi ;;
esac
dest="$CASE_DIR/work"
after_clone=0
while [ $# -gt 0 ]; do
  if [ "$after_clone" -gt 0 ]; then
    after_clone=$((after_clone + 1))
    if [ "$after_clone" = 3 ]; then dest=$1; break; fi
  fi
  case "$1" in
    clone) after_clone=1 ;;
    log) printf '%s\n' '{"changesets":[{"id":"tip1","subject":"tip change (WI-1)"}],"next":"par1"}'; exit 0 ;;
    diff)
      if [ "${DIFF_IGNORED:-0}" = 1 ]; then
        printf 'put file tracked.txt\n--- a/tracked.txt\n+++ b/tracked.txt\n@@ -1 +1 @@\n-old-ignored\n+new-ignored\n'
      else
        printf 'put file a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-old\n+new\n'
      fi
      exit 0 ;;
  esac
  shift
done
mkdir -p "$dest"
printf 'new\n' >"$dest/a.txt"
printf 'tracked.txt\n' >"$dest/.gitignore"
printf 'new-ignored\n' >"$dest/tracked.txt"
mkdir -p "$dest/.graft" "$dest/.vogt"
printf 'graft state\n' >"$dest/.graft/state"
printf 'vogt state\n' >"$dest/.vogt/state"
SH
  cat >"$dir/bin/vogt-session-agent" <<'SH'
#!/bin/sh
env >"$CASE_DIR/agent.env"
# WI-5001: a fake agy that rotates its login, or another pod storing first.
[ -z "${AGENT_ROTATE:-}" ] || printf '%s' "$AGENT_ROTATE" >"$HOME/.gemini/antigravity-cli/antigravity-oauth-token"
[ -z "${OTHER_POD_STORES:-}" ] || printf '%s' "$OTHER_POD_STORES" >"$CASE_DIR/secrets/$OTHER_POD_VAR"
printf 'agent:%s:%s\n' "$VOGT_SESSION_CWD" "$(cat "$VOGT_SESSION_BRIEF_FILE")"
exit "${AGENT_EXIT:-0}"
SH
  # The broker helper (WI-4517): answers `fetch NAME` from $CASE_DIR/secrets,
  # refuses like the engine for a name it has none for, and records each call.
  cat >"$dir/bin/vogt-agent-auth" <<'SH'
#!/bin/sh
printf '%s\n' "$*" >>"$CASE_DIR/agent-auth.calls"
if [ "$1" = store ]; then cat >"$CASE_DIR/secrets/$2"; : >"$CASE_DIR/stored.$2"; exit 0; fi
[ "$1" = fetch ] || exit 2
[ -r "$VOGT_SESSION_TOKEN_FILE" ] || { echo "vogt-agent-auth: no broker credential" >&2; exit 1; }
[ -r "$CASE_DIR/secrets/$2" ] || { echo "vogt-agent-auth: secret broker refused $2 (HTTP 403): not in the manifest" >&2; exit 1; }
# PAR_BARRIER=N: wait (20 s cap) until N fetches have started, which only
# happens when they run concurrently.
if [ -n "${PAR_BARRIER:-}" ]; then
  : >"$CASE_DIR/started.$2"; i=0
  while [ "$(ls "$CASE_DIR" | grep -c '^started\.')" -lt "$PAR_BARRIER" ]; do
    i=$((i + 1)); [ "$i" -lt 200 ] || { echo "vogt-agent-auth: fetches did not overlap" >&2; exit 1; }
    sleep 0.1
  done
fi
cat "$CASE_DIR/secrets/$2"
SH
  # The two hook scripts the image installs: record how the entrypoint ran them.
  for hook in vogt-claude-session-hook vogt-policy-hook; do
    # shellcheck disable=SC2016 # the stub's own $-expressions stay literal
    printf '#!/bin/sh\nprintf "%%s\\n" "$*" >>"$CASE_DIR/%s.calls"\nprintf "%%s\\n" "$0" >>"$CLAUDE_CONFIG_DIR/settings.json"\n' "$hook" >"$dir/bin/$hook"
  done
  # The agy side of vogt-policy-hook, like the real one: install-policy-agy
  # writes the hooks.json entry and `agy` denies an unreadable payload.
  # AGY_HOOK=noentry|broken|nonexec|absent breaks one link of that chain.
  cat >"$dir/bin/vogt-policy-hook" <<'SH'
#!/bin/sh
printf '%s\n' "$*" >>"$CASE_DIR/vogt-policy-hook.calls"
case "$1" in
  install-policy-agy)
    [ "${AGY_HOOK:-ok}" != noentry ] || exit 0
    mkdir -p "$HOME/.gemini/config"
    printf '{"vogt-policy":{"PreToolUse":[{"matcher":"*","hooks":[{"type":"command","command":"%s agy"}]}]}}' "$0" >"$HOME/.gemini/config/hooks.json"
    [ "${AGY_HOOK:-ok}" != nonexec ] || chmod 0644 "$0"
    exit 0 ;;
  agy)
    cat >/dev/null
    [ "${AGY_HOOK:-ok}" != broken ] || { echo oops; exit 0; }
    printf '{"decision":"deny","reason":"unreadable"}'; exit 0 ;;
esac
printf '%s\n' "$0" >>"$CLAUDE_CONFIG_DIR/settings.json"
SH
  chmod +x "$dir/bin/"*
  [ "${AGY_HOOK:-ok}" != absent ] || rm -f "$dir/bin/vogt-policy-hook"
  if [ "${INSTALL_ASKPASS:-0}" = 1 ]; then
    ln -s "$root/git-askpass.sh" "$dir/bin/vogt-git-askpass"
  fi
}
run_case() {
  local dir=$1; shift
  mkdir -p "$dir/tmp"
  make_bin "$dir"
  printf %s "$BOOT" >"$dir/boot"; printf %s "$SESSION" >"$dir/session"
  # The engine mounts the credential from a Secret; the pod env has the path.
  [ -e "$dir/bootstrap-token" ] || printf %s "$BOOT" >"$dir/bootstrap-token"
  mkdir -p "$dir/home"
  env -i PATH="$dir/bin:/usr/bin:/bin" HOME="$dir/home" TMPDIR="$dir/tmp" CASE_DIR="$dir" AGY_HOOK="${AGY_HOOK:-ok}" \
    VOGT_ENGINE_URL=http://engine VOGT_SESSION_ID=s1 VOGT_BOOTSTRAP_TOKEN_FILE="$dir/bootstrap-token" \
    SOURCE_JSON='{"location":{"kind":"graft","endpoint":"http://graft","repo":"vogt"},"ref":"rust-2","landing":"line"}' \
    VOGT_SOURCE_JSON='{"location":{"kind":"graft","endpoint":"http://graft","repo":"vogt"},"ref":"rust-2","landing":"line"}' VOGT_CLI=claude \
    VOGT_CLONE_DIR="$dir/work" VOGT_WORK_DIR="$dir/work" VOGT_SESSION_TOKEN_FILE="$dir/run/session-token" \
    CLAUDE_CONFIG_DIR="$dir/claude" GRAFT_TOKEN=default-graft-token-value "$@" "$entry"
}

# shellcheck disable=SC2016 # ${VOGT_HTTP_TOKEN} is Claude Code's to expand
MCP='{"mcpServers":{"vogt":{"type":"http","url":"https://e/mcp","headers":{"Authorization":"Bearer ${VOGT_HTTP_TOKEN}"}}}}'
CLAUDE_BUNDLE=$(jq -nc \
  --arg credentials "$(printf credentials | base64 -w0)" \
  --arg config "$(printf '%s' '{"hasCompletedOnboarding":true,"theme":"dark","projects":{"/work":{"hasTrustDialogAccepted":true,"hasClaudeMdExternalIncludesApproved":true,"hasClaudeMdExternalIncludesWarningShown":true}}}' | base64 -w0)" \
  --arg nested "$(printf bundle | base64 -w0)" \
  '{".credentials.json":$credentials,".claude.json":$config,"sub/.credentials.json":$nested}')
out=$(run_case "$tmp/happy" VOGT_SESSION_COMMAND='["sleep","1"]' GRAFT_TOKEN=graft-secret-value GRAFT_SESSION=ses_TEST BUNDLE_JSON="$CLAUDE_BUNDLE" MCP_CONFIG="$MCP" VOGT_EXTRA_CA_FILE=/etc/ca.pem VOGT_CLAUDE_SETTINGS_FILE=off 2>&1) || fail "happy path: $out"
grep -q "agent:$tmp/happy/work:hello brief" <<<"$out" || fail "agent did not receive bootstrap state"
jq -e '.session_id=="s1" and .source.location.kind=="graft" and .source.location.repo=="vogt" and .source.ref=="rust-2" and .cli=="claude"' \
  "$tmp/happy/request.json" >/dev/null || fail "bootstrap request body"
[[ $(stat -c %a "$tmp/happy/run/session-token") == 600 ]] || fail "token mode"
[[ $(<"$tmp/happy/run/session-token") == "$SESSION" ]] || fail "token content"
[[ $(stat -c %a "$tmp/happy/claude/sub/.credentials.json") == 600 ]] || fail "bundle mode"
[[ $(<"$tmp/happy/claude/.credentials.json") == credentials ]] || fail "account credentials not installed"
jq -e '.hasCompletedOnboarding == true and .theme == "dark"
  and .projects["/work"].hasTrustDialogAccepted == true
  and .projects["/work"].hasClaudeMdExternalIncludesApproved == true
  and .projects["/work"].hasClaudeMdExternalIncludesWarningShown == true' \
  "$tmp/happy/claude/.claude.json" >/dev/null || fail "Claude onboarding/trust config not installed"
grep -q "clone vogt $tmp/happy/work --line rust-2" "$tmp/happy/graft.args" || fail "clone args"

# WI-4832: with CLAUDE_CODE_OAUTH_TOKEN in the pod, a stray top-level login
# file is removed (the token signs in, nothing refreshes), the onboarding
# config stays, and the signed-out warning is not printed.
oauth_out=$(run_case "$tmp/oauth" VOGT_SESSION_COMMAND='["sleep","1"]' BUNDLE_JSON="$CLAUDE_BUNDLE" CLAUDE_CODE_OAUTH_TOKEN=oauth-secret-value 2>&1) || fail "token path: $oauth_out"
[[ ! -e "$tmp/oauth/claude/.credentials.json" ]] || fail "token pod kept .credentials.json"
[[ -f "$tmp/oauth/claude/.claude.json" ]] || fail "token pod lost the onboarding config"
grep -q 'no Claude Code credentials' <<<"$oauth_out" && fail "token pod warned it was signed out"
grep -q oauth-secret-value <<<"$oauth_out" && fail "token printed"
# WI-3356: /work is a git repository whose last commit is the line's tip
# changeset, with no remote, so git log -1 -p, git diff and git status work.
w="$tmp/happy/work"
[[ $(git -C "$w" log -1 --format=%s) == "tip change (WI-1)" ]] || fail "git view: tip subject"
git -C "$w" log -1 -p | grep -q '^+new$' || fail "git view: tip patch"
git -C "$w" log -1 -p | grep -q '^-old$' || fail "git view: tip patch removal"
[[ $(git -C "$w" rev-list --count HEAD) == 2 ]] || fail "git view: expected baseline plus tip"
[[ -z $(git -C "$w" status --porcelain) ]] || fail "git view: tree not clean"
[[ -z $(git -C "$w" ls-files .graft .vogt) ]] || fail "git view: runtime state tracked"
[[ $(<"$w/.vogt/.gitignore") == '*' ]] || fail "graft view: .vogt is not ignored"
[[ -z $(git -C "$w" remote) ]] || fail "git view: a remote would allow a push"
# WI-4040: /work is trusted by exactly its own path (no wildcard), so git in
# the session does not refuse it with "dubious ownership".
[[ $(HOME="$tmp/happy/home" git config --global --get-all safe.directory) == "$w" ]] \
  || fail "safe.directory is not the exact clone path"
! HOME="$tmp/happy/home" git config --global --get-all safe.directory | grep -q '^\*$' \
  || fail "a wildcard safe.directory was added"
HOME="$tmp/happy/home" git -C "$w" status --porcelain >/dev/null || fail "git status refused /work"
[[ $(<"$w/a.txt") == new ]] || fail "git view: files changed"
grep -q '^session-entrypoint: step git-view$' <<<"$out" || fail "git-view step marker"
! grep -q "$BOOT" "$tmp/happy/agent.env" || fail "bootstrap token reached the agent"
! grep -q "VOGT_BOOTSTRAP_TOKEN" "$tmp/happy/agent.env" || fail "bootstrap name re-exported"
grep -q '^EXTRA=yes$' "$tmp/happy/agent.env" || fail "caller env did not reach the agent"
# WI-3883 review: the caller's env is applied at the agent's exec only, so the
# clone step's shell does not see it; and the engine's own value wins.
[ -e "$tmp/happy/graft.env" ] || fail "clone step recorded no env"
! grep -q '^EXTRA=' "$tmp/happy/graft.env" || fail "caller env reached the clone step"
grep -q '^VOGT_SESSION_ID=s1$' "$tmp/happy/agent.env" || fail "engine env did not win over the caller's"
! grep -q '^VOGT_SESSION_ID=caller$' "$tmp/happy/agent.env" || fail "caller env overrode the engine's"
! grep -Eq "$BOOT|$SESSION|graft-secret-value|default-graft-token-value" <<<"$out" || fail "secret in output"
for step in bootstrap session-token account-bundle brokered-env claude-config source-token clone brief handoff; do
  grep -q "^session-entrypoint: step $step$" <<<"$out" || fail "step marker $step"
done
grep -Eq '^vogt_session_boot_seconds [0-9]+$' <<<"$out" || fail "boot seconds metric"
# A graft token in the bootstrap response is kept where `g` reads it: the
# session's own directory under the graft config, mode 0600, with a config that
# names the same endpoint and token file. This is what graft clones with.
graft_home="$tmp/happy/home/.config/graft"
graft_token="$graft_home/sessions/ses_TEST/trial-1.token"
[[ $(<"$graft_token") == graft-secret-value ]] || fail "graft token content"
[[ $(stat -c %a "$graft_token") == 600 ]] || fail "graft token mode"
[[ $(stat -c %a "$graft_home/sessions/ses_TEST") == 700 ]] || fail "graft session dir mode"
[[ $(stat -c %a "$graft_home/config.toml") == 600 ]] || fail "graft config mode"
grep -q '^default_server = "vogt-session"$' "$graft_home/config.toml" || fail "graft config server"
grep -q '^endpoint = "http://graft"$' "$graft_home/config.toml" || fail "graft config endpoint"
grep -q "^token_file = \"$graft_token\"$" "$graft_home/config.toml" || fail "graft config token file"
! grep -q 'graft-secret-value' "$graft_home/config.toml" || fail "graft token value in the config"
[[ $(<"$tmp/happy/graft.token") == graft-secret-value ]] || fail "clone did not use the graft token"
grep -q 'clone vogt '"$tmp/happy/work"' --line rust-2' "$tmp/happy/graft.args" || fail "default project clone scope"
grep -q "^VOGT_GRAFT_TOKEN_FILE=$graft_token$" "$tmp/happy/agent.env" || fail "graft token file not exported"
grep -q '^GRAFT_SESSION_ID=ses_TEST$' "$tmp/happy/agent.env" || fail "graft session id not exported"
! grep -v '^GRAFT_TOKEN=' "$tmp/happy/agent.env" | grep -q 'graft-secret-value' || fail "graft token value reached the agent env"
# Without a session id from the core, the token dir falls back to the pod's
# session id so the path still matches what `g` reads there.
run_case "$tmp/graft-nosession" GRAFT_TOKEN=graft-secret-value >/dev/null 2>&1 || fail "graft token without a session ref"
[[ $(<"$tmp/graft-nosession/home/.config/graft/sessions/s1/trial-1.token") == graft-secret-value ]] || fail "fallback graft token path"
grep -q '^GRAFT_SESSION_ID=s1$' "$tmp/graft-nosession/agent.env" || fail "fallback graft session id not exported"
if run_case "$tmp/graft-unsafe" GRAFT_TOKEN=graft-secret-value GRAFT_SESSION='../../escape' >"$tmp/graft-unsafe.out" 2>&1; then fail "unsafe graft session id succeeded"; fi
grep -q 'unsafe graft session id' "$tmp/graft-unsafe.out" || fail "unsafe graft session id not reported"
# A Claude session's MCP config lands in its own 0600 file beside the session
# token and is named to the session agent; both hooks are installed once.
[[ $(stat -c %a "$tmp/happy/run/mcp.json") == 600 ]] || fail "mcp config mode"
jq -e '.mcpServers.vogt.headers.Authorization=="Bearer ${VOGT_HTTP_TOKEN}"' "$tmp/happy/run/mcp.json" >/dev/null || fail "mcp config content"
uc=$(find "$tmp/happy" -name .claude.json -type f | head -1)
if [[ -z $uc ]] || ! jq -e '.mcpServers.vogt.url=="https://e/mcp"' "$uc" >/dev/null; then
  fail "vogt not registered at user scope (WI-4327)"
fi
# A stale read-only registration from an older image (its wrapper is not
# installed here) is dropped; an installed one and a hand-added server stay.
STALE_BUNDLE=$(jq -nc --arg config "$(jq -nc '{mcpServers:{
    "github-ro":{type:"stdio",command:"/nonexistent/vogt-readonly-mcp",args:["github"]},
    "k8s-ro":{type:"stdio",command:"/bin/sh",args:["k8s"]},
    "mine":{type:"stdio",command:"/nonexistent/mine"}}}' | base64 -w0)" '{".claude.json":$config}')
run_case "$tmp/stale" BUNDLE_JSON="$STALE_BUNDLE" MCP_CONFIG="$MCP" VOGT_CLAUDE_SETTINGS_FILE=off >"$tmp/stale.out" 2>&1 || fail "stale-ro case: $(cat "$tmp/stale.out")"
suc=$(find "$tmp/stale" -name .claude.json -type f | head -1)
jq -e '(.mcpServers|has("github-ro")|not) and (.mcpServers|has("k8s-ro")) and (.mcpServers|has("mine")) and .mcpServers.vogt.url=="https://e/mcp"' "$suc" >/dev/null \
  || fail "stale -ro server handling: $(jq -c .mcpServers "$suc")"
grep -q 'dropped stale MCP server github-ro' "$tmp/stale.out" || fail "stale drop not reported"
grep -q "^VOGT_CLAUDE_MCP_CONFIG=$tmp/happy/run/mcp.json$" "$tmp/happy/agent.env" || fail "mcp config path not exported"
grep -q '^NODE_EXTRA_CA_CERTS=/etc/ca.pem$' "$tmp/happy/agent.env" || fail "extra CA not given to Claude Code"
[[ $(<"$tmp/happy/vogt-claude-session-hook.calls") == install ]] || fail "conversation hook not installed"
[[ $(<"$tmp/happy/vogt-policy-hook.calls") == install-policy ]] || fail "policy hook not installed"
# The boot log says which parts of the posture are in place; the pod smoke
# asserts on this line. "settings" is the policy file the agent will pass to
# --settings, so it is there only when that file can be read.
grep -q '^session-entrypoint: claude posture: mcp-config policy-hook session-hook$' <<<"$out" || fail "posture line: $(grep 'claude posture' <<<"$out")"
# The requested argv passes through to the session agent untouched.
grep -q '^VOGT_SESSION_COMMAND=\["sleep","1"\]$' "$tmp/happy/agent.env" || fail "VOGT_SESSION_COMMAND not passed through"

# A second project descriptor must reach the clone unchanged; the deployment
# default above must not leak into a project-owned source.
run_case "$tmp/other-project" \
  SOURCE_JSON='{"location":{"kind":"graft","endpoint":"http://graft","repo":"farmeggs"},"ref":"backlog-1","landing":"line"}' \
  VOGT_SOURCE_JSON='{"location":{"kind":"graft","endpoint":"http://graft","repo":"farmeggs"},"ref":"backlog-1","landing":"line"}' \
  GRAFT_TOKEN=other-graft-token >/dev/null 2>&1 || fail "other-project path"
grep -q 'clone farmeggs '"$tmp/other-project/work"' --line backlog-1' "$tmp/other-project/graft.args" || fail "project source clone scope"
! grep -q 'clone vogt '"$tmp/other-project/work" "$tmp/other-project/graft.args" || fail "deployment repo leaked into project clone"

# WI-3883: a cwd inside the clone runs the agent there, while the clone itself
# stays at the root the bootstrap response names.
mkdir -p "$tmp/subdir/work/engine"
run_case "$tmp/subdir" VOGT_WORK_DIR="$tmp/subdir/work/engine" >/dev/null 2>&1 || fail "subdir cwd path"
grep -q 'clone vogt '"$tmp/subdir/work"' --line rust-2' "$tmp/subdir/graft.args" || fail "subdir cwd moved the clone"
grep -q "^VOGT_SESSION_CWD=$tmp/subdir/work/engine$" "$tmp/subdir/agent.env" || fail "agent cwd not the requested subdirectory"

# Without a graft token the clone is skipped (WI-4213). An engine that sends
# no MCP config leaves the session agent nothing to pass.
run_case "$tmp/no-graft-token" GRAFT_TOKEN= >/dev/null 2>&1 || fail "no-graft-token path"
[ ! -e "$tmp/no-graft-token/run/mcp.json" ] || fail "mcp config written without one in the response"
! grep -q '^VOGT_CLAUDE_MCP_CONFIG=' "$tmp/no-graft-token/agent.env" || fail "mcp config exported without one"
posture=$(run_case "$tmp/posture" VOGT_CLAUDE_SETTINGS_FILE="$tmp/policy.json" MCP_CONFIG="$MCP" 2>&1 | grep 'claude posture') || true
[[ $posture == 'session-entrypoint: claude posture: mcp-config policy-hook session-hook' ]] || fail "unreadable policy counted: $posture"
echo '{}' >"$tmp/policy.json"
posture=$(run_case "$tmp/posture2" VOGT_CLAUDE_SETTINGS_FILE="$tmp/policy.json" MCP_CONFIG="$MCP" 2>&1 | grep 'claude posture') || true
[[ $posture == 'session-entrypoint: claude posture: settings mcp-config policy-hook session-hook' ]] || fail "readable policy not counted: $posture"
# Codex gets neither Claude's hooks nor its MCP file.
run_case "$tmp/codex" VOGT_CLI=codex MCP_CONFIG="$MCP" >/dev/null 2>&1 || fail "codex path"
[ ! -e "$tmp/codex/vogt-policy-hook.calls" ] || fail "claude hooks installed for codex"
[ ! -e "$tmp/codex/run/mcp.json" ] || fail "mcp config written for codex"
# WI-3868: a Codex rollout in the bundle is restored under the pod's Codex
# home at its path contract; other bundle files stay Claude's.
CODEX_BUNDLE='{"sessions/2026/11/09/rollout-2026-11-09T00-00-00-s1.jsonl":"'"$(printf rollout | base64)"'","sub/.credentials.json":"'"$(printf bundle | base64)"'"}'
out=$(run_case "$tmp/codexbundle" VOGT_CLI=codex BUNDLE_JSON="$CODEX_BUNDLE" 2>&1) || fail "codex bundle path: $out"
rolled="$tmp/codexbundle/home/.codex/sessions/2026/11/09/rollout-2026-11-09T00-00-00-s1.jsonl"
[[ $(<"$rolled") == rollout ]] || fail "codex rollout not restored under CODEX_HOME"
[[ $(stat -c %a "$rolled") == 600 ]] || fail "codex rollout mode"
[ ! -e "$tmp/codexbundle/claude/sessions" ] || fail "codex rollout written under the Claude directory"
[[ $(<"$tmp/codexbundle/claude/sub/.credentials.json") == bundle ]] || fail "claude bundle file not restored"
out=$(run_case "$tmp/codexhome" VOGT_CLI=codex CODEX_HOME="$tmp/codexhome/codex" BUNDLE_JSON="$CODEX_BUNDLE" 2>&1) || fail "explicit CODEX_HOME path: $out"
[[ $(<"$tmp/codexhome/codex/sessions/2026/11/09/rollout-2026-11-09T00-00-00-s1.jsonl") == rollout ]] || fail "codex rollout not restored under CODEX_HOME from the environment"
[ ! -e "$tmp/codexhome/home/.codex/sessions" ] || fail "codex rollout written under the default home"
# WI-3161/WI-3882: Codex gets the engine's MCP servers in
# $CODEX_HOME/config.toml, replacing only the tables the engine owns. The full
# bootstrap fragment (providers and model selection too) is kept beside it for
# the session agent's `-c` builder; opencode gets opencode.json.
# shellcheck disable=SC2016
CODEX_TOML=$'[mcp_servers.vogt]\nurl = "https://e/mcp"\nbearer_token_env_var = "VOGT_HTTP_TOKEN"\n\n'
mkdir -p "$tmp/codexcfg/home/.codex"
printf '[model]\nname = "x"\n\n[mcp_servers.vogt]\nurl = "https://stale/mcp"\n\n[mcp_servers.other]\nurl = "https://o"\n' >"$tmp/codexcfg/home/.codex/config.toml"
out=$(run_case "$tmp/codexcfg" VOGT_CLI=codex CODEX_CONFIG="$CODEX_TOML" 2>&1) || fail "codex config path: $out"
cfg="$tmp/codexcfg/home/.codex/config.toml"
frag="$tmp/codexcfg/home/.codex/vogt-codex.toml"
[[ $(stat -c %a "$cfg") == 600 ]] || fail "codex config mode"
[[ $(stat -c %a "$frag") == 600 ]] || fail "codex fragment mode"
grep -q 'url = "https://e/mcp"' "$cfg" || fail "codex vogt table missing"
grep -q 'url = "https://e/mcp"' "$frag" || fail "codex fragment missing"
! grep -q stale "$cfg" || fail "stale vogt table kept"
{ grep -q '^\[model\]' "$cfg" && grep -q 'mcp_servers.other' "$cfg"; } || fail "codex config's own tables lost"
[ "$(grep -c 'mcp_servers.vogt' "$cfg")" = 1 ] || fail "duplicate vogt table"
grep -q '^session-entrypoint: codex posture: mcp-config$' <<<"$out" || fail "codex posture line"
grep -q "^VOGT_CODEX_CONFIG_FILE=$frag$" "$tmp/codexcfg/agent.env" || fail "codex fragment not exported"
! grep -q 'minted' "$cfg" || fail "credential in codex config"
# WI-3288: quoted, spaced and dotted-key forms of the owned tables are replaced
# too, so Codex never sees a duplicate table.
mkdir -p "$tmp/codexq/home/.codex"
cat >"$tmp/codexq/home/.codex/config.toml" <<'TOML'
mcp_servers.cadastre.url = "https://stale-dotted/cadastre"
model = "x"
[mcp_servers."vogt"]
url = "https://stale-quoted/mcp"
[ mcp_servers . 'cadastre' . env ]
A = "stale-spaced"
[mcp_servers]
vogt.url = "https://stale-under-parent/mcp"
keep.url = "https://keep"
[[mcp_servers.vogt.extra]]
n = "stale-array-table"
[mcp_servers."other.one"]
args = [
  "a",
]
TOML
out=$(run_case "$tmp/codexq" VOGT_CLI=codex CODEX_CONFIG="$CODEX_TOML" 2>&1) || fail "codex quoted config path: $out"
cfg="$tmp/codexq/home/.codex/config.toml"
! grep -q stale "$cfg" || fail "stale quoted/dotted vogt/cadastre definition kept: $(grep stale "$cfg")"
grep -q 'url = "https://e/mcp"' "$cfg" || fail "codex vogt table missing (quoted case)"
{ grep -q '^model = "x"' "$cfg" && grep -q 'keep.url' "$cfg" && grep -q 'other.one' "$cfg" && grep -q '^  "a",' "$cfg"; } || fail "codex config's own entries lost (quoted case)"
[ "$(grep -c '^\[mcp_servers.vogt\]' "$cfg")" = 1 ] || fail "duplicate vogt table (quoted case)"
# WI-4489: a stale vogt-prod or crw table cannot outlive the engine's set, so
# a worker pod never keeps a production server the bootstrap left out.
mkdir -p "$tmp/codexp/home/.codex"
printf '[mcp_servers.vogt-prod]\nurl = "https://stale-prod/mcp"\n\n[mcp_servers.crw]\nurl = "http://stale-crw/mcp"\n\n[mcp_servers.vogtish]\nurl = "https://keep-vogtish"\n' >"$tmp/codexp/home/.codex/config.toml"
out=$(run_case "$tmp/codexp" VOGT_CLI=codex CODEX_CONFIG="$CODEX_TOML" 2>&1) || fail "codex prod config path: $out"
cfg="$tmp/codexp/home/.codex/config.toml"
! grep -q stale "$cfg" || fail "stale vogt-prod/crw table kept: $(grep stale "$cfg")"
grep -q 'keep-vogtish' "$cfg" || fail "an unrelated server was dropped"
# WI-3491/WI-3882: a registered LLM provider is an argv override now, so the
# fragment carries it and the shared config is not rewritten with it. The
# config's own providers stay where they are.
mkdir -p "$tmp/codexprov/home/.codex"
printf '[model_providers.deepseek]\nbase_url = "https://stale"\n\n[model_providers.mine]\nbase_url = "https://m"\n' >"$tmp/codexprov/home/.codex/config.toml"
PROV_TOML="$CODEX_TOML"$'\n[model_providers.deepseek]\nname = "deepseek"\nbase_url = "https://new/v1"\nwire_api = "chat"\nenv_key = "DEEPSEEK_KEY"\n'
PROVIDER_ENV='{"VOGT_SESSION_ID":"s1","AGENT_AUTH_MODE":"brokered","AGENT_AUTH_ONDEMAND":"DEEPSEEK_KEY"}'
out=$(run_case "$tmp/codexprov" VOGT_CLI=codex CODEX_CONFIG="$PROV_TOML" ENV_JSON="$PROVIDER_ENV" 2>&1) || fail "codex provider path: $out"
cfg="$tmp/codexprov/home/.codex/config.toml"
frag="$tmp/codexprov/home/.codex/vogt-codex.toml"
[ "$(grep -c '^\[model_providers.deepseek\]' "$frag")" = 1 ] || fail "provider table not in fragment"
grep -q 'base_url = "https://new/v1"' "$frag" || fail "provider table missing from fragment"
! grep -q 'https://new/v1' "$cfg" || fail "provider table merged into shared config"
grep -q 'https://stale' "$cfg" || fail "config's own provider table rewritten"
grep -q '^\[model_providers.mine\]' "$cfg" || fail "config's own provider lost"
# WI-3886: the provider key is named among the ondemand entries and no value
# for it reaches the entrypoint's environment before the CLI starts.
grep -q '^AGENT_AUTH_ONDEMAND=DEEPSEEK_KEY$' "$tmp/codexprov/agent.env" || fail "provider key name missing from the ondemand breadcrumb"
[[ $(grep -c '_KEY=' "$tmp/codexprov/agent.env") == 0 ]] || fail "provider key value exported: $(grep '_KEY=' "$tmp/codexprov/agent.env")"
OC='{"mcp":{"vogt":{"type":"remote","url":"https://e/mcp"}}}'
out=$(run_case "$tmp/ocfg" VOGT_CLI=opencode OPENCODE_CONFIG="$OC" XDG_CONFIG_HOME="$tmp/ocfg/xdg" 2>&1) || fail "opencode path: $out"
jq -e '.mcp.vogt.url=="https://e/mcp"' "$tmp/ocfg/xdg/opencode/opencode.json" >/dev/null || fail "opencode config content"
[[ $(stat -c %a "$tmp/ocfg/xdg/opencode/opencode.json") == 600 ]] || fail "opencode config mode"

# WI-4130: no account bundle is not a crash. The pod starts and names the
# missing login, for each pod-capable agent, before the CLI's own screen.
out=$(run_case "$tmp/no-creds" BUNDLE_JSON='{}' 2>&1) || fail "claude pod without credentials: $out"
grep -q 'no Claude Code credentials' <<<"$out" || fail "claude signed-out warning missing: $out"
grep -q 'agent:' <<<"$out" || fail "claude agent did not start without credentials"
out=$(run_case "$tmp/no-creds-oc" VOGT_CLI=opencode BUNDLE_JSON='{}' 2>&1) || fail "opencode pod without credentials: $out"
grep -q 'no opencode login' <<<"$out" || fail "opencode signed-out warning missing: $out"
grep -q 'agent:' <<<"$out" || fail "opencode agent did not start without credentials"

# WI-4981: agy is admitted, an unknown CLI is still refused, and an agy pod's
# HOME is seeded past agy's first-run dialogs; other keys are kept and a
# second boot adds no duplicate trust entry.
out=$(run_case "$tmp/agy" VOGT_CLI=agy BUNDLE_JSON='{}' 2>&1) || fail "agy pod: $out"
grep -q 'agent:' <<<"$out" || fail "agy agent did not start: $out"
grep -q 'agy posture: first-run dialogs pre-answered' <<<"$out" || fail "agy posture missing: $out"
grep -qx 'install-policy-agy' "$tmp/agy/vogt-policy-hook.calls" || fail "agy policy hook not installed"
agy_state="$tmp/agy/home/.gemini/antigravity-cli"
jq -e '.onboardingComplete == true and .consumerOnboardingComplete == true' "$agy_state/cache/onboarding.json" >/dev/null || fail "agy onboarding not seeded"
jq -e --arg w "$tmp/agy/work" '.trustedWorkspaces == [$w] and .permissions.allow == ["command(*)"] and .enableTerminalSandbox == false' "$agy_state/settings.json" >/dev/null || fail "agy cwd not trusted, sandbox on, or shell not pre-allowed: $(cat "$agy_state/settings.json")"
grep -q 'agy posture: terminal sandbox off, shell commands pre-allowed' <<<"$out" || fail "agy sandbox posture: $out"
# WI-4965 (batch 247): what agy itself reads. agy rewrites settings.json on
# start, dropping false/"" keys (its Go fields are omitempty), and its
# sandbox is on when agentMode is unset or "auto" (the v1.5.7+ default) or
# enableTerminalSandbox is true. Assert on that rewritten file, so a
# posture that only sets enableTerminalSandbox=false can't pass again.
agy_reads() { jq 'with_entries(select(.value != false and .value != ""))' "$1"; }
agy_sandbox_q='((.agentMode // "auto") == "auto") or (.enableTerminalSandbox == true)'
agy_reads "$agy_state/settings.json" | jq -e "($agy_sandbox_q) | not" >/dev/null || fail "agy would still sandbox: $(agy_reads "$agy_state/settings.json" | jq -c .)"
agy_reads "$agy_state/settings.json" | jq -e '.agentMode == "accept-edits" and (.permissions.allow | index("command(*)"))' >/dev/null || fail "agy mode/allow after rewrite: $(cat "$agy_state/settings.json")"
[[ $(stat -c %a "$agy_state/settings.json") == 600 ]] || fail "agy settings mode"
printf '{"theme":"dark","trustedWorkspaces":["/other"],"enableTerminalSandbox":true}' >"$agy_state/settings.json"
run_case "$tmp/agy" VOGT_CLI=agy BUNDLE_JSON='{}' >/dev/null 2>&1 || fail "agy second boot"
run_case "$tmp/agy" VOGT_CLI=agy BUNDLE_JSON='{}' >/dev/null 2>&1 || fail "agy third boot"
jq -e --arg w "$tmp/agy/work" '.theme == "dark" and .trustedWorkspaces == ["/other", $w] and .enableTerminalSandbox == false and .permissions.allow == ["command(*)"]' "$agy_state/settings.json" >/dev/null || fail "agy settings not merged: $(cat "$agy_state/settings.json")"
# WI-4965 (batch 244 B2): the shell posture fails closed. A missing, broken,
# non-executable or unregistered policy hook leaves agy's sandbox on and the
# shell un-pre-allowed, with a WARNING, and takes back a stale posture.
grep -q 'WARNING: agy policy hook' <<<"$out" && fail "confirmed hook warned: $out"
for mode in absent noentry broken nonexec; do
  d="$tmp/agyhook-$mode"; mkdir -p "$d/home/.gemini/antigravity-cli"
  printf '{"enableTerminalSandbox":false,"agentMode":"accept-edits","permissions":{"allow":["command(*)","command(ls)"]}}' >"$d/home/.gemini/antigravity-cli/settings.json"
  out=$(AGY_HOOK=$mode run_case "$d" VOGT_CLI=agy BUNDLE_JSON='{}' 2>&1) || fail "agy hook $mode: $out"
  grep -q 'agent:' <<<"$out" || fail "agy hook $mode: agent did not start: $out"
  grep -q 'WARNING: agy policy hook not confirmed' <<<"$out" || fail "agy hook $mode: no warning: $out"
  grep -q 'terminal sandbox off' <<<"$out" && fail "agy hook $mode: claimed sandbox off: $out"
  grep -q 'agy posture: terminal sandbox on (default)' <<<"$out" || fail "agy hook $mode: posture line: $out"
  jq -e --arg w "$d/work" 'has("enableTerminalSandbox") | not' "$d/home/.gemini/antigravity-cli/settings.json" >/dev/null || fail "agy hook $mode: sandbox still off: $(cat "$d/home/.gemini/antigravity-cli/settings.json")"
  jq -e '.permissions.allow == ["command(ls)"]' "$d/home/.gemini/antigravity-cli/settings.json" >/dev/null || fail "agy hook $mode: shell pre-allow kept: $(cat "$d/home/.gemini/antigravity-cli/settings.json")"
  agy_reads "$d/home/.gemini/antigravity-cli/settings.json" | jq -e "$agy_sandbox_q" >/dev/null || fail "agy hook $mode: agy would run unsandboxed: $(cat "$d/home/.gemini/antigravity-cli/settings.json")"
done
grep -q 'no vogt-policy PreToolUse entry' <<<"$(AGY_HOOK=noentry run_case "$tmp/agyhook-why" VOGT_CLI=agy BUNDLE_JSON='{}' 2>&1)" || fail "noentry reason"
# Other CLIs never see the agy posture or its warning.
out=$(AGY_HOOK=absent run_case "$tmp/agyhook-claude" 2>&1) || fail "claude with no agy hook: $out"
grep -qE 'agy posture|agy policy hook' <<<"$out" && fail "agy posture leaked into a claude pod: $out"
[ ! -e "$tmp/agyhook-claude/home/.gemini" ] || fail "claude pod got agy state"
# WI-4981: an agy pod gets the engine's MCP servers in ~/.gemini/config/mcp_config.json
# (0600), bearers resolved from the environment or the broker; a server whose
# bearer can't be had is left out, the user's own servers are kept, and no
# token reaches any command's argv. A jq shim records every jq argv.
mkdir -p "$tmp/agymcp/shim" "$tmp/agymcp/secrets" "$tmp/agymcp/home/.gemini/config"
printf 'cadastre-secret-val' >"$tmp/agymcp/secrets/CADASTRE_TOKEN"
printf '{"mcpServers":{"mine":{"serverUrl":"https://mine/mcp"},"vogt":{"serverUrl":"https://stale"}}}' >"$tmp/agymcp/home/.gemini/config/mcp_config.json"
cat >"$tmp/agymcp/shim/jq" <<'SH'
#!/bin/sh
printf '%s\n' "$*" >>"$CASE_DIR/argv.log"
exec /usr/bin/jq "$@"
SH
chmod +x "$tmp/agymcp/shim/jq"
# shellcheck disable=SC2016 # ${...} references are the engine's, resolved by the entrypoint
AGY_MCP='{"mcpServers":{"vogt":{"type":"http","url":"https://e/mcp","headers":{"Authorization":"Bearer ${VOGT_HTTP_TOKEN}"}},"cadastre":{"type":"http","url":"https://c/mcp","headers":{"Authorization":"Bearer ${CADASTRE_TOKEN}"}},"extra":{"type":"http","url":"https://x/mcp"},"nokey":{"type":"http","url":"https://n/mcp","headers":{"Authorization":"Bearer ${NOPE_TOKEN}"}}}}'
out=$(run_case "$tmp/agymcp" VOGT_CLI=agy BUNDLE_JSON='{}' MCP_CONFIG="$AGY_MCP" VOGT_HTTP_TOKEN=vogt-secret-val \
  PATH="$tmp/agymcp/shim:$tmp/agymcp/bin:/usr/bin:/bin" 2>&1) || fail "agy mcp pod: $out"
amc="$tmp/agymcp/home/.gemini/config/mcp_config.json"
jq -e '.mcpServers.vogt == {serverUrl: "https://e/mcp", headers: {Authorization: "Bearer vogt-secret-val"}}
  and .mcpServers.cadastre.headers.Authorization == "Bearer cadastre-secret-val"
  and .mcpServers.extra == {serverUrl: "https://x/mcp"} and .mcpServers.mine.serverUrl == "https://mine/mcp"
  and (.mcpServers | has("nokey") | not)' "$amc" >/dev/null || fail "agy mcp config: $(jq -c . "$amc")"
[[ $(stat -c %a "$amc") == 600 ]] || fail "agy mcp config mode"
grep -q 'agy posture: mcp-config cadastre,extra,vogt' <<<"$out" || fail "agy mcp posture: $out"
grep -q 'agy MCP servers left out (no bearer): nokey' <<<"$out" || fail "agy dropped server: $out"
! grep -q 'secret-val' <<<"$out" || fail "a token reached the log"
! grep -q 'secret-val' "$tmp/agymcp/argv.log" "$tmp/agymcp/agent-auth.calls" || fail "a token reached argv"
grep -qx 'fetch CADASTRE_TOKEN' "$tmp/agymcp/agent-auth.calls" || fail "cadastre bearer not fetched"
# WI-4965: shell commands (command(*), the sandbox being off) and only the
# engine's servers written above are pre-allowed, one mcp(<server>/*) rule
# each; the user's own server, a dropped one and any file rule are not, and
# existing allow and deny rules are kept without duplicates.
ast="$tmp/agymcp/home/.gemini/antigravity-cli/settings.json"
jq -e '.permissions.allow == ["command(*)", "mcp(cadastre/*)", "mcp(extra/*)", "mcp(vogt/*)"] and .enableTerminalSandbox == false' "$ast" >/dev/null || fail "agy mcp allow: $(jq -c . "$ast")"
grep -q 'agy posture: MCP tools pre-allowed for cadastre,extra,vogt' <<<"$out" || fail "agy allow posture: $out"
jq '.permissions = {allow: ["command(git status)", "mcp(vogt/*)"], deny: ["mcp(extra/x)"]}' "$ast" >"$ast.t" && mv "$ast.t" "$ast"
run_case "$tmp/agymcp" VOGT_CLI=agy BUNDLE_JSON='{}' MCP_CONFIG="$AGY_MCP" VOGT_HTTP_TOKEN=vogt-secret-val \
  PATH="$tmp/agymcp/shim:$tmp/agymcp/bin:/usr/bin:/bin" >/dev/null 2>&1 || fail "agy mcp second boot"
jq -e '.permissions == {allow: ["command(git status)", "mcp(vogt/*)", "command(*)", "mcp(cadastre/*)", "mcp(extra/*)"], deny: ["mcp(extra/x)"]}' "$ast" >/dev/null || fail "agy allow merge: $(jq -c . "$ast")"
! grep -q 'fetch VOGT_HTTP_TOKEN' "$tmp/agymcp/agent-auth.calls" || fail "a held bearer was fetched again"

if out=$(run_case "$tmp/badcli" VOGT_CLI=gemini 2>&1); then fail "unknown CLI accepted"; fi
grep -q 'VOGT_CLI must be claude, codex, opencode or agy' <<<"$out" || fail "unknown CLI reason: $out"

# Force-tracked files can be ignored by the checkout's .gitignore. The git
# view must still include them in both the parent and tip commits.
run_case "$tmp/ignored" DIFF_IGNORED=1 >/dev/null 2>&1 || fail "ignored-file path"
iw="$tmp/ignored/work"
[[ $(git -C "$iw" log -1 --format=%s) == "tip change (WI-1)" ]] || fail "ignored-file git view: tip subject"
[[ $(git -C "$iw" show HEAD^:tracked.txt) == old-ignored ]] || fail "ignored-file git view: parent file missing"
[[ $(git -C "$iw" show HEAD:tracked.txt) == new-ignored ]] || fail "ignored-file git view: tip file missing"
[[ $(<"$iw/tracked.txt") == new-ignored ]] || fail "ignored-file git view: working tree changed"
[[ -z $(git -C "$iw" ls-files .graft .vogt) ]] || fail "ignored-file git view: runtime state tracked"
[[ -z $(git -C "$iw" status --porcelain) ]] || fail "ignored-file git view: tree not clean"

# A pod's IP reaches the engine's allow-set a moment after start: refused
# connections (curl exit 7) are retried, a 4xx is final.
run_case "$tmp/retry" REFUSE_FIRST=2 VOGT_BOOTSTRAP_RETRY_MS=5000 >/dev/null 2>&1 || fail "bootstrap retry"
[[ $(<"$tmp/retry/attempts") == 3 ]] || fail "expected 3 bootstrap attempts"
if run_case "$tmp/retry-exhausted" REFUSE_FIRST=99 VOGT_BOOTSTRAP_RETRY_MS=0 >"$tmp/retry-exhausted.out" 2>&1; then fail "exhausted retry succeeded"; fi
grep -q 'bootstrap failed.*curl exit 7' "$tmp/retry-exhausted.out" || fail "exhausted retry error"
[[ $(<"$tmp/retry-exhausted/attempts") == 1 ]] || fail "retry budget 0 should try once"

if run_case "$tmp/missing" VOGT_BOOTSTRAP_TOKEN_FILE= >"$tmp/missing.out" 2>&1; then fail "missing token succeeded"; fi
grep -q 'validate failed.*VOGT_BOOTSTRAP_TOKEN_FILE' "$tmp/missing.out" || fail "missing token error"
# A token file that is absent or empty is refused before any request is made.
if run_case "$tmp/nofile" VOGT_BOOTSTRAP_TOKEN_FILE="$tmp/nofile/none" >"$tmp/nofile.out" 2>&1; then fail "absent token file succeeded"; fi
grep -q 'bootstrap failed.*not readable' "$tmp/nofile.out" || fail "absent token file error"
[ ! -e "$tmp/nofile/auth.cfg" ] || fail "request made without a token"
mkdir -p "$tmp/emptyfile"; : >"$tmp/emptyfile/bootstrap-token"
if run_case "$tmp/emptyfile" >"$tmp/emptyfile.out" 2>&1; then fail "empty token file succeeded"; fi
grep -q 'bootstrap failed.*is empty' "$tmp/emptyfile.out" || fail "empty token file error"
if run_case "$tmp/unauthorized" BOOT_MODE=401 >"$tmp/401.out" 2>&1; then fail "401 succeeded"; fi
grep -q 'bootstrap failed.*refused' "$tmp/401.out" || fail "401 error"
# WI-4213: a failed clone never kills the session. With a token the entrypoint
# warns prominently and still starts the agent; the token never reaches the log.
run_case "$tmp/clone-failure" CLONE_FAIL=1 GRAFT_TOKEN=graft-secret-value GRAFT_SESSION=ses_TEST >"$tmp/clone.out" 2>&1 || fail "clone failure killed the session: $(cat "$tmp/clone.out")"
grep -q 'WARNING.*clone failed' "$tmp/clone.out" || fail "clone failure not warned"
grep -q '^agent:' "$tmp/clone.out" || fail "agent did not start after a failed clone"
[ -e "$tmp/clone-failure/agent.env" ] || fail "agent not exec'd after a failed clone"
! grep -q 'git view of' "$tmp/clone.out" || fail "git view built over a failed clone"
# No token at all (the engine could not mint one): the clone is skipped with a
# clear line, graft is never called, and the agent starts.
run_case "$tmp/no-token-skip" GRAFT_TOKEN= >"$tmp/skip.out" 2>&1 || fail "no-token session died: $(cat "$tmp/skip.out")"
grep -q 'skipping clone' "$tmp/skip.out" || fail "no-token skip not logged"
[ ! -e "$tmp/no-token-skip/graft.args" ] || fail "graft clone ran without a token"
[ -e "$tmp/no-token-skip/agent.env" ] || fail "agent not started without a token"
# The engine's explicit unavailable marker skips even when a token is present.
run_case "$tmp/unavailable" GRAFT_TOKEN=graft-secret-value GRAFT_SESSION=ses_TEST VOGT_GRAFT_TOKEN_UNAVAILABLE='the project names no graft source' >"$tmp/unavail.out" 2>&1 || fail "unavailable-token session died"
grep -q 'skipping clone.*names no graft source' "$tmp/unavail.out" || fail "unavailable reason not logged"
[ ! -e "$tmp/unavailable/graft.args" ] || fail "graft clone ran with the unavailable marker"
[ -e "$tmp/unavailable/agent.env" ] || fail "agent not started with the unavailable marker"
# WI-3886: a name declared ondemand must arrive as a name, never a value. A
# response that does both is refused before the CLI starts.
LEAK_ENV='{"VOGT_SESSION_ID":"s1","AGENT_AUTH_ONDEMAND":"DEEPSEEK_KEY","DEEPSEEK_KEY":"provider-key-value"}'
if run_case "$tmp/ondemand-leak" VOGT_CLI=codex ENV_JSON="$LEAK_ENV" >"$tmp/ondemand-leak.out" 2>&1; then fail "ondemand value exported"; fi
grep -q 'bootstrap returned a value for ondemand variable DEEPSEEK_KEY' "$tmp/ondemand-leak.out" || fail "ondemand value refusal: $(cat "$tmp/ondemand-leak.out")"
[ ! -e "$tmp/ondemand-leak/agent.env" ] || fail "agent started with an exported ondemand value"
! grep -q 'provider-key-value' "$tmp/ondemand-leak.out" || fail "ondemand value appeared in output"
# WI-4517: launch-time names arrive as names and are fetched through the
# broker before the agent starts; the values reach the agent's environment,
# never an argument, and AGENT_AUTH_GRANTED lists them ahead of any grant.
LAUNCH_ENV='{"VOGT_SESSION_ID":"s1","AGENT_AUTH_MODE":"brokered","AGENT_AUTH_GRANTED":"GRANTED_X","AGENT_AUTH_LAUNCH_REQUIRED":"FORGEJO_TOKEN","AGENT_AUTH_LAUNCH_OPTIONAL":"GH_TOKEN MISSING_OPT"}'
mkdir -p "$tmp/launch/secrets"
printf forgejo-launch-value >"$tmp/launch/secrets/FORGEJO_TOKEN"
printf gh-launch-value >"$tmp/launch/secrets/GH_TOKEN"
run_case "$tmp/launch" ENV_JSON="$LAUNCH_ENV" VOGT_CLAUDE_SETTINGS_FILE=off >"$tmp/launch.out" 2>&1 || fail "launch-time secrets: $(cat "$tmp/launch.out")"
grep -qx 'FORGEJO_TOKEN=forgejo-launch-value' "$tmp/launch/agent.env" || fail "required launch secret not exported"
grep -qx 'GH_TOKEN=gh-launch-value' "$tmp/launch/agent.env" || fail "optional launch secret not exported"
! grep -q '^MISSING_OPT=' "$tmp/launch/agent.env" || fail "an undelivered optional secret was exported"
grep -qx 'AGENT_AUTH_GRANTED=FORGEJO_TOKEN GH_TOKEN GRANTED_X' "$tmp/launch/agent.env" || fail "granted breadcrumb: $(grep AGENT_AUTH_GRANTED "$tmp/launch/agent.env")"
! grep -q '^AGENT_AUTH_LAUNCH_' "$tmp/launch/agent.env" || fail "launch name lists left in the agent environment"
grep -qx 'GIT_TERMINAL_PROMPT=0' "$tmp/launch/agent.env" || fail "GIT_TERMINAL_PROMPT not exported"
grep -q 'optional agent-auth secret MISSING_OPT was not delivered; skipped: .*HTTP 403' "$tmp/launch.out" || fail "optional skip not warned"
[[ $(sort "$tmp/launch/agent-auth.calls") == $'fetch FORGEJO_TOKEN\nfetch GH_TOKEN\nfetch MISSING_OPT' ]] || fail "broker calls: $(cat "$tmp/launch/agent-auth.calls")"
! grep -Eq 'forgejo-launch-value|gh-launch-value' "$tmp/launch.out" "$tmp/launch/agent-auth.calls" || fail "launch secret value appeared in output or argv"
# WI-5052 / WI-5044: when vogt-git-askpass is installed in the pod image, the
# entrypoint exports GIT_ASKPASS + GIT_TERMINAL_PROMPT=0 so plain `git push`
# authenticates to GitHub (GH_TOKEN) and Forgejo (GIT_AUTH_TOKEN / FORGEJO_TOKEN)
# without prompting or touching git config.
GIT_LAUNCH_ENV='{"VOGT_SESSION_ID":"s1","AGENT_AUTH_MODE":"brokered","GITEA_HOST":"https://repo.indexarr.net","AGENT_AUTH_LAUNCH_REQUIRED":"FORGEJO_TOKEN","AGENT_AUTH_LAUNCH_OPTIONAL":"GH_TOKEN"}'
mkdir -p "$tmp/git-askpass/secrets"
printf forgejo-launch-tok >"$tmp/git-askpass/secrets/FORGEJO_TOKEN"
printf gh-launch-tok >"$tmp/git-askpass/secrets/GH_TOKEN"
INSTALL_ASKPASS=1 run_case "$tmp/git-askpass" ENV_JSON="$GIT_LAUNCH_ENV" VOGT_CLAUDE_SETTINGS_FILE=off >"$tmp/git-askpass.out" 2>&1 || fail "git-askpass wiring: $(cat "$tmp/git-askpass.out")"
grep -qx "GIT_ASKPASS=$tmp/git-askpass/bin/vogt-git-askpass" "$tmp/git-askpass/agent.env" || fail "GIT_ASKPASS not exported: $(grep GIT_ASKPASS "$tmp/git-askpass/agent.env" || true)"
grep -qx 'GIT_TERMINAL_PROMPT=0' "$tmp/git-askpass/agent.env" || fail "GIT_TERMINAL_PROMPT not exported"
askpass_gh=$(env -i PATH=/usr/bin:/bin GH_TOKEN=gh-launch-tok "$tmp/git-askpass/bin/vogt-git-askpass" "Password for 'https://x-access-token@github.com': ")
[[ $askpass_gh == gh-launch-tok ]] || fail "wired askpass github password: $askpass_gh"
askpass_fj=$(env -i PATH=/usr/bin:/bin GITEA_HOST=https://repo.indexarr.net FORGEJO_TOKEN=forgejo-launch-tok "$tmp/git-askpass/bin/vogt-git-askpass" "Password for 'https://git@repo.indexarr.net': ")
[[ $askpass_fj == forgejo-launch-tok ]] || fail "wired askpass forgejo password: $askpass_fj"
# WI-4546: the fetches overlap (bounded by VOGT_LAUNCH_FETCH_JOBS) and the
# granted breadcrumb keeps manifest order whichever finishes first. The stub
# holds each fetch until FETCH_PEER names a peer's marker, so six serial
# fetches would deadlock; a 20 s cap turns that into a failure.
PAR_NAMES="P1 P2 P3 P4 P5 P6 P7 P8"
PAR_ENV='{"VOGT_SESSION_ID":"s1","AGENT_AUTH_MODE":"brokered","AGENT_AUTH_LAUNCH_REQUIRED":"P1 P2 P3","AGENT_AUTH_LAUNCH_OPTIONAL":"P4 P5 P6 P7 P8"}'
mkdir -p "$tmp/par/secrets"
for n in $PAR_NAMES; do printf 'v-%s' "$n" >"$tmp/par/secrets/$n"; done
run_case "$tmp/par" ENV_JSON="$PAR_ENV" VOGT_CLAUDE_SETTINGS_FILE=off VOGT_LAUNCH_FETCH_JOBS=4 PAR_BARRIER=4 >"$tmp/par.out" 2>&1 || fail "parallel launch fetch: $(cat "$tmp/par.out")"
grep -qx 'AGENT_AUTH_GRANTED=P1 P2 P3 P4 P5 P6 P7 P8' "$tmp/par/agent.env" || fail "parallel breadcrumb order: $(grep AGENT_AUTH_GRANTED "$tmp/par/agent.env")"
grep -qx 'P8=v-P8' "$tmp/par/agent.env" || fail "parallel secret not exported"
[ "$(sort -u "$tmp/par/agent-auth.calls" | wc -l)" = 8 ] || fail "parallel broker calls: $(cat "$tmp/par/agent-auth.calls")"
# A required name the broker refuses stops the launch, naming it and why.
mkdir -p "$tmp/launch-required/secrets"
if run_case "$tmp/launch-required" ENV_JSON="$LAUNCH_ENV" >"$tmp/launch-required.out" 2>&1; then fail "launch went on without a required secret"; fi
grep -q 'launch-secrets failed: required agent-auth secret FORGEJO_TOKEN could not be fetched through the broker: .*HTTP 403' "$tmp/launch-required.out" || fail "required failure unclear: $(cat "$tmp/launch-required.out")"
[ ! -e "$tmp/launch-required/agent.env" ] || fail "agent started without a required secret"
# A name that is not a shell name is refused rather than exported.
BAD_ENV='{"VOGT_SESSION_ID":"s1","AGENT_AUTH_LAUNCH_OPTIONAL":"BAD-NAME"}'
if run_case "$tmp/launch-bad" ENV_JSON="$BAD_ENV" >"$tmp/launch-bad.out" 2>&1; then fail "invalid launch name accepted"; fi
grep -q 'invalid launch-time name: BAD-NAME' "$tmp/launch-bad.out" || fail "invalid launch name refusal"
[ ! -e "$tmp/launch-bad/agent-auth.calls" ] || fail "broker asked for an invalid name"
# WI-4521: a shell pod (VOGT_SESSION_COMMAND set, no agent) asks for every
# agent's config. A hand-typed `claude` finds the engine's MCP servers at user
# scope; a hand-typed `codex` finds MCP and the providers in its shared config,
# root keys first; both fetch their brokered keys per launch from functions the
# login shell sources, so no key is in the shell's own environment.
# shellcheck disable=SC2016 # ${...} are the CLIs' own references
SHELL_MCP='{"mcpServers":{"vogt":{"type":"http","url":"https://e/mcp","headers":{"Authorization":"Bearer ${VOGT_HTTP_TOKEN}"}},"cadastre":{"type":"http","url":"https://c/mcp","headers":{"Authorization":"Bearer ${CADASTRE_TOKEN}"}}}}'
SHELL_CODEX=$'model_provider = "ds"\nmodel = "m1"\n\n[model_providers.ds]\nname = "ds"\nbase_url = "http://litellm/v1"\nwire_api = "chat"\nenv_key = "DS_KEY"\nrequires_openai_auth = false\n\n[mcp_servers.vogt]\nurl = "https://e/mcp"\nbearer_token_env_var = "VOGT_HTTP_TOKEN"\n\n'
mkdir -p "$tmp/shellpod/home/.codex"
printf 'model = "old"\n[model_providers.ds]\nbase_url = "http://stale"\n[mcp_servers.other]\nurl = "https://o"\n' >"$tmp/shellpod/home/.codex/config.toml"
out=$(run_case "$tmp/shellpod" VOGT_CLI=codex VOGT_SESSION_COMMAND='["bash","-l"]' MCP_CONFIG="$SHELL_MCP" CODEX_CONFIG="$SHELL_CODEX" 2>&1) || fail "shell pod path: $out"
jq -e '.shell == true and .cli == "codex"' "$tmp/shellpod/request.json" >/dev/null || fail "shell pod did not ask for every config"
jq -e '.mcpServers.vogt.url == "https://e/mcp" and .mcpServers.cadastre.url == "https://c/mcp"' "$tmp/shellpod/claude/.claude.json" >/dev/null ||
  fail "a hand-typed claude has no MCP servers in a codex shell pod"
[ ! -e "$tmp/shellpod/vogt-policy-hook.calls" ] || fail "driven claude hooks installed in a shell pod"
cfg="$tmp/shellpod/home/.codex/config.toml"
[[ $(head -n2 "$cfg") == $'model_provider = "ds"\nmodel = "m1"' ]] || fail "codex root keys not first: $(cat "$cfg")"
[ "$(grep -c '^model = ' "$cfg")" = 1 ] || fail "duplicate codex model key"
{ grep -q '^\[model_providers.ds\]' "$cfg" && grep -q 'env_key = "DS_KEY"' "$cfg"; } || fail "codex providers missing from the shared config"
! grep -q 'http://stale' "$cfg" || fail "stale provider table kept"
[ "$(grep -c '^\[model_providers.ds\]' "$cfg")" = 1 ] || fail "duplicate provider table"
{ grep -q 'mcp_servers.vogt' "$cfg" && grep -q 'mcp_servers.other' "$cfg"; } || fail "codex MCP tables"
rc="$tmp/shellpod/home/.config/vogt/shell-agents.sh"
[[ $(stat -c %a "$rc") == 600 ]] || fail "shell agents file mode"
grep -qxF ". \"$rc\"" "$tmp/shellpod/home/.bash_profile" || fail "login shell does not source the agents file"
grep -qxF ". \"$rc\"" "$tmp/shellpod/home/.bashrc" || fail "nested shell does not source the agents file"
grep -qx '__vogt_key_names="CADASTRE_TOKEN DS_KEY VOGT_HTTP_TOKEN "' "$rc" || fail "brokered key names: $(grep key_names "$rc")"
! grep -q '^DS_KEY=' "$tmp/shellpod/agent.env" || fail "a provider key was exported into the shell pod"
# Run the functions as the login shell would, against stub CLIs that print
# the keys they see: the key reaches the CLI, not the shell.
mkdir -p "$tmp/shellpod/secrets" "$tmp/shellpod/cli"
printf ds-secret >"$tmp/shellpod/secrets/DS_KEY"; printf cad-secret >"$tmp/shellpod/secrets/CADASTRE_TOKEN"
# shellcheck disable=SC2016 # the stub's own $-expressions stay literal
for cli in claude codex; do printf '#!/bin/sh\necho "%s:${DS_KEY:-}:${CADASTRE_TOKEN:-}:${VOGT_HTTP_TOKEN:-}"\n' "$cli" >"$tmp/shellpod/cli/$cli"; done
chmod +x "$tmp/shellpod/cli/"*
# shellcheck disable=SC2016 # expanded by the inner shell
ran=$(env -i PATH="$tmp/shellpod/cli:$tmp/shellpod/bin:/usr/bin:/bin" CASE_DIR="$tmp/shellpod" VOGT_SESSION_TOKEN_FILE="$tmp/shellpod/run/session-token" VOGT_HTTP_TOKEN=held \
  bash -c '. "$1"; codex; claude; echo "shell:${DS_KEY:-}"' _ "$rc" 2>&1) || fail "shell agents: $ran"
[[ $ran == $'codex:ds-secret:cad-secret:held\nclaude:ds-secret:cad-secret:held\nshell:' ]] || fail "hand-typed CLIs: $ran"
! grep -q 'fetch VOGT_HTTP_TOKEN' "$tmp/shellpod/agent-auth.calls" || fail "a held key was fetched again"
# WI-5001: an agy pod fetches its account's login into agy's 0600 token file,
# keeps it out of argv, env and logs, and stores a rotated one back at the end.
TOK1='{"token":{"access_token":"at-dummy-1","refresh_token":"rt-dummy-1"}}'
TOK2='{"token":{"access_token":"at-dummy-2","refresh_token":"rt-dummy-2"}}'
TOK1B='{"token":{"access_token":"at-dummy-1b","refresh_token":"rt-dummy-1"}}'
agytok() { mkdir -p "$1/secrets"; printf '%s' "$2" >"$1/secrets/$3"; }
agytf=home/.gemini/antigravity-cli/antigravity-oauth-token
agytok "$tmp/agytok" "$TOK1" AGY_TOKEN_WORKSPACE
out=$(run_case "$tmp/agytok" VOGT_CLI=agy BUNDLE_JSON='{}' 2>&1) || fail "agy token pod: $out"
[[ $(cat "$tmp/agytok/$agytf") == "$TOK1" ]] || fail "agy token not written"
[[ $(stat -c %a "$tmp/agytok/$agytf") == 600 ]] || fail "agy token mode"
[[ $(stat -c %a "$tmp/agytok/home/.gemini/antigravity-cli") == 700 ]] || fail "agy state dir mode"
grep -q 'agy posture: signed in from AGY_TOKEN_WORKSPACE (account workspace)' <<<"$out" || fail "agy sign-in posture: $out"
grep -q 'agy login unchanged; nothing stored back' <<<"$out" || fail "unchanged login: $out"
grep -qx 'AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1' "$tmp/agytok/agent.env" || fail "file token storage not set"
! grep -q 'store' "$tmp/agytok/agent-auth.calls" || fail "an unchanged login was stored"
! grep -q 'dummy' - "$tmp/agytok/agent.env" "$tmp/agytok/agent-auth.calls" <<<"$out" || fail "the agy token leaked to output, env or argv"
# Only the access token changed: not a rotation, nothing stored.
agytok "$tmp/agyat" "$TOK1" AGY_TOKEN_WORKSPACE
out=$(run_case "$tmp/agyat" VOGT_CLI=agy BUNDLE_JSON='{}' AGENT_ROTATE="$TOK1B" 2>&1) || fail "agy access refresh: $out"
[ ! -e "$tmp/agyat/stored.AGY_TOKEN_WORKSPACE" ] || fail "an access-token refresh was stored"
# The session's account names the secret; a rotated refresh token is stored back on stdin.
agytok "$tmp/agyrot" "$TOK1" AGY_TOKEN_TEAM_B
out=$(run_case "$tmp/agyrot" VOGT_CLI=agy BUNDLE_JSON='{}' VOGT_SESSION_ACCOUNT=team-b AGENT_ROTATE="$TOK2" 2>&1) || fail "agy rotate: $out"
grep -q 'stored the rotated agy login back to AGY_TOKEN_TEAM_B' <<<"$out" || fail "rotation not stored: $out"
[[ $(cat "$tmp/agyrot/secrets/AGY_TOKEN_TEAM_B") == "$TOK2" ]] || fail "stored value is not the rotated login"
grep -qx 'store AGY_TOKEN_TEAM_B' "$tmp/agyrot/agent-auth.calls" || fail "store call shape"
! grep -q 'dummy' - "$tmp/agyrot/agent-auth.calls" <<<"$out" || fail "the rotated token leaked"
# WI-5026: account agy2 fetches AGY_TOKEN_AGY2 even with a workspace login
# stored, and a missing agy2 login never falls back to the workspace one.
agytok "$tmp/agy2" "$TOK1" AGY_TOKEN_WORKSPACE; agytok "$tmp/agy2" "$TOK2" AGY_TOKEN_AGY2
out=$(run_case "$tmp/agy2" VOGT_CLI=agy BUNDLE_JSON='{}' VOGT_SESSION_ACCOUNT=agy2 2>&1) || fail "agy2 pod: $out"
[[ $(cat "$tmp/agy2/$agytf") == "$TOK2" ]] || fail "agy2 pod did not get the agy2 login"
grep -q 'agy posture: signed in from AGY_TOKEN_AGY2 (account agy2)' <<<"$out" || fail "agy2 posture: $out"
! grep -q 'fetch AGY_TOKEN_WORKSPACE' "$tmp/agy2/agent-auth.calls" || fail "agy2 pod fetched the workspace login"
agytok "$tmp/agy2none" "$TOK1" AGY_TOKEN_WORKSPACE
out=$(run_case "$tmp/agy2none" VOGT_CLI=agy BUNDLE_JSON='{}' VOGT_SESSION_ACCOUNT=agy2 2>&1) || fail "agy2 without token: $out"
grep -q 'could not fetch AGY_TOKEN_AGY2' <<<"$out" || fail "agy2 missing-token line: $out"
[ ! -e "$tmp/agy2none/$agytf" ] || fail "agy2 pod fell back to the workspace login"
! grep -q 'fetch AGY_TOKEN_WORKSPACE' "$tmp/agy2none/agent-auth.calls" || fail "agy2 pod fetched the workspace login"
# Another pod on the same account stored first: its login wins.
agytok "$tmp/agyrace" "$TOK1" AGY_TOKEN_WORKSPACE
out=$(run_case "$tmp/agyrace" VOGT_CLI=agy BUNDLE_JSON='{}' AGENT_ROTATE="$TOK2" OTHER_POD_STORES="$TOK1B-other" OTHER_POD_VAR=AGY_TOKEN_WORKSPACE 2>&1) || fail "agy race: $out"
grep -q 'AGY_TOKEN_WORKSPACE was stored by another pod since boot' <<<"$out" || fail "race not detected: $out"
[ ! -e "$tmp/agyrace/stored.AGY_TOKEN_WORKSPACE" ] || fail "overwrote another pod's login"
# No stored login: agy starts at its login screen, with a line saying why.
out=$(run_case "$tmp/agynotok" VOGT_CLI=agy BUNDLE_JSON='{}' 2>&1) || fail "agy without token: $out"
grep -q 'agent:' <<<"$out" || fail "agy without token did not start: $out"
grep -q 'could not fetch AGY_TOKEN_WORKSPACE; agy will show its login screen: .*HTTP 403' <<<"$out" || fail "missing-token line: $out"
[ ! -e "$tmp/agynotok/$agytf" ] && [ ! -e "$tmp/agynotok/$agytf.vogt-new" ] || fail "a partial token file was left"
# The agent's exit status still comes through the store-back path.
agytok "$tmp/agyrc" "$TOK1" AGY_TOKEN_WORKSPACE
rc=0; run_case "$tmp/agyrc" VOGT_CLI=agy BUNDLE_JSON='{}' AGENT_EXIT=5 >/dev/null 2>&1 || rc=$?
[[ $rc == 5 ]] || fail "agy agent exit status lost: $rc"
# WI-5329: a Claude pod gets the workspace's shared skills in its own config
# directory, and a skill the bundle seeded is not replaced.
mkdir -p "$tmp/cskills/ws/.claude/skills/graft" "$tmp/cskills/ws/.claude/skills/seeded" "$tmp/cskills/claude/skills/seeded"
echo workspace >"$tmp/cskills/ws/.claude/skills/graft/SKILL.md"
echo workspace >"$tmp/cskills/ws/.claude/skills/seeded/SKILL.md"
echo bundle >"$tmp/cskills/claude/skills/seeded/SKILL.md"
out=$(run_case "$tmp/cskills" VOGT_CLI=claude VOGT_WORKSPACE_ROOT="$tmp/cskills/ws" 2>&1) || fail "claude skills path: $out"
[[ $(<"$tmp/cskills/claude/skills/graft/SKILL.md") == workspace ]] || fail "workspace skill not copied for claude"
[[ $(<"$tmp/cskills/claude/skills/seeded/SKILL.md") == bundle ]] || fail "bundle-seeded claude skill overwritten"
mkdir -p "$tmp/cskillsx/ws/.claude/skills/graft"
run_case "$tmp/cskillsx" VOGT_CLI=codex VOGT_WORKSPACE_ROOT="$tmp/cskillsx/ws" >/dev/null 2>&1 || fail "codex skills path"
[ ! -e "$tmp/cskillsx/claude/skills" ] || fail "claude skills copied for codex"
# A workspace pod whose tree never arrived warns, with the init container's
# reason; one whose tree arrived does not.
mkdir -p "$tmp/wsun/ws"
echo 'could not fetch the workspace snapshot (curl exit 22)' >"$tmp/wsun/ws/.workspace-unavailable"
out=$(run_case "$tmp/wsun" VOGT_WORKSPACE_ROOT="$tmp/wsun/ws" 2>&1) || fail "workspace unavailable path: $out"
grep -q '\*\*\* workspace config unavailable: could not fetch the workspace snapshot (curl exit 22)' <<<"$out" || fail "no workspace-unavailable warning: $out"
grep -q 'agent:' <<<"$out" || fail "the agent did not start without the workspace tree: $out"
mkdir -p "$tmp/wsok/ws"; echo agents >"$tmp/wsok/ws/AGENTS.md"
out=$(run_case "$tmp/wsok" VOGT_WORKSPACE_ROOT="$tmp/wsok/ws" 2>&1) || fail "workspace ok path: $out"
! grep -q 'workspace config unavailable' <<<"$out" || fail "warned with the tree present: $out"
# A shell pod gets the workspace skills for a hand-typed claude and codex, and
# opencode's global config points at the workspace guidance, keeping its own.
mkdir -p "$tmp/wsshell/ws/.claude/skills/graft" "$tmp/wsshell/ws/.codex/skills/graft" "$tmp/wsshell/home/.config/opencode"
echo agents >"$tmp/wsshell/ws/AGENTS.md"
echo workspace >"$tmp/wsshell/ws/.claude/skills/graft/SKILL.md"
echo workspace >"$tmp/wsshell/ws/.codex/skills/graft/SKILL.md"
echo '{"instructions":["mine.md"]}' >"$tmp/wsshell/home/.config/opencode/opencode.json"
out=$(run_case "$tmp/wsshell" VOGT_CLI=codex VOGT_SESSION_COMMAND='["sleep","1"]' VOGT_WORKSPACE_ROOT="$tmp/wsshell/ws" 2>&1) || fail "shell pod workspace path: $out"
[[ $(<"$tmp/wsshell/claude/skills/graft/SKILL.md") == workspace ]] || fail "workspace claude skill not copied in a shell pod"
[[ $(<"$tmp/wsshell/home/.codex/skills/graft/SKILL.md") == workspace ]] || fail "workspace codex skill not copied in a shell pod"
jq -e --arg ws "$tmp/wsshell/ws" '.instructions == ["mine.md", ($ws + "/AGENTS.md"), ($ws + "/.claude/rules/*.md")]
  and .skills.paths == [$ws + "/.claude/skills"]' "$tmp/wsshell/home/.config/opencode/opencode.json" >/dev/null ||
  fail "opencode not pointed at the workspace guidance: $(cat "$tmp/wsshell/home/.config/opencode/opencode.json")"
for output in "$tmp/missing.out" "$tmp/401.out" "$tmp/clone.out" "$tmp/skip.out" "$tmp/unavail.out"; do
  ! grep -Eq "$BOOT|$SESSION|graft-secret-value|default-graft-token-value" "$output" || fail "secret appeared in output"
done
echo 'session-entrypoint: ok'
