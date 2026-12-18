#!/usr/bin/env bash
# vogt-policy-hook: a PreToolUse hook that asks the engine whether the shell
# command an agent is about to run breaks the project's policy (WI-1243).
#
#   vogt-policy-hook                 # the hook: read the payload on stdin
#   vogt-policy-hook codex           # the same check for a Codex managed hook:
#                                    # translate Codex's tool_input, then ask
#   vogt-policy-hook agy             # the same check for Antigravity's PreToolUse
#                                    # hook: camelCase stdin, a decision on stdout
#   vogt-policy-hook install-policy-agy [hooks.json]
#                                    # add the agy adapter to Antigravity's
#                                    # ~/.gemini/config/hooks.json, once
#   vogt-policy-hook install-policy [settings.json]
#                                    # add the hook to Claude Code's user
#                                    # settings, once (the entrypoint runs it)
#
# The hook only ever asks about commands that contain a word the policy can
# act on (`git`, `gh`, `rm` and the other deleting programs, the shells,
# `eval`, `xargs`), the environment programs the environment guard reads
# (`env`, `printenv`, `set`, `export`, `readonly`, `declare`, `typeset`,
# `local`, `ps`), `environ`, any `/proc` path, `vars(os)`, or a
# credential-named expansion, read from the decoded command. A command
# without one is allowed without a request, so a policy check rarely slows an
# ordinary tool call. With no broker credential to ask with it also allows,
# because there is no session policy to enforce.
#
# A denial prints the engine's reason on stderr and exits 2, which Claude Code
# treats as "do not run the tool". The engine being
# unreachable, answering anything but 2xx, or answering a body whose decision
# is not exactly "allow" fails closed: a check that cannot be read is a
# refusal, not a pass. The one exception is a command forwarded only for an
# ambiguous environment word whose every use an offline allowlist recognises
# as harmless (`set -euo pipefail`, `export FOO=bar`, `env FOO=bar cmd`); a
# real dump, a `/proc` read, a credential expansion, and any
# git/gh/destructive command stay refused.
#
# Credential: the session's own broker token (`VOGT_ENGINE_BROKER_TOKEN`),
# which names the session by itself; a pod session, which has none, presents
# its stream credential from `VOGT_SESSION_TOKEN_FILE`. It goes in a header read from a file
# descriptor, never in argv, where every process in the pod could read it.
set -u

event="${1:-check}"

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

_atomic_jq_write() {
    local target="$1" prefix="$2" mode="$3" content="$4" dir tmp
    dir="$(dirname "$(readlink -m "$target" 2>/dev/null || printf '%s' "$target")")"
    mkdir -p "$dir"
    tmp="$(mktemp "$dir/${prefix}XXXXXX")"
    if ! printf '%s\n' "$content" >"$tmp"; then
        rm -f "$tmp"
        return 1
    fi
    if [[ "$mode" == "preserve" && -e "$target" ]]; then
        chmod --reference="$target" "$tmp"
    elif [[ "$mode" != "preserve" ]]; then
        chmod "$mode" "$tmp"
    fi
    mv -f "$tmp" "$target"
}

# Add the hook to Claude Code's user settings, keeping everything else in the
# file and adding nothing twice. A settings file that is not a JSON object is
# left exactly as it was.
if [[ "$event" == "install-policy" ]]; then
    settings="${2:-${CLAUDE_CONFIG_DIR:-$HOME/.claude}/settings.json}"
    self="$(readlink -f "$0")"
    command -v jq >/dev/null 2>&1 || exit 0
    if [[ -f "$settings" ]]; then
        existing="$(cat "$settings")" || exit 0
    else
        existing="{}"
    fi
    updated="$(printf '%s' "$existing" | jq -e --arg hook "$self" '
        if type != "object" or ((has("hooks") and (.hooks | type) != "object")) then
            halt_error(0)
        else
            .hooks = (.hooks // {})
            | (.hooks.PreToolUse | if type == "array" then . else [] end) as $groups
            | (any(
                $groups[]?;
                type == "object" and any(
                    (.hooks | if type == "array" then . else [] end)[]?;
                    type == "object" and ((.command // "" | tostring | split(" ")[0]) == $hook)
                )
            )) as $present
            | if $present then
                halt_error(0)
              else
                .hooks.PreToolUse = ($groups + [{matcher: "Bash", hooks: [{type: "command", command: $hook}]}])
              end
        end
    ' 2>/dev/null)" || exit 0
    [[ -n "$updated" ]] || exit 0
    _atomic_jq_write "$settings" ".settings.json." preserve "$updated"
    exit $?
fi

# Add the agy adapter to Antigravity's hooks file (~/.gemini/config/hooks.json),
# once, keeping every other entry. The file maps a hook-set name to its events:
# {"vogt-policy": {"PreToolUse": [{"matcher": "*", "hooks": [{"type":
# "command", "command": "<this script> agy"}]}]}}. The matcher is `*` because
# the adapter itself decides which tool calls are shell commands. A file that
# is not a JSON object is left exactly as it was.
if [[ "$event" == "install-policy-agy" ]]; then
    hooks_file="${2:-$HOME/.gemini/config/hooks.json}"
    self="$(readlink -f "$0")"
    command -v jq >/dev/null 2>&1 || exit 0
    if [[ -f "$hooks_file" ]]; then
        existing="$(cat "$hooks_file")" || exit 0
    else
        existing="{}"
    fi
    updated="$(printf '%s' "$existing" | jq -e --arg cmd "$self agy" '
        if type != "object" then
            halt_error(0)
        else
            {PreToolUse: [{matcher: "*", hooks: [{type: "command", command: $cmd}]}]} as $entry
            | if .["vogt-policy"] == $entry then
                halt_error(0)
              else
                .["vogt-policy"] = $entry
              end
        end
    ' 2>/dev/null)" || exit 0
    [[ -n "$updated" ]] || exit 0
    _atomic_jq_write "$hooks_file" ".hooks.json." 0600 "$updated"
    exit $?
fi

# Antigravity (`agy`) PreToolUse adapter (WI-4967). agy sends camelCase JSON on
# stdin (`toolCall: {name, args}`, `cwd`, ...) and reads a decision from stdout
# (`{"decision": "allow|deny|ask|force_ask", "reason": ...}`), not an exit
# code. This translates the request into the engine's shape, runs the very same
# check below as a child (`vogt-policy-hook check`), and turns its exit status
# into the decision: 0 prints nothing (no opinion, so agy's normal permission
# flow still runs), anything else denies with the child's stderr as
# the reason. A payload this cannot read, or a shell tool call with no command
# it can find, is denied: a check that cannot be asked fails closed. A tool
# that is not a shell tool (file reads, edits) is allowed; the policy covers
# commands only, as for Claude Code's `Bash` matcher.
if [[ "$event" == "agy" ]]; then
    self="$(readlink -f "$0")"
    agy_input="$(head -c 1048576)"
    agy_deny() {
        jq -nc --arg reason "$1" '{decision: "deny", reason: $reason}' 2>/dev/null \
            || printf '{"decision":"deny","reason":"refused by project policy"}\n'
        exit 0
    }
    translated="$(printf '%s' "$agy_input" | jq -ce '
        if type != "object" then halt_error(2) end
        | .toolCall as $call
        | if ($call | type) != "object" then halt_error(2) end
        | ($call.name // "") as $name
        | if ($name | type) != "string" then halt_error(2) end
        | if (($name | ascii_downcase) | IN("run_command", "runcommand", "bash", "shell", "send_command_input") | not) then
            {tool_name: $name}
          else
            ($call.args // {}) as $args
            | if ($args | type) != "object" then halt_error(2) end
            | (first(
                ("CommandLine", "commandLine", "command_line", "command", "cmd", "Input", "input") as $k
                | select($args[$k] != null)
                | $args[$k]
              ) // null) as $raw_cmd
            | (if ($raw_cmd | type) == "array" then
                $raw_cmd | map(
                    if type == "string" then .
                    elif . == null then "None"
                    elif . == true then "True"
                    elif . == false then "False"
                    else tostring end
                ) | join("\n")
              else $raw_cmd end) as $cmd
            | if ($cmd | type) != "string" or ($cmd | test("\\S") | not) then halt_error(2) end
            | (first(
                ("Cwd", "cwd", "workdir") as $k
                | select(($args[$k] | type) == "string" and $args[$k] != "")
                | $args[$k]
              ) // "") as $raw_cwd
            | (.cwd // "") as $base
            | (if $raw_cwd == "" and ($base | type) == "string" then
                $base
              elif $raw_cwd != "" and ($raw_cwd | startswith("/") | not) and ($base | type) == "string" and ($base | startswith("/")) then
                (if $base == "/" then "" else ($base | sub("/+$"; "")) end) + "/" + $raw_cwd
              else
                $raw_cwd
              end) as $cwd
            | {tool_name: "Bash", tool_input: {command: $cmd}, cwd: $cwd}
          end
    ' 2>/dev/null)" \
        || agy_deny "vogt policy check unavailable; refusing a command the policy may cover"
    if ! printf '%s' "$translated" | jq -e 'has("tool_input") | not' >/dev/null 2>&1; then
        reason="$(printf '%s' "$translated" | "$self" check 2>&1 >/dev/null)" && agy_status=0 || agy_status=$?
        if [[ "$agy_status" != 0 ]]; then
            agy_deny "${reason:-refused by project policy}"
        fi
    fi
    # A pass prints no decision: an "allow" would approve the call and skip
    # agy's own permission prompt (the person gate), as for Claude Code.
    exit 0
fi

limit=65536
[[ "$event" == "codex" ]] && limit=1048576
input="$(head -c "$limit")"
raw="$input"

# Codex's managed hook sends Codex's tool_input shape, which is not the
# engine's `{"tool_name": "Bash", "tool_input": {"command": "..."}}`. Translate
# it here so both agents reach the same policy check. A payload this cannot
# read is a refusal, not a pass: a check that cannot be asked must fail closed,
# and it must fail closed before the git/gh shortcut can skip the translation.
if [[ "$event" == "codex" ]]; then
    input="$(printf '%s' "$input" | jq -ce '
        if type != "object" then halt_error(2) end
        | (.tool_name // "") as $tool
        | if ($tool | type) != "string" then halt_error(2) end
        | if ($tool | IN("Bash", "shell", "exec_command", "write_stdin") | not) then
            {tool_name: $tool}
          else
            (.tool_input // {}) as $ti
            | if ($ti | type) != "object" then halt_error(2) end
            | (if $ti.command != null then $ti.command
               elif $ti.cmd != null then $ti.cmd
               else ($ti.input // "") end) as $raw_cmd
            | (if ($raw_cmd | type) == "array" then
                $raw_cmd | map(
                    if type == "string" then .
                    elif . == null then "None"
                    elif . == true then "True"
                    elif . == false then "False"
                    else tostring end
                ) | join("\n")
              else $raw_cmd end) as $cmd
            | if ($cmd | type) != "string" then halt_error(2) end
            | (if ($ti.workdir | type) == "string" and $ti.workdir != "" then $ti.workdir
               elif (.cwd | type) == "string" and .cwd != "" then .cwd
               else "" end) as $raw_cwd
            | (.cwd // "") as $base
            | (if $raw_cwd != "" and ($raw_cwd | startswith("/") | not) and ($base | type) == "string" and ($base | startswith("/")) then
                (if $base == "/" then "" else ($base | sub("/+$"; "")) end) + "/" + $raw_cwd
              else
                $raw_cwd
              end) as $cwd
            | {tool_name: "Bash", tool_input: {command: $cmd}, cwd: $cwd}
          end
    ' 2>/dev/null)" || {
        echo "vogt policy check unavailable; refusing a command the policy may cover" >&2
        exit 2
    }
fi

# A command that names nothing the policy can refuse is allowed without
# asking. The test reads the *decoded* command, never the raw JSON: JSON
# escapes a newline as `\n`, so a raw-text match would miss the `git` in
# `ls\ngit checkout -- f` (WI-1326 review). Quotes and backslashes are
# dropped and case folded first, so `g""it` and `\git` still read as git.
# Line continuations (backslash-newline) are removed first, and the command
# is also read with its backslash escapes decoded, so `r\<newline>m` and
# `$'\x72m'` read as rm. The words are the ones the engine acts on: git and
# gh, `rm` and `unlink` (the discard guard judges a plain rm by its target),
# git's discarding verbs (for `$GIT checkout …`), and the shells, `eval`,
# `xargs`, `source` and `.` that can run any of them out of sight. The engine
# does not read `mv`, `shred` or `truncate`; they are asked about only
# because a variable or opaque text holding them is a possible discard. A
# program that is an expansion (`$R a.txt`, `${R}m`) is always asked: what it
# runs is not on the line. A payload that cannot be decoded is asked.
#
# The environment guard (WI-4046) adds the programs that print the
# environment (`env`, `printenv`, `set`, `export`, `readonly`, `declare`,
# `typeset`, `local`, `ps`), `environ` for a read of /proc/<pid>/environ, and
# — matched separately below — an expansion of a credential-named variable
# (`$VOGT_HTTP_TOKEN`), an indirect expansion (`${!name}`), and a one-liner
# naming `os.environ`, `process.env` or `%ENV`.
words='git|gh|rm|unlink|mv|shred|truncate|checkout|restore|reset|clean|stash|switch|bash|sh|zsh|dash|ksh|eval|xargs|source|env|printenv|set|export|readonly|declare|typeset|local|ps|environ'
# The words that are an environment concern only. An outage may allow a
# harmless use of one of these; a destructive word keeps the refusal.
env_words='env|printenv|set|export|readonly|declare|typeset|local|ps|environ'
destructive_words='git|gh|rm|unlink|mv|shred|truncate|checkout|restore|reset|clean|stash|switch|bash|sh|zsh|dash|ksh|eval|xargs|source'
envish='\$\{?!|\$\{?[a-z0-9_]*(token|secret|key|passw|credential|private)|os\.environ|process\.env|%env'
if agent="$(_session_agent)" && [[ -n "$agent" ]]; then
    decoded="$(printf '%s' "$input" | "$agent" policy-hook decode 2>/dev/null)" || decoded="git"
else
    decoded="git"
fi
printf '%s' "$decoded" | grep -Eq "(^|[^[:alnum:]_-])($words)([^[:alnum:]_-]|\$)" ||
    printf '%s' "$decoded" | grep -Eq "$envish" ||
    printf '%s' "$decoded" | grep -Fq '/proc' ||
    printf '%s' "$decoded" | grep -Eq 'vars[[:space:]]*\([[:space:]]*os[[:space:]]*\)' ||
    exit 0

# Whether the command was asked about only for an environment word (or an
# environment-looking expansion). A destructive word, or the "git" sentinel
# the decoded filter emits for a hidden program/brace/substitution, clears
# this: the outage allowlist below never covers those.
ask_env=0
if printf '%s' "$decoded" | grep -Eq "(^|[^[:alnum:]_-])($env_words)([^[:alnum:]_-]|\$)" ||
    printf '%s' "$decoded" | grep -Eq "$envish"; then
    ask_env=1
fi
if printf '%s' "$decoded" | grep -Eq "(^|[^[:alnum:]_-])($destructive_words)([^[:alnum:]_-]|\$)"; then
    ask_env=0
fi

url="${VOGT_ENGINE_BROKER_URL:-}"
token="${VOGT_ENGINE_BROKER_TOKEN:-}"
# A pod session has no broker token. Its stream credential, a 0600 file the
# entrypoint wrote, names the session to the same route (WI-3243).
if [[ -z "$token" && -z "$url" && -r "${VOGT_SESSION_TOKEN_FILE:-}" ]]; then
    token="$(head -c 4096 "$VOGT_SESSION_TOKEN_FILE" 2>/dev/null | tr -d '[:space:]')"
    url="${VOGT_ENGINE_URL:-}"
fi
if [[ -z "$url" || -z "$token" ]]; then
    exit 0
fi

body="$(mktemp)"
code="$(curl -sS --max-time 5 -o "$body" -w '%{http_code}' -X POST \
    -H @<(printf 'Authorization: Bearer %s\n' "$token") \
    -H 'Content-Type: application/json' --data-binary @- \
    "${url%/}/api/agent-auth/policy-check" <<<"$input" 2>/dev/null)" || code="000"
if [[ "$code" != 2* ]]; then
    # The engine cannot be asked. A command forwarded only because it names
    # one of the ambiguous environment words (`set -euo pipefail`,
    # `export FOO=bar && …`) is still allowed when an offline allowlist
    # recognises every such use as harmless. Everything else keeps the
    # existing fail-closed refusal: a real dump, another language reading the
    # environment, a credential expansion, or any git/gh/destructive call.
    if [[ "$ask_env" == 1 ]] && agent="$(_session_agent)" && [[ -n "$agent" ]] \
        && printf '%s' "$input" | "$agent" policy-hook offline-allow 2>/dev/null; then
        rm -f "$body"
        exit 0
    fi
    rm -f "$body"
    echo "vogt policy check unavailable; refusing a command the policy may cover" >&2
    exit 2
fi

# Exit 0 only on a decision that is exactly "allow". Anything else — a deny, a
# body that is not JSON, a decision of some other word, an empty body, or no
# jq to read it with — refuses. A 2xx alone is not a pass.
decision="$(jq -r 'if type == "object" and (.decision | type) == "string" then .decision else "" end' <"$body" 2>/dev/null || true)"
if [[ "$decision" == "allow" ]]; then
    rm -f "$body"
    exit 0
fi
if [[ "$decision" == "deny" ]]; then
    reason="$(jq -r 'if type == "object" and (.reason | type) == "string" and .reason != "" then .reason else "refused by project policy" end' <"$body" 2>/dev/null || echo "refused by project policy")"
else
    reason="vogt policy check unreadable; refusing a command the policy may cover"
fi
rm -f "$body"
printf '%s\n' "$reason" >&2
exit 2
