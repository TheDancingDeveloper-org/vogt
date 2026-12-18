#!/usr/bin/env bash
# vogt-claude-session-hook: Claude Code's SessionStart / SessionEnd hook, which
# tells the engine which conversation runs in the session it is in (WI-962).
#
#   vogt-claude-session-hook start   # SessionStart: link the conversation
#   vogt-claude-session-hook end     # SessionEnd: unlink it again
#   vogt-claude-session-hook install [settings.json]
#                                    # add both hooks to Claude Code's user
#                                    # settings, once (the entrypoint runs it)
#
# Claude Code passes the hook a JSON object on stdin whose `session_id` is the
# conversation id. The engine pins the id itself for a `claude` it launches,
# but not for one a person types into a plain shell. Before this hook, such a
# session was a shell to the engine: nothing could hibernate or resume it, a
# restart dropped its record, and History showed only `bash`. The hook covers
# that case, plus `/clear` (a new id) and `--resume` (the id resumed).
#
# The entrypoint installs this hook into the pod user's Claude Code settings,
# so it runs for every `claude` in the pod. It does nothing outside an engine
# session, for a `claude` whose stdin is not a terminal (a `claude -p` an
# agent runs from a tool call, which is not the session's own conversation),
# and when there is no credential to report with. It prints nothing: a
# SessionStart hook's output becomes context for the model. It never fails
# the CLI.
#
# Credential: the session's own broker token (`VOGT_ENGINE_BROKER_TOKEN`),
# which names the session by itself, when the deployment brokers secrets;
# otherwise `VOGT_HTTP_TOKEN` against the engine's session route.
set -u

event="${1:-start}"

# Add the two hooks to Claude Code's user settings, keeping everything else in
# the file and adding nothing twice. A file that is not a JSON object is left
# exactly as it was.
if [[ "$event" == "install" ]]; then
    settings="${2:-${CLAUDE_CONFIG_DIR:-$HOME/.claude}/settings.json}"
    self="$(readlink -f "$0")"
    command -v jq >/dev/null 2>&1 || exit 0
    if [[ -f "$settings" ]]; then
        existing="$(cat "$settings")" || exit 0
    else
        existing="{}"
    fi
    updated="$(printf '%s' "$existing" | jq -e --arg hook "$self" '
        if type != "object" or (has("hooks") and (.hooks | type) != "object") then
            halt_error(0)
        else
            .hooks = (.hooks // {})
            | reduce ([["SessionStart", "start"], ["SessionEnd", "end"]][]) as [$ev, $arg] (
                {doc: ., changed: false};
                (.doc.hooks[$ev] | if type == "array" then . else [] end) as $groups
                | (any(
                    $groups[]?;
                    type == "object" and any(
                        (.hooks | if type == "array" then . else [] end)[]?;
                        type == "object" and ((.command // "" | tostring | split(" ")[0]) == $hook)
                    )
                )) as $present
                | if $present then .
                  else
                    .doc.hooks[$ev] = ($groups + [{hooks: [{type: "command", command: ($hook + " " + $arg)}]}])
                    | .changed = true
                  end
              )
            | if .changed then .doc else halt_error(0) end
        end
    ' 2>/dev/null)" || exit 0
    [[ -n "$updated" ]] || exit 0
    dir="$(dirname "$(readlink -m "$settings" 2>/dev/null || printf '%s' "$settings")")"
    mkdir -p "$dir" || exit 1
    tmp="$(mktemp "$dir/.settings.json.XXXXXX")" || exit 1
    if ! printf '%s\n' "$updated" >"$tmp"; then
        rm -f "$tmp"
        exit 1
    fi
    if [[ -e "$settings" ]]; then
        chmod --reference="$settings" "$tmp" || { rm -f "$tmp"; exit 1; }
    fi
    mv -f "$tmp" "$settings"
    exit $?
fi

[[ -n "${VOGT_ENGINE_SESSION_ID:-}" ]] || exit 0
command -v curl >/dev/null 2>&1 || exit 0

input="$(head -c 65536)"
id="$(printf '%s' "$input" \
    | sed -n 's/.*"session_id"[[:space:]]*:[[:space:]]*"\([A-Za-z0-9._-]*\)".*/\1/p' \
    | head -n 1)"
[[ -n "$id" ]] || exit 0

# The nearest `claude` above this hook, and whether a person is at it: its
# stdin is a terminal. No `claude` found (a renamed binary, a wrapper) counts
# as interactive; the engine still validates what is reported.
interactive_cli() {
    local pid="$PPID" depth=0 comm stat
    while (( depth < 6 )) && [[ "$pid" =~ ^[0-9]+$ ]] && (( pid > 1 )); do
        comm="$(cat "/proc/$pid/comm" 2>/dev/null)" || return 0
        if [[ "$comm" == claude* ]]; then
            [[ "$(readlink "/proc/$pid/fd/0" 2>/dev/null)" == /dev/pts/* ]]
            return
        fi
        stat="$(cat "/proc/$pid/stat" 2>/dev/null)" || return 0
        # Field 4 (ppid), after the parenthesised command name, which may
        # itself hold spaces or parentheses.
        pid="$(printf '%s' "${stat##*) }" | cut -d ' ' -f 2)"
        depth=$((depth + 1))
    done
    return 0
}
interactive_cli || exit 0

ended=false
[[ "$event" == "end" ]] && ended=true
body="$(printf '{"agent":"claude","id":"%s","ended":%s}' "$id" "$ended")"

if [[ -n "${VOGT_ENGINE_BROKER_TOKEN:-}" && -n "${VOGT_ENGINE_BROKER_URL:-}" ]]; then
    token="$VOGT_ENGINE_BROKER_TOKEN"
    url="${VOGT_ENGINE_BROKER_URL%/}/api/agent-auth/conversation"
elif [[ -n "${VOGT_HTTP_TOKEN:-}" && -n "${VOGT_ENGINE_URL:-}" ]]; then
    token="$VOGT_HTTP_TOKEN"
    url="${VOGT_ENGINE_URL%/}/api/sessions/${VOGT_ENGINE_SESSION_ID}/conversation"
else
    exit 0
fi

# The token goes in a header read from a file descriptor, never in argv,
# where every process in the pod could read it.
curl -sS --max-time 3 -o /dev/null -X POST \
    -H @<(printf 'Authorization: Bearer %s\n' "$token") \
    -H 'Content-Type: application/json' --data-binary @- \
    "$url" <<<"$body" >/dev/null 2>&1 || true
exit 0
