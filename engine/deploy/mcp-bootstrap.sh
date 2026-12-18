#!/usr/bin/env bash
# Idempotently register Vogt for clients present in the image.
# Registration stores only the endpoint and wrapper command; no bearer value.
set -euo pipefail

# Where an agent in this session should reach Vogt, in the order of what
# actually knows the answer:
#
#   1. `VOGT_MCP_URL`, an explicit override. Unchanged.
#   2. The session's own `VOGT_URL`. `vogt session start` exports the endpoint
#      the operator configured for clients, and it is the only thing
#      here that knows which deployment this session belongs to. Ignoring it
#      is what this script used to do.
#   3. The front door on loopback. In the merged stack the engine is the only
#      published port and the agent runs in this container, so
#      loopback needs no DNS and no certificate — and it cannot go on naming
#      a deployment after that deployment is retired, which is what a default
#      pointing at a specific host would do. The loopback front door belongs to
#      whatever deployment this session is part of.
_vogt_endpoint="${VOGT_MCP_URL:-}"
if [[ -z "$_vogt_endpoint" && -n "${VOGT_URL:-}" ]]; then
    _vogt_endpoint="${VOGT_URL%/}/mcp"
fi
readonly VOGT_ENDPOINT="${_vogt_endpoint:-http://127.0.0.1:8910/mcp}"
unset _vogt_endpoint
readonly VOGT_WRAPPER="/usr/local/bin/vogt-mcp"
readonly VOGT_SRC="${VOGT_SRC:-$HOME/Working/Active/apps/vogt}"

# An optional agent client's state directory is created only when this uid can
# create it. This script runs from `vogt-agent-auth run` on every launch, under
# `set -euo pipefail`, for whichever agent (or non-agent payload) the session
# is starting. One client's home can be unwritable — a vogt-dev engine
# container has no XDG_DATA_HOME, and `~/.local/share` is a root-owned parent
# the kubelet made for the state mount, so opencode's own
# `mkdir ~/.local/share/opencode` returns EACCES. That costs that client's
# registration, never the launch.
# Several clients check the same directory (Vogt, each read-only server,
# Cadastre), so the warning is printed once per directory (WI-4298); the later
# callers still get the failing status.
OPTIONAL_DIR_WARNED=""
optional_dir() {
    local dir="$1" what="$2"
    [[ -d "$dir" ]] && return 0
    if mkdir -p "$dir" 2>/dev/null; then
        return 0
    fi
    case "$OPTIONAL_DIR_WARNED" in
        *"|$dir|"*) ;;
        *)
            OPTIONAL_DIR_WARNED="$OPTIONAL_DIR_WARNED|$dir|"
            printf 'mcp-bootstrap: %s is not writable (%s); skipping\n' "$what" "$dir" >&2
            ;;
    esac
    return 1
}

# Run one optional client step. A failure in a client this session is not
# starting is reported, and the next step still runs.
optional_step() {
    local what="$1"
    shift
    "$@" || printf 'mcp-bootstrap: %s failed; continuing\n' "$what" >&2
    return 0
}

# Whether Claude Code already runs `name` with `command` (and `arg`, when
# given), read straight from its config (WI-927). `claude mcp get` answers the
# same question but starts node and health-checks the server, ~0.7 s a call,
# and this script asks it several times on every session launch. Only a "yes"
# is trusted: anything else (no jq, no file, a project-scope .mcp.json, a stale
# entry) falls through to the CLI path below, which is unchanged.
claude_runs() {
    local name="$1" command="$2" arg="${3:-}" config="${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json"
    command -v jq >/dev/null 2>&1 && [[ -f "$config" ]] || return 1
    jq -e --arg n "$name" --arg c "$command" --arg a "$arg" --arg cwd "$PWD" '
        [.mcpServers[$n]?, .projects[$cwd].mcpServers[$n]?]
        | map(select(. != null))
        | length > 0 and all(.command == $c
            and ($a == "" or ((.args // []) | index($a)) != null))' \
        "$config" >/dev/null 2>&1
}

# Whether `name` appears in no Claude Code config this session can see: user
# or local scope in Claude Code's config (`$CLAUDE_CONFIG_DIR/.claude.json`, else
# ~/.claude.json: a profile has its own), or the project's .mcp.json. Lets an
# unwanted read-only server be skipped without asking the CLI to look for it.
claude_lacks() {
    local name="$1" config="${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json"
    command -v jq >/dev/null 2>&1 && [[ -f "$config" ]] || return 1
    jq -e --arg n "$name" --arg cwd "$PWD" '
        (.mcpServers[$n]? == null) and (.projects[$cwd].mcpServers[$n]? == null)' \
        "$config" >/dev/null 2>&1 || return 1
    [[ ! -f "$PWD/.mcp.json" ]] || ! grep -qF "\"$name\"" "$PWD/.mcp.json"
}

install_vogt_bridge() {
    # Vogt is not on PyPI, so the image cannot install the bridge at build
    # time. The workspace checkout is the only source. When vogt goes public
    # this moves into the Dockerfile and this becomes a no-op fallback.
    command -v vogt-mcp-remote >/dev/null 2>&1 && return 0
    if [[ ! -f "$VOGT_SRC/pyproject.toml" ]]; then
        printf 'mcp-bootstrap: no vogt checkout at %s; Vogt bridge unavailable\n' \
            "$VOGT_SRC" >&2
        return 0
    fi
    if ! pip3 install --user --break-system-packages --no-cache-dir --quiet \
        -e "$VOGT_SRC"; then
        printf 'mcp-bootstrap: failed to install vogt-mcp-remote from %s\n' \
            "$VOGT_SRC" >&2
        return 0
    fi
    command -v vogt-mcp-remote >/dev/null 2>&1 || printf \
        'mcp-bootstrap: vogt-mcp-remote still not on PATH after install\n' >&2
}

install_vogt_codex() {
    command -v codex >/dev/null 2>&1 || return 0
    # Reconcile the URL rather than checking the key exists: a presence-only
    # check pins whatever URL was current when the client was first registered,
    # so a moved endpoint keeps failing to hand-shake and re-running changes
    # nothing.
    local registered
    if registered="$(codex mcp get vogt 2>/dev/null)"; then
        if grep -qF "$VOGT_ENDPOINT" <<<"$registered"; then
            return 0
        fi
        codex mcp remove vogt >/dev/null 2>&1 || return 0
    fi
    codex mcp add vogt --url "$VOGT_ENDPOINT" \
        --bearer-token-env-var VOGT_HTTP_TOKEN >/dev/null
}

install_vogt_claude() {
    command -v claude >/dev/null 2>&1 || return 0
    # Reconcile the COMMAND, not mere name-presence. A name-only guard pins
    # whatever launcher path was stored when the client was first registered, so
    # a renamed or relocated wrapper (e.g. an older `mydevenv2-*` path carried
    # into a new image) leaves a stale `command` that Claude fails to spawn
    # (`ENOENT`), and re-running never heals it. Mirror the codex branch:
    # replace the registration unless its command already is the current wrapper.
    claude_runs vogt "$VOGT_WRAPPER" && return 0
    if claude mcp get vogt >/dev/null 2>&1; then
        if claude mcp get vogt 2>/dev/null | grep -qF "$VOGT_WRAPPER"; then
            return 0
        fi
        # No --scope: remove wherever the stale entry lives.
        claude mcp remove vogt >/dev/null 2>&1 || return 0
    fi
    claude mcp add --scope user vogt -- "$VOGT_WRAPPER" >/dev/null
}

install_vogt_opencode() {
    command -v opencode >/dev/null 2>&1 || return 0
    local config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"
    # opencode keeps its registration under XDG_CONFIG_HOME but its database
    # under XDG_DATA_HOME (a Bun default of ~/.local/share). Create both when
    # this uid can, and skip this client when it cannot: the session may be
    # starting Codex, and opencode's own mkdir must not abort that launch.
    optional_dir "$config_dir" "opencode config directory" || return 0
    optional_dir "${XDG_DATA_HOME:-$HOME/.local/share}/opencode" \
        "opencode data directory" || return 0
    # Reconcile the COMMAND, not mere name-presence (same stale-launcher bug as
    # the claude branch). opencode has no `mcp remove`, but `mcp add` upserts,
    # so re-adding overwrites a stale command with the current wrapper. Skip only
    # when the current wrapper is already the registered command.
    if rg -qF "$VOGT_WRAPPER" \
        "$config_dir/opencode.json" \
        "$config_dir/opencode.jsonc" \
        "$PWD/opencode.json" \
        "$PWD/opencode.jsonc" 2>/dev/null; then
        return 0
    fi
    # No `--env VOGT_URL`: this registration is written once and reused by every
    # later session, so pinning a URL here freezes whichever deployment happened
    # to be current when a client was first registered — and it would *override*
    # the session's own `VOGT_URL`, the one value that knows where this session's
    # Vogt is. The wrapper reads it at spawn instead.
    opencode mcp add vogt \
        -- "$VOGT_WRAPPER" >/dev/null \
        || printf 'mcp-bootstrap: opencode registration of vogt failed\n' >&2
}

# Optional read-only MCP servers (docs/ENGINE.md §4). Each is registered only
# while this session holds its token, and unregistered when it does not, so a
# deployment opts in by adding the token to its agent-auth manifest and opts
# out by removing it. The registration names `vogt-readonly-mcp <server>` and
# nothing else: the token stays in the session's environment, read at spawn,
# and the read-only switches live in the wrapper where a session cannot edit
# them. Names end in `-ro` so a server an operator registered by hand under
# the plain name is never replaced or removed.
# Overridable only so the registration logic can be exercised outside the image.
readonly READONLY_WRAPPER="${VOGT_READONLY_MCP_WRAPPER:-/usr/local/bin/vogt-readonly-mcp}"
# name | wrapper argument | upstream binary | variables that enable it (all
# required) and that Codex must pass through to the server (Codex starts stdio
# servers with a minimal environment unless told which variables to forward),
# optional variables to forward, and a variable that may instead be declared
# `ondemand` in the agent-auth manifest. An ondemand variable is not exported
# at launch; the wrapper resolves it at spawn through the engine's secret
# broker (`vogt-agent-auth fetch`), so the registration must exist even when
# the variable is unset here.
readonly READONLY_SERVERS=(
    "github-ro|github|github-mcp-server|GITHUB_MCP_TOKEN|VOGT_GITHUB_MCP_TOOLSETS"
    "grafana-ro|grafana|mcp-grafana|GRAFANA_URL GRAFANA_SERVICE_ACCOUNT_TOKEN|"
    "forgejo-ro|gitea|gitea-mcp|GITEA_HOST GITEA_MCP_TOKEN|"
    "k8s-ro|k8s|kubernetes-mcp-server|K8S_AGENT_READONLY_KUBECONFIG|VOGT_ENGINE_BROKER_URL VOGT_ENGINE_URL VOGT_ENGINE_BROKER_TOKEN_FILE VOGT_SESSION_TOKEN_FILE VOGT_ENGINE_EXTRA_CA_FILE ENGINE_AGENT_AUTH_EXTRA_CA_FILE|K8S_AGENT_READONLY_KUBECONFIG"
)

readonly_wanted() {
    local required="$1" ondemand="$2" var
    local required_ok=1
    for var in $required; do
        [[ -n "${!var:-}" ]] && continue
        required_ok=0
        break
    done
    [[ "$required_ok" == 1 ]] && return 0
    [[ -n "$ondemand" && " ${AGENT_AUTH_ONDEMAND:-} " == *" $ondemand "* ]] && return 0
    return 1
}

# Cadastre tools that only read. Codex pre-approves exactly these, per tool;
# the write tools (add, update, annotate, accept, acknowledge, leave_contested
# and any later one) keep the normal approval prompt (WI-4288). A pinned list,
# because the bootstrap runs before any server is connected and cannot read the
# tool annotations; a new read tool needs a line here.
readonly CADASTRE_READ_TOOLS="${CADASTRE_READ_TOOLS:-lookup brief check context_for credential_for dns_chain drift observations manifest_backlog manifest_brief manifest_drift manifest_next manifest_repo manifest_why question secret_describe version}"
export CADASTRE_READ_TOOLS

# Write one read-only server table into Codex's config.toml (GitHub #914).
#
# Several sessions start at once, and each used to check then append (`>>`)
# with nothing held between the two, so the file grew a second copy of every
# `[mcp_servers.*]` table. Duplicate tables do not parse, and a file that does
# not parse then failed the "already registered" check, so every later start
# appended again.
#
# The whole read-modify-write is one flock on a lock next to the config. The
# new file is written beside the old one and renamed over it, so a reader never
# sees a partial write. A config that does not parse is left exactly as it is:
# appending to it cannot repair it and would only add another copy. A table
# this script already wrote (one whose command is the wrapper) is replaced, so
# a second start changes nothing; a table an operator wrote under the same
# name, running something else, is left where it is.
# The wrapper (fifth argument) defaults to the read-only one; an empty
# argument writes `args = []`.
_session_agent() {
    if [[ -n "${VOGT_SESSION_AGENT_BIN:-}" ]]; then
        printf '%s' "$VOGT_SESSION_AGENT_BIN"
        return 0
    fi
    local src="${BASH_SOURCE[0]}" dir cand
    if [[ "$src" == */* ]]; then
        dir="$(cd "${src%/*}" 2>/dev/null && pwd || true)"
        if [[ "$dir" == */engine/deploy ]]; then
            for cand in "${dir%/deploy}/target/debug/vogt-session-agent" \
                        "${dir%/deploy}/target/release/vogt-session-agent"; do
                if [[ -x "$cand" ]]; then
                    printf '%s' "$cand"
                    return 0
                fi
            done
        fi
    fi
    command -v vogt-session-agent 2>/dev/null
}

readonly_codex_write() {
    local config="$1" name="$2" arg="$3" vars="$4" wrapper="${5:-$READONLY_WRAPPER}" lockdir agent
    lockdir="$(dirname "$config")"
    optional_dir "$lockdir" "Codex config directory" || return 0
    agent="$(_session_agent)" || return 1
    (
        flock 9
        CODEX_CONFIG="$config" CODEX_SERVER="$name" CODEX_ARG="$arg" \
            CODEX_VARS="$vars" CODEX_WRAPPER="$wrapper" \
            "$agent" codex-config readonly-write
    ) 9>"$lockdir/.config.toml.lock"
}

# The app-server daemon (WI-1142) copies the invoking binary into
# $CODEX_HOME/packages and execs that copy, which then sits outside the pin.
# Written on its own path: a session with no read-only server still needs it,
# and an existing [features] table must gain the key rather than hide it.
codex_disable_daemon() {
    local config="$1" lockdir agent
    lockdir="$(dirname "$config")"
    optional_dir "$lockdir" "Codex config directory" || return 0
    agent="$(_session_agent)" || return 1
    (
        flock 9
        CODEX_CONFIG="$config" "$agent" codex-config disable-daemon
    ) 9>"$lockdir/.config.toml.lock"
}

# Codex compacts its own context at min(model_auto_compact_token_limit, 90% of
# the window) (WI-1575). Vogt owns that limit so a fresh pod does not run the
# model default: the top-level key (ENGINE_CODEX_AUTO_COMPACT_TOKENS, default
# 200000) and its scope "total" are written only when absent. An operator's
# value is never overridden, and a config that does not parse is left alone.
codex_auto_compact() {
    local config="$1" lockdir agent
    lockdir="$(dirname "$config")"
    optional_dir "$lockdir" "Codex config directory" || return 0
    agent="$(_session_agent)" || return 1
    (
        flock 9
        CODEX_CONFIG="$config" \
            CODEX_AUTO_COMPACT="${ENGINE_CODEX_AUTO_COMPACT_TOKENS:-200000}" \
            "$agent" codex-config auto-compact
    ) 9>"$lockdir/.config.toml.lock"
}

# Route Codex through the estate LiteLLM router (WI-1147). The estate fork
# (WI-1286) speaks the Chat Completions wire as well as Responses, and grok
# returns tool calls only over chat, so the router is used with
# wire_api = "chat". The session key is the env var named by env_key — never a
# token written into this file. theclawbay stays as a fallback profile and is
# not given a bearer here: a profile this script did not write is left as the
# operator has it, and one it did write carries no secret.
#
# The router's groups have no entry in Codex's bundled catalog, and the
# fallback metadata offers no apply_patch tool and does not turn code mode off.
# Alongside the provider this writes a catalog of the groups that answered a
# chat completion with the session key (WI-1592), apply_patch freeform and
# tool_mode omitted, and points model_catalog_json at it. Listed, in order:
# grok, code, small, reasoning, vision, the OpenRouter groups that answer
# (or-deepseek-flash, or-gemini-flash, or-glm-5-3 — not or-deepseek, which
# LiteLLM blocks), and the DLab models whose plan actually serves them.
# qwen3-coder, qwen3-8-27b and gpt-oss-120b are not listed: live probes
# (WI-1147, cmt_01M4YZWG8B7E9YE5Y8FNJ7H2GH) showed they fail inside LiteLLM
# (408 / hang). Re-adding them is WI-1631. Priority is the index in that
# order,
# because the fork sorts ascending and defaults to the first visible model,
# so grok stays the default. premium is hidden from the picker. Not listed,
# because a completion does not succeed: bedrock (no such model on the
# router), the DLab Gemini preview and Claude Haiku (plan / availability
# errors), and the DLab free gpt-6 aliases (auth error).
# absent or when it already names the file this writer owns; an operator's
# catalog is left alone. Top-level model and model_provider are set only when
# absent or when they already name this bundle (litellm, or theclawbay as the
# provider). An operator's other provider and model are left alone. A config
# that does not parse is left alone, same as the other writers above.
codex_litellm_provider() {
    local config="$1" lockdir agent
    lockdir="$(dirname "$config")"
    optional_dir "$lockdir" "Codex config directory" || return 0
    agent="$(_session_agent)" || return 1
    (
        flock 9
        CODEX_CONFIG="$config" "$agent" codex-config litellm-provider
    ) 9>"$lockdir/.config.toml.lock"
}

readonly_codex() {
    local name="$1" arg="$2" required="$3" optional="$4" config vars var
    command -v codex >/dev/null 2>&1 || return 0
    config="${CODEX_HOME:-$HOME/.codex}/config.toml"
    if [[ "$5" != "yes" ]]; then
        # Remove only what this script wrote: an entry running the wrapper.
        if codex mcp get "$name" 2>/dev/null | grep -qF "$READONLY_WRAPPER"; then
            codex mcp remove "$name" >/dev/null 2>&1 || true
        fi
        return 0
    fi
    vars=""
    for var in $required $optional; do
        vars+="${vars:+, }\"$var\""
    done
    readonly_codex_write "$config" "$name" "$arg" "$vars"
}

readonly_claude() {
    local name="$1" arg="$2"
    command -v claude >/dev/null 2>&1 || return 0
    if [[ "$3" != "yes" ]]; then
        claude_lacks "$name" && return 0
        if claude mcp get "$name" 2>/dev/null | grep -qF "$READONLY_WRAPPER"; then
            claude mcp remove --scope user "$name" >/dev/null 2>&1 || true
        fi
        return 0
    fi
    # Claude Code hands a stdio server the session's own environment, so the
    # registration needs no `-e`: an `-e TOKEN=...` would store the value.
    claude_runs "$name" "$READONLY_WRAPPER" "$arg" && return 0
    if claude mcp get "$name" 2>/dev/null | grep -qF "$READONLY_WRAPPER"; then
        return 0
    fi
    claude mcp remove --scope user "$name" >/dev/null 2>&1 || true
    claude mcp add --scope user "$name" -- "$READONLY_WRAPPER" "$arg" >/dev/null
}

readonly_opencode() {
    local name="$1" arg="$2" config_dir
    command -v opencode >/dev/null 2>&1 || return 0
    # opencode has no `mcp remove`, and its config is JSONC an operator edits
    # by hand, so an unwanted entry is left where it is: without its token
    # the wrapper refuses to start, so a stale entry is one failed server,
    # never a credential (WI-975).
    [[ "$3" == "yes" ]] || return 0
    config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"
    optional_dir "$config_dir" "opencode config directory" || return 0
    optional_dir "${XDG_DATA_HOME:-$HOME/.local/share}/opencode" \
        "opencode data directory" || return 0
    # opencode passes a local server the session's own environment, so the
    # registration carries no `--env`. `mcp add` upserts, so a present name
    # that does not yet run the wrapper is simply overwritten.
    if grep -qsF "\"$name\"" "$config_dir/opencode.json" "$config_dir/opencode.jsonc" \
        && grep -qsF "$READONLY_WRAPPER" "$config_dir/opencode.json" "$config_dir/opencode.jsonc"; then
        return 0
    fi
    opencode mcp add "$name" -- "$READONLY_WRAPPER" "$arg" >/dev/null
}

install_readonly_servers() {
    local entry name arg bin required optional ondemand wanted
    for entry in "${READONLY_SERVERS[@]}"; do
        IFS='|' read -r name arg bin required optional ondemand <<<"$entry"
        wanted=no
        if readonly_wanted "$required" "$ondemand"; then
            if [[ -x "$READONLY_WRAPPER" ]] && command -v "$bin" >/dev/null 2>&1; then
                wanted=yes
            else
                printf 'mcp-bootstrap: %s token present but %s or %s is not installed; not registered\n' \
                    "$name" "$READONLY_WRAPPER" "$bin" >&2
            fi
        fi
        readonly_codex "$name" "$arg" "$required" "$optional" "$wanted" \
            || printf 'mcp-bootstrap: codex registration of %s failed\n' "$name" >&2
        readonly_claude "$name" "$arg" "$wanted" \
            || printf 'mcp-bootstrap: claude registration of %s failed\n' "$name" >&2
        readonly_opencode "$name" "$arg" "$wanted" \
            || printf 'mcp-bootstrap: opencode registration of %s failed\n' "$name" >&2
    done
}

# The driven-session bundle (WI-1149). A Codex the engine starts is not an
# operator's interactive CLI, so the config it reads is shaped for that:
#
#   - project_doc_fallback_filenames = ["CLAUDE.md"], so a checkout that only
#     carries CLAUDE.md still has instructions. project_doc_mode = "all" and the
#     claude-compat provider are the fork's job (WI-1131, WI-1132), not this one.
#   - [tui] animations = false and terminal_title = ["agent-state"]: a driven
#     session's title is state the engine reads, and animation bytes are noise.
#   - [features] memories = true, beside the daemon_auto_start key the other
#     writer forces off.
#
# Skills are a symlink, not a config key. [skills] extra_roots is the fork's
# (WI-1133); until then ~/.agents/skills points at the workspace .claude/skills
# when that directory exists, and otherwise at ~/.claude/skills. An existing
# directory or symlink is left where it is.
#
# vogt and cadastre publish tool schemas larger than Codex's 5,000 byte default,
# so a table this script can see for either server gets
# tool_input_schema_max_bytes raised. A server an operator never registered is
# not invented here, and a table that already carries a larger cap is not
# lowered. A config that does not parse is left alone, like every writer above.
#
# The estate's trusted servers get default_tools_approval_mode = "approve"
# (WI-1634, operator-approved 2026-10-15). A driven Codex runs `-a on-request`,
# so every MCP call otherwise stops at a permission prompt only a person may
# answer, and an autonomous session cannot use the estate's tools at all. The
# fork's per-server key (codex-rs/config mcp_types.rs AppToolApproval, read by
# requires_mcp_tool_approval_for_mode in core mcp_tool_call.rs) skips the
# prompt for that server only; requirements.toml cannot carry it, its
# [mcp_servers] is an identity allowlist. The list mirrors what the Claude
# driven-session policy lets a Claude session call without a person: vogt and
# cadastre (the session's own scoped token decides what it may write) and the
# three read-only forge and Grafana wrappers. komodo is deliberately absent,
# because its deploy_stack and
# write_stack_file mutate running stacks, and so is every server not named
# here: those keep the person gate. A table an operator gave an explicit mode
# keeps it, and a server nobody registered is not created. The key lives in the
# session's own ~/.codex/config.toml, which the session can edit, so it is a
# convenience for autonomous work and not a security boundary; the engine's
# person gate (WI-1355) is the boundary.
# Nothing is written for a server with no [mcp_servers.<name>] table: run
# `codex mcp add` first (install_vogt_codex does).
readonly CODEX_SCHEMA_MAX_BYTES="${CODEX_SCHEMA_MAX_BYTES:-200000}"

codex_driven_session() {
    local config="$1" lockdir skills
    lockdir="$(dirname "$config")"
    optional_dir "$lockdir" "Codex config directory" || return 0
    skills="${CODEX_SKILLS_LINK:-$HOME/.agents/skills}"
    if [[ -d "$PWD/.claude/skills" ]]; then
        _codex_link_skills "$skills" "$PWD/.claude/skills"
    elif [[ -d "$HOME/.claude/skills" ]]; then
        _codex_link_skills "$skills" "$HOME/.claude/skills"
    fi
    local agent
    agent="$(_session_agent)" || return 1
    (
        flock 9
        CODEX_CONFIG="$config" CODEX_SCHEMA_MAX="$CODEX_SCHEMA_MAX_BYTES" \
            "$agent" codex-config driven-session
    ) 9>"$lockdir/.config.toml.lock"
}

# Point the skills link at target, but only when nothing is there yet. A
# directory or a symlink an operator already made is theirs.
_codex_link_skills() {
    local link="$1" target="$2"
    [[ -e "$link" || -L "$link" ]] && return 0
    optional_dir "$(dirname "$link")" "Codex skills directory" || return 0
    ln -s "$target" "$link" 2>/dev/null || true
}

# Cadastre (the estate inventory) is a remote HTTP MCP server, reached through
# `cadastre-mcp` (WI-4288). It used to be registered as HTTP with a header
# naming `${CADASTRE_HTTP_TOKEN}`, which connects only while that variable is
# exported, and a brokered session declares it `ondemand`, so a hand-started
# agent had no working cadastre. Now every client runs the wrapper, which
# resolves the token at spawn, so no registration stores a token or the URL.
# There is no built-in endpoint: a deployment opts in by setting
# CADASTRE_MCP_URL. The server is registered only while the session can also
# get the token (CADASTRE_HTTP_TOKEN or CADASTRE_HTTP_TOKEN_FILE in its
# environment, or CADASTRE_HTTP_TOKEN declared `ondemand` in the agent-auth
# manifest) and removed when it cannot.
# Overridable only so the registration logic can be exercised outside the image.
readonly CADASTRE_WRAPPER="${CADASTRE_MCP_WRAPPER:-/usr/local/bin/cadastre-mcp}"
# What Codex must forward to the wrapper: its own inputs, and the broker's.
readonly CADASTRE_CODEX_VARS='"CADASTRE_MCP_URL", "CADASTRE_HTTP_TOKEN", "CADASTRE_HTTP_TOKEN_FILE", "VOGT_ENGINE_BROKER_URL", "VOGT_ENGINE_URL", "VOGT_ENGINE_BROKER_TOKEN_FILE", "VOGT_SESSION_TOKEN_FILE", "VOGT_ENGINE_EXTRA_CA_FILE", "ENGINE_AGENT_AUTH_EXTRA_CA_FILE"'
# The reference the earlier HTTP registration stored; an entry carrying it is
# ours and is replaced or removed, one an operator wrote differently is not.
# Single quotes on purpose: the literal reference is what was stored.
# shellcheck disable=SC2016
readonly CADASTRE_OLD_HEADER='Bearer ${CADASTRE_HTTP_TOKEN}'

cadastre_wanted() {
    [[ -n "${CADASTRE_MCP_URL:-}" ]] || return 1
    [[ -n "${CADASTRE_HTTP_TOKEN:-}" || -n "${CADASTRE_HTTP_TOKEN_FILE:-}" ]] && return 0
    [[ " ${AGENT_AUTH_ONDEMAND:-} " == *" CADASTRE_HTTP_TOKEN "* ]]
}

# Whether ~/.claude.json holds an entry this script wrote: the wrapper, or the
# earlier HTTP registration (its token reference as the header).
cadastre_claude_ours() {
    local config="${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json"
    command -v jq >/dev/null 2>&1 && [[ -f "$config" ]] || return 1
    jq -e --arg w "$CADASTRE_WRAPPER" --arg h "$CADASTRE_OLD_HEADER" '
        .mcpServers.cadastre? as $s
        | $s != null and ($s.command? == $w or $s.headers.Authorization? == $h)' \
        "$config" >/dev/null 2>&1
}

install_cadastre() {
    local wanted=no config_dir
    cadastre_wanted && wanted=yes
    if command -v codex >/dev/null 2>&1; then
        if [[ "$wanted" == yes ]]; then
            readonly_codex_write "${CODEX_HOME:-$HOME/.codex}/config.toml" cadastre "" \
                "$CADASTRE_CODEX_VARS" "$CADASTRE_WRAPPER" \
                || printf 'mcp-bootstrap: codex registration of cadastre failed\n' >&2
        elif codex mcp get cadastre 2>/dev/null \
            | grep -qE "$CADASTRE_WRAPPER|CADASTRE_HTTP_TOKEN"; then
            codex mcp remove cadastre >/dev/null 2>&1 || true
        fi
    fi
    if command -v claude >/dev/null 2>&1; then
        if [[ "$wanted" == yes ]]; then
            if ! claude_runs cadastre "$CADASTRE_WRAPPER"; then
                # A stale entry (the HTTP form, another URL) is replaced.
                claude mcp remove --scope user cadastre >/dev/null 2>&1 || true
                claude mcp add --scope user cadastre -- "$CADASTRE_WRAPPER" >/dev/null \
                    || printf 'mcp-bootstrap: claude registration of cadastre failed\n' >&2
            fi
        elif ! claude_lacks cadastre && cadastre_claude_ours; then
            claude mcp remove --scope user cadastre >/dev/null 2>&1 || true
        fi
    fi
    # opencode has no `mcp remove` (see readonly_opencode): an unwanted entry
    # stays, and without a URL or token the wrapper refuses to start.
    if command -v opencode >/dev/null 2>&1 && [[ "$wanted" == yes ]]; then
        config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"
        optional_dir "$config_dir" "opencode config directory" || return 0
        optional_dir "${XDG_DATA_HOME:-$HOME/.local/share}/opencode" \
            "opencode data directory" || return 0
        if grep -qsF "\"cadastre\"" "$config_dir/opencode.json" "$config_dir/opencode.jsonc" \
            && grep -qsF "$CADASTRE_WRAPPER" "$config_dir/opencode.json" "$config_dir/opencode.jsonc"; then
            return 0
        fi
        opencode mcp add cadastre -- "$CADASTRE_WRAPPER" >/dev/null \
            || printf 'mcp-bootstrap: opencode registration of cadastre failed\n' >&2
    fi
    return 0
}

# A second, remote Vogt (WI-4289): a dev session reaches prod as `vogt-prod`,
# with a token scoped for that. Registered only while VOGT_PROD_MCP_URL is set
# and the session can get the token — VOGT_PROD_TOKEN or VOGT_PROD_TOKEN_FILE
# in its environment, or VOGT_PROD_TOKEN declared `ondemand` in the agent-auth
# manifest (AGENT_AUTH_ONDEMAND), which is the shipped shape — and removed when
# it cannot. Every client runs `vogt-prod-mcp`, which resolves the token at
# spawn, so no registration stores a token or the URL; an `ondemand` token is
# never in the environment at launch, so a header naming a variable (as for
# cadastre) would never connect.
# Overridable only so the registration logic can be exercised outside the image.
readonly VOGT_PROD_WRAPPER="${VOGT_PROD_MCP_WRAPPER:-/usr/local/bin/vogt-prod-mcp}"
# What Codex must forward to the wrapper: its own inputs, and the broker's.
readonly VOGT_PROD_CODEX_VARS='"VOGT_PROD_MCP_URL", "VOGT_PROD_TOKEN", "VOGT_PROD_TOKEN_FILE", "VOGT_ENGINE_BROKER_URL", "VOGT_ENGINE_URL", "VOGT_ENGINE_BROKER_TOKEN_FILE", "VOGT_SESSION_TOKEN_FILE", "VOGT_ENGINE_EXTRA_CA_FILE", "ENGINE_AGENT_AUTH_EXTRA_CA_FILE"'

vogt_prod_wanted() {
    [[ -n "${VOGT_PROD_MCP_URL:-}" ]] || return 1
    [[ -n "${VOGT_PROD_TOKEN:-}" || -n "${VOGT_PROD_TOKEN_FILE:-}" ]] && return 0
    [[ " ${AGENT_AUTH_ONDEMAND:-} " == *" VOGT_PROD_TOKEN "* ]]
}

install_vogt_prod() {
    local wanted=no config_dir
    vogt_prod_wanted && wanted=yes
    if command -v codex >/dev/null 2>&1; then
        if [[ "$wanted" == yes ]]; then
            readonly_codex_write "${CODEX_HOME:-$HOME/.codex}/config.toml" vogt-prod "" \
                "$VOGT_PROD_CODEX_VARS" "$VOGT_PROD_WRAPPER" \
                || printf 'mcp-bootstrap: codex registration of vogt-prod failed\n' >&2
        elif codex mcp get vogt-prod 2>/dev/null | grep -qF "$VOGT_PROD_WRAPPER"; then
            codex mcp remove vogt-prod >/dev/null 2>&1 || true
        fi
    fi
    if command -v claude >/dev/null 2>&1; then
        if [[ "$wanted" == yes ]]; then
            if ! claude_runs vogt-prod "$VOGT_PROD_WRAPPER"; then
                claude mcp remove --scope user vogt-prod >/dev/null 2>&1 || true
                claude mcp add --scope user vogt-prod -- "$VOGT_PROD_WRAPPER" >/dev/null \
                    || printf 'mcp-bootstrap: claude registration of vogt-prod failed\n' >&2
            fi
        elif ! claude_lacks vogt-prod \
            && claude mcp get vogt-prod 2>/dev/null | grep -qF "$VOGT_PROD_WRAPPER"; then
            claude mcp remove --scope user vogt-prod >/dev/null 2>&1 || true
        fi
    fi
    # opencode has no `mcp remove` (see readonly_opencode): an unwanted entry
    # stays, and without a URL or token the wrapper refuses to start.
    if command -v opencode >/dev/null 2>&1 && [[ "$wanted" == yes ]]; then
        config_dir="${XDG_CONFIG_HOME:-$HOME/.config}/opencode"
        optional_dir "$config_dir" "opencode config directory" || return 0
        optional_dir "${XDG_DATA_HOME:-$HOME/.local/share}/opencode" \
            "opencode data directory" || return 0
        if grep -qsF "\"vogt-prod\"" "$config_dir/opencode.json" "$config_dir/opencode.jsonc" \
            && grep -qsF "$VOGT_PROD_WRAPPER" "$config_dir/opencode.json" "$config_dir/opencode.jsonc"; then
            return 0
        fi
        opencode mcp add vogt-prod -- "$VOGT_PROD_WRAPPER" >/dev/null \
            || printf 'mcp-bootstrap: opencode registration of vogt-prod failed\n' >&2
    fi
    return 0
}

# crw, the estate's web scrape and search service (WI-2742): one streamable
# HTTP server at the Node B tailnet address (ops personal/crw). It needs no
# token, so the registration is a URL only. VOGT_CRW_MCP_URL moves it, and an
# empty value removes an entry this script wrote. Each CLI is asked only when
# the stored URL differs, so a session launch costs one jq or helper read.
# WI-2745: the URL this script last wrote is kept in a marker file beside each
# CLI's config; an entry with any other URL (one added by hand) is left alone.
# An unmarked entry at the default URL counts as ours (written before markers).
CRW_DEFAULT_URL="http://100.92.54.45:18190/mcp"
CRW_MCP_URL="${VOGT_CRW_MCP_URL-$CRW_DEFAULT_URL}"

# crw_action CURRENT MARKER: CURRENT is the crw URL now in the CLI's
# config ("" if none). Prints "add", "replace", "remove" or nothing.
crw_action() {
    local current="$1" marker="$2" url="$CRW_MCP_URL" owned=""
    if [[ -n "$current" ]]; then
        if [[ -f "$marker" ]]; then
            [[ "$(cat "$marker")" == "$current" ]] && owned=1
        elif [[ "$current" == "$CRW_DEFAULT_URL" ]]; then
            owned=1
        fi
    fi
    if [[ -z "$url" ]]; then
        [[ -n "$owned" ]] && echo remove
    elif [[ -z "$current" ]]; then
        echo add
    elif [[ "$current" != "$url" ]]; then
        if [[ -n "$owned" ]]; then
            echo replace
        else
            printf 'mcp-bootstrap: crw entry at %s was not written by Vogt; left alone\n' "$current" >&2
        fi
    fi
    return 0
}

install_crw_server() {
    local url="$CRW_MCP_URL" config marker current action
    if command -v claude >/dev/null 2>&1 && command -v jq >/dev/null 2>&1; then
        config="${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json"
        marker="${CLAUDE_CONFIG_DIR:-$HOME}/.vogt-crw-url"
        current="$(jq -r '.mcpServers.crw.url // empty' "$config" 2>/dev/null || true)"
        action="$(crw_action "$current" "$marker")"
        [[ "$action" == remove || "$action" == replace ]] \
            && claude mcp remove --scope user crw >/dev/null 2>&1
        [[ "$action" == remove ]] && rm -f "$marker"
        if [[ "$action" == add || "$action" == replace ]]; then
            if claude mcp add --scope user --transport http crw "$url" >/dev/null; then
                printf '%s' "$url" >"$marker"
            else
                printf 'mcp-bootstrap: claude registration of crw failed\n' >&2
            fi
        fi
    fi
    local agent
    if command -v codex >/dev/null 2>&1 && agent="$(_session_agent)" && [[ -n "$agent" ]]; then
        config="${CODEX_HOME:-$HOME/.codex}/config.toml"
        marker="${CODEX_HOME:-$HOME/.codex}/vogt-crw-url"
        # Read [mcp_servers.crw].url itself, not a url line anywhere.
        current="$("$agent" codex-config read-crw-url "$config" 2>/dev/null || true)"
        action="$(crw_action "$current" "$marker")"
        [[ "$action" == remove || "$action" == replace ]] \
            && codex mcp remove crw >/dev/null 2>&1
        [[ "$action" == remove ]] && rm -f "$marker"
        if [[ "$action" == add || "$action" == replace ]]; then
            if codex mcp add crw --url "$url" >/dev/null; then
                printf '%s' "$url" >"$marker"
            else
                printf 'mcp-bootstrap: codex registration of crw failed\n' >&2
            fi
        fi
    fi
    # opencode (WI-5563): `opencode mcp add crw --url` upserts a remote entry
    # into opencode.json ({"mcp": {"crw": {"type": "remote", "url": ...}}}).
    # opencode has no `mcp remove`, so an owned entry is dropped with jq. Only
    # the plain opencode.json is read or edited: JSONC is an operator's file.
    if command -v opencode >/dev/null 2>&1 && command -v jq >/dev/null 2>&1; then
        local oc_dir="${XDG_CONFIG_HOME:-$HOME/.config}/opencode" tmp
        if optional_dir "$oc_dir" "opencode config directory" \
            && optional_dir "${XDG_DATA_HOME:-$HOME/.local/share}/opencode" \
                "opencode data directory"; then
            config="$oc_dir/opencode.json"
            marker="$oc_dir/.vogt-crw-url"
            current="$(jq -r '.mcp.crw.url // empty' "$config" 2>/dev/null || true)"
            action="$(crw_action "$current" "$marker")"
            if [[ "$action" == remove ]]; then
                tmp="$(mktemp "$oc_dir/.opencode.json.XXXXXX")" || return 0
                if jq 'del(.mcp.crw)' "$config" >"$tmp" 2>/dev/null; then
                    mv -f "$tmp" "$config"
                    rm -f "$marker"
                else
                    rm -f "$tmp"
                    printf 'mcp-bootstrap: opencode removal of crw failed\n' >&2
                fi
            elif [[ "$action" == add || "$action" == replace ]]; then
                if opencode mcp add crw --url "$url" >/dev/null; then
                    printf '%s' "$url" >"$marker"
                else
                    printf 'mcp-bootstrap: opencode registration of crw failed\n' >&2
                fi
            fi
        fi
    fi
    # agy (WI-5563): written straight into ~/.gemini/config/mcp_config.json
    # as .mcpServers.crw.serverUrl, keeping every other entry (see install_agy).
    if command -v agy >/dev/null 2>&1 && command -v jq >/dev/null 2>&1; then
        local agy_dir="$HOME/.gemini/config" tmp2 source=/dev/null
        if optional_dir "$agy_dir" "agy config directory"; then
            config="$agy_dir/mcp_config.json"
            marker="$agy_dir/.vogt-crw-url"
            if [[ -s "$config" ]] && ! jq -e 'type == "object"' "$config" >/dev/null 2>&1; then
                printf 'mcp-bootstrap: %s is not a JSON object; crw left alone\n' "$config" >&2
                return 0
            fi
            [[ -s "$config" ]] && source="$config"
            current="$(jq -r '.mcpServers.crw.serverUrl // empty' "$config" 2>/dev/null || true)"
            action="$(crw_action "$current" "$marker")"
            if [[ -n "$action" ]]; then
                tmp2="$(mktemp "$agy_dir/.mcp_config.json.XXXXXX")" || return 0
                chmod 600 "$tmp2"
                if jq -n --arg url "$url" --arg action "$action" '
                        (try input catch {}) as $c
                        | $c
                        | .mcpServers = (($c.mcpServers // {})
                            | if $action == "remove" then del(.crw)
                              else .crw = {serverUrl: $url} end)' \
                        "$source" >"$tmp2" 2>/dev/null; then
                    mv -f "$tmp2" "$config"
                    if [[ "$action" == remove ]]; then
                        rm -f "$marker"
                    else
                        printf '%s' "$url" >"$marker"
                    fi
                else
                    rm -f "$tmp2"
                    printf 'mcp-bootstrap: agy registration of crw failed\n' >&2
                fi
            fi
        fi
    fi
    return 0
}

# Antigravity (`agy`, WI-4967). `agy mcp add` exists but is untested here, so
# this writes agy's own config file, ~/.gemini/config/mcp_config.json
# ({"mcpServers": {name: {command, args}}}), keeping every entry it did not
# write. Like the other clients it registers the wrappers, never a token: the
# wrappers read the session's token (`VOGT_HTTP_TOKEN`, `CADASTRE_HTTP_TOKEN`,
# or the file/broker behind it) from the environment at spawn, so a session's
# registration holds no credential and survives a token rotation. `cadastre` is
# registered only while the session can get its token, and dropped again when
# it cannot, only if the entry is ours (its command is the wrapper).
install_agy() {
    command -v agy >/dev/null 2>&1 || return 0
    command -v jq >/dev/null 2>&1 || {
        printf 'mcp-bootstrap: no jq; skipping the agy registration\n' >&2
        return 0
    }
    local dir="$HOME/.gemini/config" file tmp wanted=false source=/dev/null
    file="$dir/mcp_config.json"
    optional_dir "$dir" "agy config directory" || return 0
    cadastre_wanted && wanted=true
    if [[ -s "$file" ]]; then
        if ! jq -e 'type == "object"' "$file" >/dev/null 2>&1; then
            printf 'mcp-bootstrap: %s is not a JSON object; leaving it alone\n' "$file" >&2
            return 0
        fi
        source="$file"
    fi
    tmp="$(mktemp "$dir/.mcp_config.json.XXXXXX")" || return 0
    chmod 600 "$tmp"
    if ! jq -n --arg vogt "$VOGT_WRAPPER" --arg cadastre "$CADASTRE_WRAPPER" \
            --argjson wanted "$wanted" '
            (try input catch {}) as $c
            | $c
            | .mcpServers = (
                ($c.mcpServers // {})
                | .vogt = {command: $vogt, args: []}
                | if $wanted then .cadastre = {command: $cadastre, args: []}
                  elif (.cadastre.command? == $cadastre) then del(.cadastre)
                  else . end)' \
            "$source" >"$tmp" 2>/dev/null; then
        rm -f "$tmp"
        printf 'mcp-bootstrap: could not write the agy MCP config\n' >&2
        return 0
    fi
    if [[ -f "$file" ]] && cmp -s "$tmp" "$file"; then
        rm -f "$tmp"
    else
        mv -f "$tmp" "$file"
    fi
}

# Vogt registrations are best-effort: a failure here must not cost an agent its
# git/gh credentials.
optional_step "Vogt bridge" install_vogt_bridge
optional_step "Codex Vogt registration" install_vogt_codex
optional_step "Claude Vogt registration" install_vogt_claude
optional_step "opencode Vogt registration" install_vogt_opencode
optional_step "cadastre registration" install_cadastre
optional_step "agy registration" install_agy
optional_step "vogt-prod registration" install_vogt_prod
if command -v codex >/dev/null 2>&1; then
    codex_disable_daemon "${CODEX_HOME:-$HOME/.codex}/config.toml" \
        || printf 'mcp-bootstrap: could not disable the Codex app-server daemon\n' >&2
    codex_auto_compact "${CODEX_HOME:-$HOME/.codex}/config.toml" \
        || printf 'mcp-bootstrap: could not write the Codex auto-compact limit\n' >&2
    codex_litellm_provider "${CODEX_HOME:-$HOME/.codex}/config.toml" \
        || printf 'mcp-bootstrap: could not write the Codex LiteLLM provider\n' >&2
    codex_driven_session "${CODEX_HOME:-$HOME/.codex}/config.toml" \
        || printf 'mcp-bootstrap: could not write the Codex driven-session bundle\n' >&2
fi
install_readonly_servers
optional_step "crw registration" install_crw_server

# stderr, like every other message in this script, because of who calls it.
#
# `vogt-agent-auth run` invokes this bootstrap on every launch, and one of
# the things it launches is a stdio MCP server — `vogt-mcp`. For a
# stdio MCP server, stdout *is* the transport, so a line here is not a banner:
# it is the first frame of the protocol, and it does not parse. `tests/test_bridge.py`
# already forbids this of the bridge — "a diagnostic on stdout corrupts framing
# and looks like a client bug" — and the bridge obeys it. The launcher above it
# did not, so the rule held in the one place that was tested and broke in the
# layer that wraps it.
#
# Everything an operator wants to see is still shown: an interactive shell
# prints stderr too. The only reader that notices the difference is the one
# that must.
printf "mcp-bootstrap: Vogt MCP client registrations written; endpoint was not probed — run \`vogt-agent-auth check\` for that\\n" >&2
