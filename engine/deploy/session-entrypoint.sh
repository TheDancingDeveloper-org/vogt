#!/bin/sh
# Exchange the single-use pod bootstrap credential, then start the CLI agent.
set -eu
step=validate
started_at=$(date +%s)
tmp_dir="${TMPDIR:-/tmp}/vogt-session-entrypoint.$$"
mkdir -m 700 "$tmp_dir"
cleanup() { find "$tmp_dir" -type f ! -name session-token -delete 2>/dev/null || true; rmdir "$tmp_dir" 2>/dev/null || true; }
trap cleanup EXIT HUP INT TERM
fail() { printf 'session-entrypoint: %s failed: %s\n' "$step" "$1" >&2; exit 1; }
say() { printf 'session-entrypoint: step %s\n' "$1" >&2; }
# WI-5001: what identifies an agy login, to tell a rotated one from the one
# fetched: the refresh token when the file is JSON that has one, else the
# whole file. Only a digest is kept, never the value.
agy_token_digest() {
  tmp_in=$(cat; printf x); tmp_in=${tmp_in%x}
  rt=$(printf '%s' "$tmp_in" | jq -r '[.. | objects | .refresh_token? // empty | strings] | first // empty' 2>/dev/null) || rt=""
  if [ -n "$rt" ]; then printf '%s' "$rt"; else printf '%s' "$tmp_in"; fi | sha256sum | cut -d' ' -f1
  unset tmp_in rt
}
need() { eval "value=\${$1:-}"; [ -n "$value" ] || fail "required environment variable $1 is not set"; }
need VOGT_ENGINE_URL; need VOGT_SESSION_ID; need VOGT_BOOTSTRAP_TOKEN_FILE
need VOGT_SOURCE_JSON; need VOGT_CLI
case "$VOGT_CLI" in claude|codex|opencode|agy) ;; *) fail 'VOGT_CLI must be claude, codex, opencode or agy' ;; esac
# /cache is a per-pod emptyDir (WI-3242), so the directories the image creates
# there are shadowed by it. Recreate the tool caches best-effort; each tool
# would create its own anyway.
for dir in "${XDG_CACHE_HOME:-}" "${NPM_CONFIG_CACHE:-}" "${PNPM_HOME:-}" "${PIP_CACHE_DIR:-}" "${UV_CACHE_DIR:-}" "${CARGO_HOME:-}" "${GOPATH:-}" "${GOMODCACHE:-}" "${GOTMPDIR:-}" "${GOCACHE:-}" "${GOLANGCI_LINT_CACHE:-}"; do
  case "$dir" in /cache/*) mkdir -p "$dir" 2>/dev/null || true ;; esac
done
# A pod that runs its own argv (a person's login shell, a raw command) starts
# no agent (WI-4521): it asks for every agent's config so a hand-typed
# `claude` or `codex` gets the engine's MCP servers and Codex its providers.
shell_pod=false; [ -z "${VOGT_SESSION_COMMAND:-}" ] || shell_pod=true
step=bootstrap; say bootstrap
auth="$tmp_dir/auth"; response="$tmp_dir/response"; request="$tmp_dir/request.json"
umask 077
# The credential is a file the engine mounts from a per-session Secret, never
# an environment value; the path is not a secret.
[ -r "$VOGT_BOOTSTRAP_TOKEN_FILE" ] || fail "bootstrap token file $VOGT_BOOTSTRAP_TOKEN_FILE is not readable"
bootstrap_token=$(cat "$VOGT_BOOTSTRAP_TOKEN_FILE")
[ -n "$bootstrap_token" ] || fail "bootstrap token file $VOGT_BOOTSTRAP_TOKEN_FILE is empty"
printf 'header = "Authorization: Bearer %s"\n' "$bootstrap_token" >"$auth"
# shellcheck disable=SC2153 # VOGT_SESSION_ID is validated by need() above
jq -n --arg session_id "$VOGT_SESSION_ID" --arg cli "$VOGT_CLI" --arg model "${VOGT_MODEL:-}" --argjson source "$VOGT_SOURCE_JSON" --arg extra_ca_file "${VOGT_EXTRA_CA_FILE:-}" --argjson shell "$shell_pod" \
  '{session_id: $session_id, source: $source, cli: $cli}
   + (if $shell then {shell: true} else {} end)
   + (if $model == "" then {} else {model: $model} end)
   + (if $extra_ca_file == "" then {} else {extra_ca_file: $extra_ca_file} end)' >"$request"
unset bootstrap_token VOGT_BOOTSTRAP_TOKEN_FILE
url="${VOGT_ENGINE_URL%/}/api/agent-auth/bootstrap"
# A new pod's IP reaches the engine's allow-set 1-3 s after start; until then
# the connection is refused (curl exit 7) or times out (28). Retry those with
# backoff (250 ms doubling, 2 s cap, 15 s total); an HTTP error (4xx) is final.
backoff_ms=250; waited_ms=0; max_wait_ms=${VOGT_BOOTSTRAP_RETRY_MS:-15000}
while :; do
  rc=0
  curl --silent --show-error --fail-with-body --connect-timeout 5 --max-time 20 --config "$auth" -X POST -H "Content-Type: application/json" --data-binary "@$request" "$url" >"$response" 2>"$tmp_dir/curl.err" || rc=$?
  [ "$rc" -eq 0 ] && break
  case "$rc" in 6|7|28|35|52|55|56) [ "$waited_ms" -lt "$max_wait_ms" ] || break ;; *) break ;; esac
  sleep "$(awk -v ms="$backoff_ms" 'BEGIN { printf "%.3f", ms / 1000 }')"
  waited_ms=$((waited_ms + backoff_ms)); backoff_ms=$((backoff_ms * 2)); [ "$backoff_ms" -le 2000 ] || backoff_ms=2000
done
if [ "$rc" -ne 0 ]; then
  # curl's error names the URL and the failure, never the bearer (that is in
  # the config file); the body is the engine's one-line reason.
  fail "bootstrap request was refused or unavailable (curl exit $rc, waited ${waited_ms} ms): $(tail -n1 "$tmp_dir/curl.err" | cut -c1-200) $(head -c 200 "$response" | tr '\n' ' ')"
fi
jq -e '(.session_token|type)=="string" and (.session_token|length)>0' "$response" >/dev/null 2>&1 || fail 'bootstrap response is invalid'
step=session-token; say session-token
token_file="${VOGT_SESSION_TOKEN_FILE:-/run/vogt/session-token}"
mkdir -p "$(dirname "$token_file")"
jq -r '.session_token' "$response" >"$token_file"; chmod 600 "$token_file"; export VOGT_SESSION_TOKEN_FILE="$token_file"
step=account-bundle; say account-bundle
CLAUDE_CONFIG_DIR=${CLAUDE_CONFIG_DIR:-$HOME/.claude-account}; export CLAUDE_CONFIG_DIR
mkdir -p "$CLAUDE_CONFIG_DIR"; chmod 700 "$CLAUDE_CONFIG_DIR"
codex_home=${CODEX_HOME:-$HOME/.codex}
jq -r '.bundle // {} | to_entries[] | [.key, .value] | @tsv' "$response" >"$tmp_dir/bundle.tsv"
while IFS="$(printf '\t')" read -r path encoded; do
  case "$path" in ''|/*|../*|*/../*|*/..) fail 'bootstrap returned an unsafe bundle path' ;; esac
  # A Codex rollout travels at its path contract under Codex's own home; every
  # other bundle file is Claude's (WI-3868).
  case "$path" in sessions/*) dest="$codex_home/$path" ;; *) dest="$CLAUDE_CONFIG_DIR/$path" ;; esac
  mkdir -p "$(dirname "$dest")"; chmod 700 "$(dirname "$dest")"
  printf '%s' "$encoded" | base64 -d >"$dest" || fail 'bootstrap returned invalid bundle data'; chmod 600 "$dest"
done <"$tmp_dir/bundle.tsv"
# A pod with no account bundle must still start: the CLI's own signed-out
# state is the honest answer, not a crash. Say which login is missing so the
# pod's log names it before the CLI's onboarding screen appears (WI-4130).
# WI-4832: a pod whose account has a long-lived token (CLAUDE_CODE_OAUTH_TOKEN,
# from a per-session Secret) signs in with it and refreshes nothing. Claude
# Code ranks the token above the login file; remove a stray top-level file too,
# so a single-use refresh token never sits in the pod to be burned.
if [ -n "${CLAUDE_CODE_OAUTH_TOKEN:-}" ]; then
  rm -f "$CLAUDE_CONFIG_DIR/.credentials.json"
elif [ "$VOGT_CLI" = claude ] && [ -z "$(find "$CLAUDE_CONFIG_DIR" -name .credentials.json -type f -print -quit 2>/dev/null)" ]; then
  printf 'session-entrypoint: no Claude Code credentials in the session bundle; Claude Code starts signed out (log in inside the session, or configure ENGINE_AGENT_CLAUDE_ACCOUNTS)\n' >&2
fi
step=brokered-env; say brokered-env
# WI-3886: a name declared ondemand is fetched around the CLI that needs it,
# never exported into this shell. A bootstrap response that also carries a
# value for one is a contract violation: exporting it would put a provider key
# in the pod's whole process tree for the session's life.
ondemand=$(jq -r '.env.AGENT_AUTH_ONDEMAND // ""' "$response")
jq -r '.env // {} | to_entries[] | [.key, (.value|tostring)] | @tsv' "$response" >"$tmp_dir/env.tsv"
while IFS="$(printf '\t')" read -r name value; do
  case "$name" in ''|[!A-Za-z_]*|*[!A-Za-z0-9_]*) fail 'bootstrap returned an invalid environment name' ;; esac
  case " $ondemand " in *" $name "*) fail "bootstrap returned a value for ondemand variable $name; provider values are fetched at launch and never exported" ;; esac
  case "$name" in VOGT_BOOTSTRAP_TOKEN|VOGT_BOOTSTRAP_TOKEN_FILE|VOGT_AGENT_BOOTSTRAP_TOKEN) continue ;; esac
  export "$name=$value"
done <"$tmp_dir/env.tsv"
step=launch-secrets; say launch-secrets
# WI-4517: the manifest's launch-time names, as `vogt-agent-auth run` resolves
# them on a host. The bootstrap carries names only; each value comes through
# the engine broker (which audits the name) straight into this shell's
# environment, never the pod spec, a Secret or an argument. A required name
# that fails stops the launch; an optional one is skipped with a warning.
# The fetches run concurrently, at most launch_jobs at a time: each is an
# Infisical round trip behind the broker (~0.85 s), so a dozen in series cost
# 12-16 s of every pod start (WI-4546). The broker still audits and rate-limits
# each name; results are applied here in manifest order, so the breadcrumb and
# the error reported for a failed required name do not depend on timing.
launch_granted=""
launch_jobs="${VOGT_LAUNCH_FETCH_JOBS:-6}"
launch_dir="$tmp_dir/launch"
mkdir -m 700 "$launch_dir"
for name in ${AGENT_AUTH_LAUNCH_REQUIRED:-} ${AGENT_AUTH_LAUNCH_OPTIONAL:-}; do
  case "$name" in ''|[!A-Za-z_]*|*[!A-Za-z0-9_]*) fail "bootstrap returned an invalid launch-time name: $name" ;; esac
done
running=0
for name in ${AGENT_AUTH_LAUNCH_REQUIRED:-} ${AGENT_AUTH_LAUNCH_OPTIONAL:-}; do
  (
    if v=$(vogt-agent-auth fetch "$name" 2>"$launch_dir/$name.err") && [ -n "$v" ]; then
      printf '%s' "$v" >"$launch_dir/$name.val"
    fi
  ) &
  running=$((running + 1))
  if [ "$running" -ge "$launch_jobs" ]; then wait; running=0; fi
done
wait
apply_launch() {
  [ -r "$launch_dir/$1.val" ] || return 1
  value=$(cat "$launch_dir/$1.val"); rm -f "$launch_dir/$1.val"
  export "$1=$value"; launch_granted="$launch_granted${launch_granted:+ }$1"
}
for name in ${AGENT_AUTH_LAUNCH_REQUIRED:-}; do
  apply_launch "$name" || fail "required agent-auth secret $name could not be fetched through the broker: $(tail -n1 "$launch_dir/$name.err" 2>/dev/null | cut -c1-300)"
done
for name in ${AGENT_AUTH_LAUNCH_OPTIONAL:-}; do
  apply_launch "$name" || printf 'session-entrypoint: WARNING: optional agent-auth secret %s was not delivered; skipped: %s\n' \
    "$name" "$(tail -n1 "$launch_dir/$name.err" 2>/dev/null | cut -c1-300)" >&2
done
unset value AGENT_AUTH_LAUNCH_REQUIRED AGENT_AUTH_LAUNCH_OPTIONAL
rm -rf "$launch_dir"
AGENT_AUTH_GRANTED="$launch_granted${launch_granted:+${AGENT_AUTH_GRANTED:+ }}${AGENT_AUTH_GRANTED:-}"; export AGENT_AUTH_GRANTED
[ -z "$launch_granted" ] || printf 'session-entrypoint: launch-time secrets: %s\n' "$launch_granted" >&2
# WI-5052 / WI-5044: wire HTTPS git auth to the shipped askpass helper (the
# same pair `vogt-agent-auth` exports on a host) so plain `git push` to GitHub
# (`GH_TOKEN`) and Forgejo (`GIT_AUTH_TOKEN` / `FORGEJO_TOKEN`) works without
# interactive prompts, `git config`, or `git -c` (refused by WI-5019). Set
# before `agent_env` so caller-supplied env cannot replace it.
git_askpass=${VOGT_GIT_ASKPASS:-}
if [ -z "$git_askpass" ]; then
  git_askpass=$(command -v vogt-git-askpass 2>/dev/null || true)
  if [ -z "$git_askpass" ] && [ -x /usr/local/bin/vogt-git-askpass ]; then
    git_askpass=/usr/local/bin/vogt-git-askpass
  fi
fi
if [ -n "$git_askpass" ] && [ -x "$git_askpass" ]; then
  export GIT_ASKPASS="$git_askpass"
fi
unset git_askpass
export GIT_TERMINAL_PROMPT=0
step=claude-config; say claude-config
# A Claude session gets what a host-launched one does (WI-3243): the engine's
# MCP endpoints as a --mcp-config file, and the conversation and policy hooks
# in the account's settings. The file names the bearer by reference to
# VOGT_HTTP_TOKEN, so it holds no credential. The session agent adds the
# --settings and --mcp-config flags when it starts claude.
if [ "$VOGT_CLI" = claude ] || [ "$shell_pod" = true ]; then
  mcp_file="$(dirname "$token_file")/mcp.json"
  if jq -e '.mcp_config | type == "object"' "$response" >/dev/null 2>&1; then
    jq '.mcp_config' "$response" >"$mcp_file"; chmod 600 "$mcp_file"; export VOGT_CLAUDE_MCP_CONFIG="$mcp_file"
    # --strict-mcp-config hides these servers from a hand-typed `claude` in the
    # session's shell, which reads user scope only (WI-4327). Merge them there
    # too; the file names the bearer by environment reference, so no credential
    # is written. Best effort, and only the servers the engine owns are replaced.
    user_cfg="$CLAUDE_CONFIG_DIR/.claude.json"
    [ -s "$user_cfg" ] || printf '{}' >"$user_cfg"
    # The account's user config outlives the image that wrote it. An older
    # image's `vogt-mcp-bootstrap` may have registered a read-only server
    # (`*-ro`) whose wrapper this image lacks; Claude then reports
    # `ENOENT ... posix_spawn '/usr/local/bin/vogt-readonly-mcp'` at every
    # start. Drop only `-ro` stdio entries whose absolute command is not
    # executable here; the next bootstrap re-registers them where it can run.
    jq -r '(.mcpServers // {}) | to_entries[]
        | select((.key | endswith("-ro")) and ((.value.command // "") | startswith("/")))
        | [.key, .value.command] | @tsv' "$user_cfg" 2>/dev/null \
      | while IFS="$(printf '\t')" read -r stale_name stale_cmd; do
          [ -x "$stale_cmd" ] && continue
          jq --arg n "$stale_name" 'del(.mcpServers[$n])' "$user_cfg" >"$user_cfg.new" 2>/dev/null \
            && chmod 600 "$user_cfg.new" && mv "$user_cfg.new" "$user_cfg" \
            && printf 'session-entrypoint: dropped stale MCP server %s (%s is not installed)\n' "$stale_name" "$stale_cmd" >&2
          rm -f "$user_cfg.new"
        done
    if jq --slurpfile m "$mcp_file" '.mcpServers = ((.mcpServers // {}) + ($m[0].mcpServers // {}))' "$user_cfg" >"$user_cfg.new" 2>/dev/null; then
      chmod 600 "$user_cfg.new"; mv "$user_cfg.new" "$user_cfg"
    else
      rm -f "$user_cfg.new"; printf 'session-entrypoint: could not register MCP servers at user scope; continuing\n' >&2
    fi
  else
    printf 'session-entrypoint: the bootstrap response carries no mcp_config\n' >&2
  fi
  # Claude Code trusts its own bundle, not the system store; the engine may
  # sit behind a local CA.
  if [ -n "${VOGT_EXTRA_CA_FILE:-}" ] && [ -z "${NODE_EXTRA_CA_CERTS:-}" ]; then
    NODE_EXTRA_CA_CERTS=$VOGT_EXTRA_CA_FILE; export NODE_EXTRA_CA_CERTS
  fi
fi
if [ "$VOGT_CLI" = claude ]; then
  # Best effort, as in the merged image's entrypoint: a hook that cannot be
  # installed must not stop the session from starting.
  if command -v vogt-claude-session-hook >/dev/null 2>&1; then
    vogt-claude-session-hook install || printf 'session-entrypoint: could not add the conversation hook; continuing\n' >&2
  fi
  if command -v vogt-policy-hook >/dev/null 2>&1; then
    vogt-policy-hook install-policy || printf 'session-entrypoint: could not add the policy hook; continuing\n' >&2
  fi
  # What of the posture is actually in place, named so the pod smoke can
  # assert it from the pod's log: the policy file the session agent will pass
  # to --settings, the MCP file, and each hook in the account's settings.
  posture=""
  settings_file=${VOGT_CLAUDE_SETTINGS_FILE:-/usr/local/share/vogt/driven-session-settings.json}
  if [ "$settings_file" != off ] && [ -r "$settings_file" ]; then posture="$posture settings"
  elif [ "$settings_file" != off ]; then printf 'session-entrypoint: policy file %s is not readable\n' "$settings_file" >&2; fi
  [ -n "${VOGT_CLAUDE_MCP_CONFIG:-}" ] && jq -e '.mcpServers | type == "object"' "$VOGT_CLAUDE_MCP_CONFIG" >/dev/null 2>&1 && posture="$posture mcp-config"
  hooked() { hook_path=$(command -v "$1" 2>/dev/null) && grep -qF "$hook_path" "$CLAUDE_CONFIG_DIR/settings.json" 2>/dev/null; }
  hooked vogt-policy-hook && posture="$posture policy-hook"
  hooked vogt-claude-session-hook && posture="$posture session-hook"
  printf 'session-entrypoint: claude posture:%s\n' "$posture" >&2
fi
# Codex and opencode read their MCP servers from their own config (WI-3161).
# The bootstrap response carries the file's content; the bearer is named by
# environment variable, so no credential is written. An existing config keeps
# its own settings: the engine's servers replace only the tables it owns.
if { [ "$VOGT_CLI" = codex ] || [ "$shell_pod" = true ]; } && [ -n "$(jq -r '.codex_config // empty' "$response")" ]; then
  mkdir -p "$codex_home"; chmod 700 "$codex_home"
  codex_cfg="$codex_home/config.toml"
  codex_fragment="$codex_home/vogt-codex.toml"
  jq -r '.codex_config' "$response" >"$tmp_dir/codex-fragment.toml"
  # Providers and model selection are per-launch `-c` overrides now (WI-3882);
  # the session agent reads the full fragment and builds them. Only the MCP
  # tables stay in the shared config, so a person can still use it.
  awk '
    /^[ \t]*\[/ { in_mcp = ($0 ~ /^[ \t]*\[\[?[ \t]*mcp_servers\./) }
    in_mcp { print }
  ' "$tmp_dir/codex-fragment.toml" >"$tmp_dir/codex-mcp.toml"
  # A shell pod has no session agent to pass the providers as `-c` overrides
  # (WI-4521): its shared config takes the whole fragment, root keys first.
  owned='vogt|vogt-prod|cadastre|crw'; : >"$tmp_dir/codex-root.toml"
  if [ "$shell_pod" = true ]; then
    awk '/^[ \t]*\[/ { exit } { print }' "$tmp_dir/codex-fragment.toml" >"$tmp_dir/codex-root.toml"
    awk '/^[ \t]*\[/ { seen = 1; in_mcp = ($0 ~ /^[ \t]*\[\[?[ \t]*mcp_servers\./) } seen && !in_mcp { print }' \
      "$tmp_dir/codex-fragment.toml" >>"$tmp_dir/codex-mcp.toml"
    providers=$(sed -n 's/^[ \t]*\[model_providers\.\([A-Za-z0-9_-]*\)\].*/\1/p' "$tmp_dir/codex-fragment.toml" | paste -sd'|' -)
    [ -z "$providers" ] || owned="$owned|$providers"
  fi
  if [ -f "$codex_cfg" ]; then
    # Drop earlier definitions of the servers the engine owns (vogt, cadastre,
    # and since WI-4489 vogt-prod and crw, so a worker set's trim is not undone
    # by a stale table), keep the rest. A table
    # header is compared with its spaces and quotes removed, so [mcp_servers."vogt"],
    # [ mcp_servers . 'vogt' ] and [mcp_servers.vogt.env] all match, as do
    # single-line dotted keys (mcp_servers.vogt.url = ... at the top level, vogt.url
    # = ... under [mcp_servers]). A multi-line value on such a dotted key is not split.
    awk -v owned="$owned" -v shell="$shell_pod" '
      /^[ \t]*\[\[?[^][]*\]\]?[ \t]*(#.*)?$/ {
        h = $0; sub(/[ \t]*#.*$/, "", h); gsub(/[ \t"\047]/, "", h)
        skip = (h ~ ("^\\[\\[?(mcp_servers|model_providers)\\.(" owned ")(\\.|\\])"))
        root = (h == "[mcp_servers]") ? 2 : 0
        if (skip) next
        print; next
      }
      BEGIN { root = 1 }
      skip { next }
      root && /=/ {
        k = $0; sub(/[ \t]*=.*$/, "", k); gsub(/[ \t"\047]/, "", k)
        if (root == 1 && shell == "true" && (k == "model" || k == "model_provider")) next
        if (root == 1 && k ~ /^mcp_servers\.(vogt|vogt-prod|cadastre|crw)(\.|$)/) next
        if (root == 2 && k ~ /^(vogt|vogt-prod|cadastre|crw)(\.|$)/) next
      }
      { print }
    ' "$codex_cfg" >"$tmp_dir/codex.toml"
  else : >"$tmp_dir/codex.toml"; fi
  cat "$tmp_dir/codex-root.toml" "$tmp_dir/codex.toml" >"$tmp_dir/codex-merged.toml"
  mv "$tmp_dir/codex-merged.toml" "$tmp_dir/codex.toml"
  cat "$tmp_dir/codex-mcp.toml" >>"$tmp_dir/codex.toml"
  cat "$tmp_dir/codex.toml" >"$codex_cfg"; chmod 600 "$codex_cfg"
  cat "$tmp_dir/codex-fragment.toml" >"$codex_fragment"; chmod 600 "$codex_fragment"
  export VOGT_CODEX_CONFIG_FILE="$codex_fragment"
  printf 'session-entrypoint: codex posture: mcp-config\n' >&2
fi
# WI-4521: in a shell pod a hand-typed `claude` or `codex` fetches the
# brokered keys its config names (provider `env_key`s, MCP bearers) through
# the broker as it starts, as the session agent does for a driven launch. The
# functions run in a subshell, so a key lives only in that CLI's environment,
# never in the login shell's. They are sourced by the login shell.
if [ "$shell_pod" = true ]; then
  keys=$( { sed -n 's/^[ \t]*\(env_key\|bearer_token_env_var\)[ \t]*=[ \t]*"\([A-Za-z_][A-Za-z0-9_]*\)".*/\2/p' "${codex_fragment:-/dev/null}" 2>/dev/null
    grep -o '[$][{][A-Za-z_][A-Za-z0-9_]*[}]' "${VOGT_CLAUDE_MCP_CONFIG:-/dev/null}" 2>/dev/null | tr -d '{}$'; } | sort -u | tr '\n' ' ')
  agents_rc="${XDG_CONFIG_HOME:-$HOME/.config}/vogt/shell-agents.sh"
  mkdir -p "$(dirname "$agents_rc")"
  {
    printf '# Written by session-entrypoint (WI-4521). Brokered keys, fetched per launch.\n'
    printf '__vogt_key_names="%s"\n' "$keys"
    cat <<'RC'
__vogt_keys() {
  for __k in $__vogt_key_names; do
    eval "[ -n \"\${$__k:-}\" ]" && continue
    if __v=$(vogt-agent-auth fetch "$__k"); then export "$__k=$__v"
    else printf 'vogt: brokered key %s was not delivered\n' "$__k" >&2; fi
  done
  unset __k __v
}
claude() ( __vogt_keys; exec claude "$@" )
codex() ( __vogt_keys; exec codex "$@" )
RC
  } >"$agents_rc"
  chmod 600 "$agents_rc"
  line=". \"$agents_rc\""
  # A login shell reads ~/.bash_profile (which then shadows ~/.profile, so it
  # sources that first); a nested shell reads ~/.bashrc.
  if [ ! -e "$HOME/.bash_profile" ]; then
    # shellcheck disable=SC2016 # expanded by the login shell
    printf '[ -f "$HOME/.profile" ] && . "$HOME/.profile"\n' >"$HOME/.bash_profile"
  fi
  for rc in "$HOME/.bash_profile" "$HOME/.bashrc"; do
    grep -qxF "$line" "$rc" 2>/dev/null || printf '%s\n' "$line" >>"$rc"
  done
  printf 'session-entrypoint: shell posture: claude and codex config, brokered keys:%s\n' "${keys:+ $keys}" >&2
fi
# A workspace pod whose tree did not arrive (the pod's workspace-config init
# container could not fetch the snapshot) says so loudly, like a degraded
# agent-auth launch: without it the agent has none of the estate's rules or
# skills, and nothing else in the session would tell anyone.
if [ -n "${VOGT_WORKSPACE_ROOT:-}" ] && [ ! -e "$VOGT_WORKSPACE_ROOT/AGENTS.md" ] && [ ! -e "$VOGT_WORKSPACE_ROOT/CLAUDE.md" ]; then
  ws_reason=$(head -c 300 "$VOGT_WORKSPACE_ROOT/.workspace-unavailable" 2>/dev/null || true)
  printf '\n*** workspace config unavailable: %s\n*** This session started WITHOUT the workspace AGENTS.md, CLAUDE.md, rules and skills (%s is empty).\n*** Report it to oversight; a new session gets the tree once the engine serves it.\n\n' \
    "${ws_reason:-no snapshot in the workspace tree}" "$VOGT_WORKSPACE_ROOT" >&2
fi
# WI-3374: a workspace pod's shared Codex skills live in the read-only tree,
# while CODEX_HOME is the pod's own writable home. Copy them in when the home
# does not have them yet, and never replace one the engine's bundle seeded.
# A shell pod gets them too: its operator types `codex` by hand.
if { [ "$VOGT_CLI" = codex ] || [ "$shell_pod" = true ]; } && [ -n "${VOGT_WORKSPACE_ROOT:-}" ] && [ -d "$VOGT_WORKSPACE_ROOT/.codex/skills" ]; then
  mkdir -p "$codex_home/skills"
  cp -R "$VOGT_WORKSPACE_ROOT/.codex/skills/." "$codex_home/skills/" 2>/dev/null ||
    printf 'session-entrypoint: could not copy the workspace Codex skills; continuing\n' >&2
fi
# WI-5329: the same for Claude. The workspace's shared skills live in the
# read-only tree, CLAUDE_CONFIG_DIR is the pod's own writable home, and the
# session's cwd (the clone) is outside the workspace, so project-level skills
# never load. `cp -n` keeps any skill the engine's bundle seeded. A shell pod
# gets them too: its operator types `claude` by hand.
if { [ "$VOGT_CLI" = claude ] || [ "$shell_pod" = true ]; } && [ -n "${VOGT_WORKSPACE_ROOT:-}" ] && [ -d "$VOGT_WORKSPACE_ROOT/.claude/skills" ]; then
  mkdir -p "$CLAUDE_CONFIG_DIR/skills"
  cp -Rn "$VOGT_WORKSPACE_ROOT/.claude/skills/." "$CLAUDE_CONFIG_DIR/skills/" 2>/dev/null ||
    printf 'session-entrypoint: could not copy the workspace Claude skills; continuing\n' >&2
fi
if [ "$VOGT_CLI" = opencode ] && jq -e '.opencode_config | type == "object"' "$response" >/dev/null 2>&1; then
  oc_dir=${XDG_CONFIG_HOME:-$HOME/.config}/opencode; mkdir -p "$oc_dir"; chmod 700 "$oc_dir"
  jq '.opencode_config' "$response" >"$oc_dir/opencode.json"; chmod 600 "$oc_dir/opencode.json"
  export VOGT_OPENCODE_MCP_CONFIG="$oc_dir/opencode.json"
  printf 'session-entrypoint: opencode posture: mcp-config\n' >&2
fi
# opencode reads AGENTS.md and skills only up to the checkout's git root, and
# its global ones from its own config directory, so it saw none of the
# workspace tree above the clone. Point its global config at the read-only
# tree: AGENTS.md and the rules as instructions, the shared skills as a skill
# path. A shell pod gets this too, for a hand-typed `opencode`.
if { [ "$VOGT_CLI" = opencode ] || [ "$shell_pod" = true ]; } && [ -n "${VOGT_WORKSPACE_ROOT:-}" ] && [ -e "$VOGT_WORKSPACE_ROOT/AGENTS.md" ]; then
  oc_dir=${XDG_CONFIG_HOME:-$HOME/.config}/opencode; mkdir -p "$oc_dir"; chmod 700 "$oc_dir"
  oc_file="$oc_dir/opencode.json"
  [ -s "$oc_file" ] || printf '{}' >"$oc_file"
  if jq --arg root "$VOGT_WORKSPACE_ROOT" '
      def add($xs): reduce $xs[] as $x (. // []; if index([$x]) then . else . + [$x] end);
      .instructions |= add([$root + "/AGENTS.md", $root + "/.claude/rules/*.md"])
      | .skills.paths |= add([$root + "/.claude/skills"])' \
      "$oc_file" >"$oc_file.vogt-new"; then
    mv "$oc_file.vogt-new" "$oc_file"; chmod 600 "$oc_file"
  else
    rm -f "$oc_file.vogt-new"
    printf 'session-entrypoint: could not point opencode at the workspace guidance; continuing\n' >&2
  fi
fi
# Same rule as Claude above: opencode has no credential in the image, so a
# pod without a brokered provider key or stored login starts signed out rather
# than failing before its first turn.
# WI-4296: the engine's registered LLM providers arrive in that config, keys
# named by reference only; the log names the providers and the model so a
# session's replies can be traced to them.
if [ "$VOGT_CLI" = opencode ]; then
  oc_auth="${XDG_DATA_HOME:-$HOME/.local/share}/opencode/auth.json"
  oc_providers=$(jq -r '.opencode_config.provider // {} | keys | join(" ")' "$response" 2>/dev/null || true)
  if [ -n "$oc_providers" ]; then
    printf 'session-entrypoint: opencode providers: %s; model: %s\n' "$oc_providers" "${VOGT_MODEL:-opencode default}" >&2
  elif [ ! -s "$oc_auth" ] && [ -z "${ANTHROPIC_API_KEY:-}${OPENAI_API_KEY:-}${OPENROUTER_API_KEY:-}${GEMINI_API_KEY:-}${GOOGLE_GENERATIVE_AI_API_KEY:-}${DEEPSEEK_API_KEY:-}" ]; then
    printf 'session-entrypoint: no opencode login or provider key in the session environment; opencode starts signed out\n' >&2
  fi
fi
source_kind=$(jq -r '.source.location.kind' "$response")
source_repo=$(jq -r '.source.location.repo' "$response")
source_ref=$(jq -r '.source.ref' "$response")
VOGT_GRAFT_LINE=$source_ref
step=source-token; say source-token
# The source credential (scoped to this repo and ref) arrives as .source_token
# (.graft_token from an engine one release older) and is kept in a 0600 file;
# without one the session token is tried.
source_token_file=$token_file
if [ -n "$(jq -r '.source_token // .graft_token // empty' "$response")" ]; then
  graft_session=$(jq -r '.graft_session // empty' "$response")
  # A graft token goes where `g` reads it: its user config, in the session's
  # own directory, with a server entry that names the same endpoint and token
  # file. A worker then runs plain `g clone`/`g land`; no path has to be known
  # and no token is in an argument or an environment value.
  if [ "$source_kind" = graft ]; then
    [ -n "$graft_session" ] || graft_session=$VOGT_SESSION_ID
    case "$graft_session" in ''|[!A-Za-z0-9]*|*[!A-Za-z0-9._-]*) fail 'bootstrap returned an unsafe graft session id' ;; esac
    graft_home="${XDG_CONFIG_HOME:-$HOME/.config}/graft"
    graft_dir="$graft_home/sessions/$graft_session"
    mkdir -p "$graft_dir"
    chmod 700 "$graft_home" "$graft_dir"
    source_token_file="$graft_dir/trial-1.token"
    jq -j '.source_token // .graft_token' "$response" >"$source_token_file"; chmod 600 "$source_token_file"
    graft_endpoint=$(jq -r '.source.location.endpoint // empty' "$response")
    [ -n "$graft_endpoint" ] || graft_endpoint=${GRAFT_ENDPOINT:-}
    # A quote or a newline cannot be represented in the small config below, and
    # no legitimate endpoint carries one. Without it the token file is still
    # exported, so `g --token-file` keeps working.
    case "$graft_endpoint" in *\"*|*'
'*) graft_endpoint= ;; esac
    if [ -n "$graft_endpoint" ]; then
      printf 'default_server = "vogt-session"\n\n[servers.vogt-session]\nendpoint = "%s"\ntoken_file = "%s"\n' \
        "$graft_endpoint" "$source_token_file" >"$graft_home/config.toml"
      chmod 600 "$graft_home/config.toml"
    fi
    export GRAFT_SESSION_ID="$graft_session"
    [ -z "$graft_endpoint" ] || export GRAFT_ENDPOINT="$graft_endpoint"
  else
    source_token_file="$(dirname "$token_file")/graft-token"
    jq -j '.source_token // .graft_token' "$response" >"$source_token_file"; chmod 600 "$source_token_file"
  fi
  export VOGT_GRAFT_TOKEN_FILE="$source_token_file"
fi
step=clone; say clone
# The clone root is where the project's source is checked out; the session may
# run in a directory inside it, which the bootstrap response carries as
# VOGT_WORK_DIR (WI-3883). Keeping the two apart stops a requested subdirectory
# from moving the checkout itself.
clone_dir=${VOGT_CLONE_DIR:-/work}
work_dir=${VOGT_WORK_DIR:-$clone_dir}
# A bare mkdir under `set -e` would end the script with no reason in the log;
# name the directory so a failed clone step says why (WI-3762).
mkdir -p "$clone_dir" || fail "cannot create $clone_dir"
# WI-4213: a clone that cannot happen or fails must never kill the session; the
# agent still starts (with the brief and its tools) and says so. Nothing below
# prints a token: graft's stderr names the endpoint and the refusal only.
clone_ok=0
if [ "$source_kind" = git ]; then
  # Blank credential.helper for the boot clone so system `credential.helper=store`
  # does not write `~/.git-credentials` during bootstrap when GIT_ASKPASS succeeds.
  if git -c credential.helper= clone --branch "$source_ref" --single-branch "$source_repo" "$clone_dir" >/dev/null 2>"$tmp_dir/git.err"; then
    clone_ok=1
  else
    printf 'session-entrypoint: WARNING: git clone %s into %s failed; the session continues without the source: %s\n' \
      "$source_repo" "$clone_dir" "$(tail -n3 "$tmp_dir/git.err" | tr '\n' ' ' | cut -c1-400)" >&2
  fi
elif [ "$source_kind" = graft ]; then
  if [ -z "${VOGT_GRAFT_TOKEN_FILE:-}" ] || [ -n "${VOGT_GRAFT_TOKEN_UNAVAILABLE:-}" ]; then
    printf 'session-entrypoint: WARNING: skipping clone of %s (line %s): no graft token is available (%s); the session continues without the source\n' \
      "$source_repo" "$source_ref" "${VOGT_GRAFT_TOKEN_UNAVAILABLE:-the bootstrap response carried no source token}" >&2
  elif graft --token-file "$source_token_file" clone "$source_repo" "$clone_dir" --line "$source_ref" >/dev/null 2>"$tmp_dir/graft.err"; then
    clone_ok=1
  else
    printf 'session-entrypoint: WARNING: clone failed: g clone %s --line %s into %s failed (GRAFT_ENDPOINT=%s); the session continues without the source: %s\n' \
      "$source_repo" "$source_ref" "$clone_dir" "${GRAFT_ENDPOINT:-unset}" "$(tail -n3 "$tmp_dir/graft.err" | tr '\n' ' ' | cut -c1-400)" >&2
  fi
else
  fail "unsupported source kind: $source_kind"
fi
[ "$clone_ok" = 1 ] || mkdir -p "$work_dir" || fail "cannot create $work_dir"
[ -d "$work_dir" ] || fail "the session's cwd is not in the clone: $work_dir"
# WI-5564: a graft session's uncommitted work outlives the pod as checkpoint
# drafts. The state file names the workspace root and the token file (paths
# only) for vogt-graft-checkpoint, which the pod's preStop hook runs; a
# background loop also checkpoints every VOGT_GRAFT_CHECKPOINT_INTERVAL
# seconds, since a kubelet eviction can skip preStop.
if [ "$clone_ok" = 1 ] && [ "$source_kind" = graft ]; then
  checkpoint_state=${VOGT_GRAFT_CHECKPOINT_STATE:-/run/vogt/graft-checkpoint.env}
  if mkdir -p "$(dirname "$checkpoint_state")" 2>/dev/null &&
    printf 'dir=%s\ntoken=%s\n' "$clone_dir" "$source_token_file" >"$checkpoint_state" 2>/dev/null; then
    chmod 600 "$checkpoint_state"
    if command -v vogt-graft-checkpoint >/dev/null 2>&1; then
      VOGT_GRAFT_CHECKPOINT_STATE=$checkpoint_state vogt-graft-checkpoint --loop </dev/null >/dev/null &
    fi
  else
    printf 'session-entrypoint: could not write %s; uncommitted work is not checkpointed\n' "$checkpoint_state" >&2
  fi
fi
# /work is a per-pod emptyDir: kubelet gives it a root-owned mount point even
# though the pod runs as uid 1000 (fsGroup only sets the group), so git refuses
# it with "dubious ownership" (exit 128) and the git view below silently fails.
# Trust exactly this clone path in the session user's own global config (HOME
# is per-pod and writable). Never a wildcard. Best effort: the boot must go on.
if ! git config --global --get-all safe.directory 2>/dev/null | grep -qxF "$clone_dir"; then
  git config --global --add safe.directory "$clone_dir" 2>/dev/null || true
fi
# WI-3356: give /work a read-only git view so `git log -1 -p`, `git diff` and
# `git status` work in the pod (reviewers and most briefs assume git). graft
# has no git export, so the view is built from the clone: a baseline commit of
# the line's tree before its tip changeset, and the tip as the next commit, so
# `git log -1 -p` shows the last landed change. No remote is configured, so
# nothing can be pushed; commits and lands still go through `g`. Best effort: a
# failure leaves a single commit of the cloned tree, or no git view, and never
# stops the boot.
git_view() {
  command -v git >/dev/null 2>&1 || return 0
  [ -e "$clone_dir/.git" ] && return 0
  gv() { git -C "$clone_dir" -c user.name=graft -c user.email=graft@localhost -c core.hooksPath=/dev/null "$@"; }
  gg() { graft --token-file "$source_token_file" -C "$clone_dir" "$@"; }
  gv init -q 2>/dev/null || return 0
  printf '.graft/\n.vogt/\n' >"$clone_dir/.git/info/exclude"
  gv add -A -f -- . ':(exclude).graft' ':(exclude).vogt' >/dev/null 2>&1 || return 0
  tree=$(gv write-tree 2>/dev/null) || return 0
  tip_json=$(gg --json log --limit 1 2>/dev/null) || tip_json=
  tip=$(printf '%s' "$tip_json" | jq -r '.changesets[0].id // empty' 2>/dev/null) || tip=
  parent=$(printf '%s' "$tip_json" | jq -r '.next // empty' 2>/dev/null) || parent=
  subject=$(printf '%s' "$tip_json" | jq -r '.changesets[0].subject // empty' 2>/dev/null) || subject=
  head=
  if [ -n "$tip" ] && [ -n "$parent" ] && command -v patch >/dev/null 2>&1 \
     && gg diff "$parent" "$tip" >"$tmp_dir/tip.patch" 2>/dev/null && [ -s "$tmp_dir/tip.patch" ]; then
    # Undo the tip's patch on the files to get the parent's tree, commit it,
    # then commit the real tree on top.
    if (cd "$clone_dir" && patch -R -E -p1 -s -f --no-backup-if-mismatch <"$tmp_dir/tip.patch" >/dev/null 2>&1) \
       && gv add -A -f -- . ':(exclude).graft' ':(exclude).vogt' >/dev/null 2>&1 && ptree=$(gv write-tree 2>/dev/null) \
       && base=$(printf 'graft %s: before %s\n' "$VOGT_GRAFT_LINE" "$tip" | gv commit-tree "$ptree" 2>/dev/null) \
       && head=$(printf '%s\n\ngraft changeset %s\n' "$subject" "$tip" | gv commit-tree "$tree" -p "$base" 2>/dev/null); then
      :
    else
      head=
    fi
  fi
  if [ -z "$head" ]; then
    head=$(printf 'graft %s at %s\n' "$VOGT_GRAFT_LINE" "${tip:-tip}" | gv commit-tree "$tree" 2>/dev/null) || return 0
  fi
  # Restore the files to the real tree whichever way the commits were built.
  gv update-ref HEAD "$head" && gv reset -q --hard >/dev/null 2>&1 && gv clean -fdq >/dev/null 2>&1 || true
  printf 'session-entrypoint: git view of %s ready (read-only; land with g)\n' "$clone_dir" >&2
}
step=git-view; say git-view
if [ "$clone_ok" = 1 ]; then git_view || printf 'session-entrypoint: could not build a git view of %s; continuing\n' "$clone_dir" >&2; fi
step=brief; say brief
add_dir=${VOGT_ADD_DIR:-$clone_dir/.vogt}; mkdir -p "$add_dir"; chmod 700 "$add_dir"
jq -r '.brief // ""' "$response" >"$add_dir/brief.md"; chmod 600 "$add_dir/brief.md"
# graft reads ignore files inside the tree, not .git/info/exclude: a "*" here
# keeps the brief (and the dir's own ignore file) out of `g status` and `g commit`.
printf '*\n' >"$add_dir/.gitignore"; chmod 600 "$add_dir/.gitignore"
export VOGT_ADD_DIR="$add_dir"
export VOGT_SESSION_CWD="$work_dir"; export VOGT_SESSION_BRIEF_FILE="$add_dir/brief.md"
# The caller's own environment (WI-3883) is applied here, after the clone and
# the git view that spend the source credential, and nowhere earlier:
# exporting it into this shell before `graft clone` would let a caller name
# GRAFT_ENDPOINT (or another credential lookup's target) and receive the
# token. A name the engine already set keeps the engine's value, so the
# bootstrap response's own `env` wins. The engine refused every dangerous
# name at start; the name is checked again because a response is data.
if jq -e '(.agent_env | type) == "object"' "$response" >/dev/null 2>&1; then
  jq -r '.agent_env | to_entries[] | [.key, (.value|tostring)] | @tsv' "$response" >"$tmp_dir/agent-env.tsv"
  while IFS="$(printf '\t')" read -r name value; do
    [ -n "$name" ] || continue
    case "$name" in [!A-Z_]*|*[!A-Z0-9_]*) fail "bootstrap returned an invalid agent environment name: $name" ;; esac
    eval "already=\${$name+x}"
    [ -z "$already" ] || continue
    export "$name=$value"
  done <"$tmp_dir/agent-env.tsv"
fi
# WI-4981: agy asks, on a fresh profile, for its onboarding pages and then
# whether to trust the folder; a driven pod would sit at those modals. Answer
# them in the pod's own HOME as agy_config::prepare does for a host session:
# onboarding complete, the session cwd in trustedWorkspaces. Every other key
# is kept, a file that is not a JSON object is left alone, and the login token
# is never touched. Best effort: agy starts either way.
if [ "$VOGT_CLI" = agy ]; then
  # The policy hook's agy adapter (WI-4967), in ~/.gemini/config/hooks.json.
  # WI-4965 (batch 244 B2): the shell posture below (sandbox off, command(*))
  # is safe only while that hook gates every command, so it fails closed. It is
  # written only once the hook is confirmed: hooks.json names it, and actually
  # running it on an unreadable payload answers "deny" (the adapter's
  # fail-closed path, which asks the engine nothing). The run is the check, not
  # `-x`: as root `-x` is true for any execute bit, so it proves nothing. Otherwise agy
  # keeps its defaults (sandbox on, no shell pre-allow) and a WARNING says why.
  agy_hook_ok=false agy_hook_why="vogt-policy-hook is not installed in the image"
  if command -v vogt-policy-hook >/dev/null 2>&1; then
    agy_hooks="$HOME/.gemini/config/hooks.json"
    if ! vogt-policy-hook install-policy-agy; then agy_hook_why="install-policy-agy failed"
    elif ! agy_hook_cmd=$(jq -er '."vogt-policy".PreToolUse[]? | select(.matcher == "*") | .hooks[]? | select(.type == "command") | .command | strings' "$agy_hooks" 2>/dev/null | head -n1) ||
         [ -z "$agy_hook_cmd" ]; then agy_hook_why="$agy_hooks has no vogt-policy PreToolUse entry"
    elif [ "${agy_hook_cmd##* }" != agy ] || [ ! -f "${agy_hook_cmd% agy}" ]; then
      agy_hook_why="the hook command in $agy_hooks is not an agy adapter file"
    elif ! agy_probe=$(printf '{}' | "${agy_hook_cmd% agy}" agy 2>/dev/null) ||
         [ "$(printf '%s' "$agy_probe" | jq -r '.decision // empty' 2>/dev/null)" != deny ]; then
      agy_hook_why="the hook's dry run did not deny an unreadable payload"
    else agy_hook_ok=true agy_hook_why=""
    fi
    unset agy_hooks agy_hook_cmd agy_probe
  fi
  [ "$agy_hook_ok" = true ] || printf 'session-entrypoint: WARNING: agy policy hook not confirmed (%s); agy keeps its terminal sandbox and shell commands are not pre-allowed\n' "$agy_hook_why" >&2
  # The engine's MCP servers (vogt, cadastre and the project's mcp_extra)
  # arrive Claude-shaped, bearers by ${VAR} reference. agy expands no
  # references, so each one is resolved here (from the environment, else the
  # broker) inside a subshell and written only into the 0600
  # ~/.gemini/config/mcp_config.json, never into argv or the log. A server
  # whose bearer can't be had is left out; servers the engine does not own
  # are kept.
  agy_mcp_names='[]'
  if jq -e '.mcp_config.mcpServers | type == "object"' "$response" >/dev/null 2>&1; then
    agy_cfg="$HOME/.gemini/config"; mkdir -p "$agy_cfg"; chmod 700 "$agy_cfg"
    jq '.mcp_config' "$response" >"$tmp_dir/agy-mcp.in"
    agy_mcp=$(
      for k in $(grep -o '[$][{][A-Za-z_][A-Za-z0-9_]*[}]' "$tmp_dir/agy-mcp.in" | tr -d '{}$' | sort -u); do
        eval "have=\${$k:+x}"
        if [ -z "$have" ] && command -v vogt-agent-auth >/dev/null 2>&1 && v=$(vogt-agent-auth fetch "$k" 2>/dev/null) && [ -n "$v" ]; then
          export "$k=$v"
        fi
        export "${k?}"
      done
      [ -s "$agy_cfg/mcp_config.json" ] && jq -e 'type == "object"' "$agy_cfg/mcp_config.json" >/dev/null 2>&1 &&
        cp "$agy_cfg/mcp_config.json" "$tmp_dir/agy-mcp.old" || printf '{}' >"$tmp_dir/agy-mcp.old"
      # shellcheck disable=SC2016,SC2046 # jq's own variables; one positional per server name
      jq --slurpfile old "$tmp_dir/agy-mcp.old" '
        def resolve: gsub("\\$\\{(?<k>[A-Za-z_][A-Za-z0-9_]*)\\}"; (($ENV[.k] // "") | if . == "" then "\u0000" else . end));
        (.mcpServers | to_entries | map(
          {key, value: ({serverUrl: .value.url}
            + (if .value.headers then {headers: (.value.headers | map_values(resolve))} else {} end))}
          | select([.value.headers // {} | .[] | contains("\u0000")] | any | not)) | from_entries) as $new
        | ($old[0] | if (.mcpServers | type) == "object" then . else . + {mcpServers: {}} end)
        | .mcpServers = (.mcpServers + $new)
        | {config: ., names: ($new | keys), dropped: ([$ARGS.positional[]] - ($new | keys))}
      ' "$tmp_dir/agy-mcp.in" --args $(jq -r '.mcpServers | keys[]' "$tmp_dir/agy-mcp.in") </dev/null
    ) || agy_mcp=
    if [ -n "$agy_mcp" ] && printf '%s' "$agy_mcp" | jq '.config' >"$agy_cfg/mcp_config.json.vogt-new" &&
       chmod 600 "$agy_cfg/mcp_config.json.vogt-new" && mv "$agy_cfg/mcp_config.json.vogt-new" "$agy_cfg/mcp_config.json"; then
      printf 'session-entrypoint: agy posture: mcp-config %s\n' "$(printf '%s' "$agy_mcp" | jq -r '.names | join(",")')" >&2
      agy_mcp_names=$(printf '%s' "$agy_mcp" | jq -c '.names') || agy_mcp_names='[]'
      dropped=$(printf '%s' "$agy_mcp" | jq -r '.dropped | join(",")')
      [ -z "$dropped" ] || printf 'session-entrypoint: agy MCP servers left out (no bearer): %s\n' "$dropped" >&2
    else
      rm -f "$agy_cfg/mcp_config.json.vogt-new"; printf 'session-entrypoint: could not write the agy MCP config; continuing\n' >&2
    fi
    unset agy_mcp dropped
    rm -f "$tmp_dir/agy-mcp.in" "$tmp_dir/agy-mcp.old"
  else
    printf 'session-entrypoint: the bootstrap response carries no mcp_config\n' >&2
  fi
  agy_state="$HOME/.gemini/antigravity-cli"
  # WI-5001: the account's stored login. The token is AGY_TOKEN_<ACCOUNT>
  # (the session's account, else VOGT_AGY_ACCOUNT, else "workspace"), fetched
  # through the engine broker straight into agy's 0600 token file, the path
  # file token storage reads. It is never in argv, the environment or a log.
  # A failed fetch leaves agy at its own login screen, with a line saying why.
  agy_account=${VOGT_SESSION_ACCOUNT:-${VOGT_AGY_ACCOUNT:-workspace}}
  agy_token_var=AGY_TOKEN_$(printf '%s' "$agy_account" | tr 'a-z-' 'A-Z_')
  agy_token_file="$agy_state/antigravity-oauth-token"
  agy_token_sum=""
  export AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1
  case "$agy_token_var" in
    AGY_TOKEN_|*[!A-Z0-9_]*) printf 'session-entrypoint: agy account name %s is not usable; agy will ask to sign in\n' "$agy_account" >&2 ;;
    *)
      if mkdir -p "$agy_state" && chmod 700 "$HOME/.gemini" "$agy_state" &&
         vogt-agent-auth fetch "$agy_token_var" >"$agy_token_file.vogt-new" 2>"$tmp_dir/agy-token.err" &&
         [ -s "$agy_token_file.vogt-new" ] && chmod 600 "$agy_token_file.vogt-new" && mv "$agy_token_file.vogt-new" "$agy_token_file"; then
        agy_token_sum=$(agy_token_digest <"$agy_token_file")
        printf 'session-entrypoint: agy posture: signed in from %s (account %s)\n' "$agy_token_var" "$agy_account" >&2
      else
        rm -f "$agy_token_file.vogt-new"
        printf 'session-entrypoint: could not fetch %s; agy will show its login screen: %s\n' "$agy_token_var" "$(tail -n1 "$tmp_dir/agy-token.err" 2>/dev/null | cut -c1-200)" >&2
      fi ;;
  esac
  rm -f "$tmp_dir/agy-token.err"
  agy_seed() { # file jq-filter
    mkdir -p "$(dirname "$1")" 2>/dev/null || return 1
    if [ -s "$1" ]; then jq -e 'type == "object"' "$1" >/dev/null 2>&1 || return 0; cp "$1" "$tmp_dir/agy.in"
    else printf '{}' >"$tmp_dir/agy.in"; fi
    jq --arg cwd "$work_dir" --argjson mcp "$agy_mcp_names" --argjson shell "$agy_hook_ok" "$2" "$tmp_dir/agy.in" >"$1.vogt-new" && chmod 600 "$1.vogt-new" && mv "$1.vogt-new" "$1"
  }
  # WI-4965: in auto mode agy still asks "Allow calling this tool?" for every
  # MCP tool, which would stop a driven worker at its first report. Only the
  # engine's own servers written above (vogt, cadastre, mcp_extra) are
  # pre-allowed, one `mcp(<server>/*)` rule each in settings.json's
  # permissions.allow (agy's own rule syntax; it ships mcp(chrome-devtools/*)).
  # Operator decision on WI-4965 (dec_01M8NGA6GT6SGBNKGFSHAWQKF0): agy's own
  # terminal sandbox is off in pods (enableTerminalSandbox=false), because
  # the pod is the boundary (seccomp, AppArmor, egress policy, admission guard,
  # the vogt policy hook). Without the sandbox agy leaves auto mode and asks
  # before every command, so shell commands are pre-allowed too: command(*).
  # The vogt PreToolUse hook (hooks.json above) still runs first, and its
  # "deny" is a hard block that no allow rule overrides (agy's hook docs:
  # "deny: Hard block the execution immediately"). Existing deny rules are kept.
  # No file or URL rule is added and --dangerously-skip-permissions is never used.
  # enableTerminalSandbox=false alone does not turn the sandbox off: false is
  # agy's default (its Go field is `enableTerminalSandbox,omitempty`, so agy
  # drops the key when it rewrites settings.json), and agentMode, unset, is
  # "auto" (agy v1.5.7+), which turns the terminal sandbox on whatever
  # enableTerminalSandbox says (agy docs, sandbox.md). So agentMode is pinned
  # to "accept-edits": edits auto-accepted (less than auto), commands outside
  # the sandbox, run through command(*) and the policy hook. The engine's
  # --mode accept-edits (agy_args) is the same mode. WI-4965 (batch 247).
  # Both shell keys depend on $agy_hook_ok (the confirmed hook, above): without
  # it they are taken back out, so a stale off/command(*) from an earlier boot
  # does not outlive a broken hook.
  # shellcheck disable=SC2016 # $cwd and $mcp are jq's, bound by --arg/--argjson
  if agy_seed "$agy_state/cache/onboarding.json" '.onboardingComplete = true | .consumerOnboardingComplete = true'      && agy_seed "$agy_state/settings.json" '
       (if (.trustedWorkspaces // [] | type) != "array" then . elif (.trustedWorkspaces // [] | index($cwd)) then . else .trustedWorkspaces = ((.trustedWorkspaces // []) + [$cwd]) end)
       | (if $shell then .enableTerminalSandbox = false | .agentMode = "accept-edits"
          else del(.enableTerminalSandbox) | (if .agentMode == "accept-edits" then del(.agentMode) else . end) end)
       | ((if $shell then ["command(*)"] else [] end) + [$mcp[] | "mcp(\(.)/*)"]) as $rules
       | if (.permissions // {} | type) != "object" or (.permissions.allow // [] | type) != "array" then .
         else .permissions.allow = ((.permissions.allow // []) + ($rules - (.permissions.allow // [])))
           | if $shell then . else .permissions.allow -= ["command(*)"] end end'; then
    printf 'session-entrypoint: agy posture: first-run dialogs pre-answered for %s\n' "$work_dir" >&2
    if [ "$agy_hook_ok" = true ]; then
      printf 'session-entrypoint: agy posture: terminal sandbox off, shell commands pre-allowed (policy hook still gates)\n' >&2
    else
      printf 'session-entrypoint: agy posture: terminal sandbox on (default), shell commands not pre-allowed: no confirmed policy hook\n' >&2
    fi
    [ "$agy_mcp_names" = '[]' ] || printf 'session-entrypoint: agy posture: MCP tools pre-allowed for %s\n' "$(printf '%s' "$agy_mcp_names" | jq -r 'join(",")')" >&2
  else
    printf 'session-entrypoint: could not pre-answer agy first-run dialogs; it may ask\n' >&2
  fi
fi
step=handoff; say handoff
elapsed=$(( $(date +%s) - started_at )); printf 'session-entrypoint: boot completed in %ss\n' "$elapsed" >&2; printf 'vogt_session_boot_seconds %s\n' "$elapsed" >&2
trap - EXIT HUP INT TERM; cleanup
command -v vogt-session-agent >/dev/null 2>&1 || { printf 'session-entrypoint: handoff failed: vogt-session-agent not found\n' >&2; exit 1; }
[ "$VOGT_CLI" = agy ] && [ -n "${agy_token_sum:-}" ] || exec vogt-session-agent
# WI-5001: agy may rotate its refresh token. The agent runs as a child so that,
# when it ends (session end, or the pod's TERM on hibernate), a rotated login
# is stored back for the next pod. Two pods on one account: compare-and-store.
# The broker's current value is read first, and a rotated token is stored only
# if the stored one is still the one this pod booted with; if another pod has
# stored since, its login wins and this one is dropped (logged). The window
# between that read and the store is not atomic; last writer wins there.
agy_store_back() {
  [ -s "$agy_token_file" ] || { printf 'session-entrypoint: agy token file is gone; nothing stored back\n' >&2; return 0; }
  [ "$(agy_token_digest <"$agy_token_file")" != "$agy_token_sum" ] || { printf 'session-entrypoint: agy login unchanged; nothing stored back\n' >&2; return 0; }
  current=$(vogt-agent-auth fetch "$agy_token_var" 2>/dev/null | agy_token_digest)
  if [ "$current" != "$agy_token_sum" ]; then
    printf 'session-entrypoint: %s was stored by another pod since boot; keeping that one, this rotated login is not stored\n' "$agy_token_var" >&2
  elif vogt-agent-auth store "$agy_token_var" <"$agy_token_file" >/dev/null 2>&1; then
    printf 'session-entrypoint: stored the rotated agy login back to %s\n' "$agy_token_var" >&2
  else
    printf 'session-entrypoint: could not store the rotated agy login to %s; the next pod may need to sign in\n' "$agy_token_var" >&2
  fi
}
exec 3<&0
vogt-session-agent 0<&3 3<&- &
agent_pid=$!
exec 3<&-
trap 'kill -TERM "$agent_pid" 2>/dev/null || true' TERM INT HUP
rc=0
while :; do
  rc=0; wait "$agent_pid" || rc=$?
  kill -0 "$agent_pid" 2>/dev/null || break
done
trap - TERM INT HUP
agy_store_back
exit "$rc"
