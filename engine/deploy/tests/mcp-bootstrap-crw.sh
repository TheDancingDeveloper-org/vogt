#!/usr/bin/env bash
# WI-5563: mcp-bootstrap registers crw for claude, codex, opencode and agy,
# idempotently, and removes only the entries it wrote. The agent CLIs are
# shims on a PATH that holds nothing else agent-shaped, so the run is offline.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
script="$root/mcp-bootstrap.sh"
testdir="$(mktemp -d)"
trap 'rm -rf "$testdir"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

bin="$testdir/bin"
mkdir -p "$bin"
for tool in bash sh env jq python3 flock cat cmp mkdir mktemp mv rm chmod \
    grep sed dirname basename tr head tail cut sort ls cp touch id stat date \
    readlink printf true false uname awk wc tee ln; do
    p="$(command -v "$tool" 2>/dev/null)" || continue
    [[ "$p" == /* ]] && ln -sf "$p" "$bin/$tool"
done
engine_dir="$(cd "$root/.." && pwd)"
if [[ -z "${VOGT_SESSION_AGENT_BIN:-}" ]] \
    && [[ ! -x "$engine_dir/target/debug/vogt-session-agent" ]] \
    && [[ ! -x "$engine_dir/target/release/vogt-session-agent" ]]; then
    (cd "$engine_dir" && cargo build --locked --quiet -p vogt-session-agent) \
        || fail "could not build vogt-session-agent"
fi

cat >"$bin/claude" <<'PY'
#!/usr/bin/env python3
import json, os, sys
a = sys.argv[1:]
open(os.environ["CALLS"], "a").write(json.dumps(["claude", *a]) + "\n")
p = os.path.join(os.environ["HOME"], ".claude.json")
d = json.load(open(p)) if os.path.exists(p) else {}
s = d.setdefault("mcpServers", {})
pos = [x for x in a[2:] if not x.startswith("-") and x not in ("user", "http")]
if a[:2] == ["mcp", "remove"]:
    s.pop(pos[0], None)
elif a[:2] == ["mcp", "add"] and "--transport" in a:
    s[pos[0]] = {"type": "http", "url": pos[1]}
elif a[:2] == ["mcp", "get"]:
    sys.exit(0 if a[2] in s else 1)
json.dump(d, open(p, "w"))
PY
cat >"$bin/codex" <<'PY'
#!/usr/bin/env python3
import json, os, sys, tomllib
a = sys.argv[1:]
open(os.environ["CALLS"], "a").write(json.dumps(["codex", *a]) + "\n")
d = os.path.join(os.environ["HOME"], ".codex"); os.makedirs(d, exist_ok=True)
p = os.path.join(d, "config.toml")
txt = open(p).read() if os.path.exists(p) else ""
if a[:3] == ["mcp", "add", "crw"]:
    txt += '\n[mcp_servers.crw]\nurl = "%s"\n' % a[4]
elif a[:3] == ["mcp", "remove", "crw"]:
    out, skip = [], False
    for line in txt.splitlines():
        if line.startswith("["):
            skip = line.strip() == "[mcp_servers.crw]"
        if not skip:
            out.append(line)
    txt = "\n".join(out) + "\n"
elif a[:2] == ["mcp", "get"]:
    try:
        servers = tomllib.loads(txt).get("mcp_servers", {})
    except Exception:
        servers = {}
    sys.exit(0 if a[2] in servers else 1)
open(p, "w").write(txt)
PY
cat >"$bin/opencode" <<'PY'
#!/usr/bin/env python3
import json, os, sys
a = sys.argv[1:]
open(os.environ["CALLS"], "a").write(json.dumps(["opencode", *a]) + "\n")
d = os.path.join(os.environ["HOME"], ".config", "opencode"); os.makedirs(d, exist_ok=True)
p = os.path.join(d, "opencode.json")
c = json.load(open(p)) if os.path.exists(p) else {}
if a[:2] == ["mcp", "add"]:
    m = c.setdefault("mcp", {})
    if "--url" in a:
        m[a[2]] = {"type": "remote", "url": a[a.index("--url") + 1]}
    elif "--" in a:
        m[a[2]] = {"type": "local", "command": a[a.index("--") + 1:]}
json.dump(c, open(p, "w"))
PY
printf '#!/bin/sh\nexit 0\n' >"$bin/agy"
chmod +x "$bin"/claude "$bin"/codex "$bin"/opencode "$bin"/agy

home="$testdir/home"
mkdir -p "$home"
calls="$testdir/calls"
run() {
    : >"$calls"
    env -i PATH="$bin" HOME="$home" CALLS="$calls" "$@" \
        bash "$script" >/dev/null 2>"$testdir/stderr" \
        || { cat "$testdir/stderr" >&2; fail "bootstrap exited non-zero"; }
}
urls() {
    jq -r '.mcpServers.crw.url // ""' "$home/.claude.json"
    python3 -c 'import sys,tomllib; print(tomllib.load(open(sys.argv[1],"rb")).get("mcp_servers",{}).get("crw",{}).get("url",""))' "$home/.codex/config.toml"
    jq -r '.mcp.crw.url // ""' "$home/.config/opencode/opencode.json"
    jq -r '.mcpServers.crw.serverUrl // ""' "$home/.gemini/config/mcp_config.json"
}
expect_all() {
    local got; got="$(urls | tr '\n' ' ')"
    [[ "$got" == "$1 $1 $1 $1 " ]] || fail "$2: crw urls were '$got', want '$1' x4"
}
crw_calls() { grep -c '"crw"' "$calls" || true; }

default="http://100.92.54.45:18190/mcp"
other="http://crw.example.test/mcp"

# 1. Fresh install registers crw in every client.
run
expect_all "$default" "fresh install"
# 2. A second run is a no-op: no crw CLI call.
run
[[ "$(crw_calls)" == 0 ]] || fail "second run called a CLI for crw: $(cat "$calls")"
expect_all "$default" "idempotent rerun"
# 3. A moved URL replaces our entries.
run VOGT_CRW_MCP_URL="$other"
expect_all "$other" "replace"
run VOGT_CRW_MCP_URL="$other"
[[ "$(crw_calls)" == 0 ]] || fail "replace rerun called a CLI for crw"
# 4. An empty URL removes our entries and markers; a rerun stays a no-op.
run VOGT_CRW_MCP_URL=
expect_all "" "remove"
for m in "$home/.vogt-crw-url" "$home/.codex/vogt-crw-url" \
    "$home/.config/opencode/.vogt-crw-url" "$home/.gemini/config/.vogt-crw-url"; do
    [[ ! -e "$m" ]] || fail "marker $m survived removal"
done
jq -e '.mcpServers.vogt' "$home/.gemini/config/mcp_config.json" >/dev/null \
    || fail "agy removal dropped the vogt entry"
run VOGT_CRW_MCP_URL=
[[ "$(crw_calls)" == 0 ]] || fail "remove rerun called a CLI for crw"
expect_all "" "remove rerun"
# 5. Hand-added entries at another URL are left alone, and never removed.
jq --arg u "$other" '.mcp.crw = {type: "remote", url: $u}' \
    "$home/.config/opencode/opencode.json" >"$testdir/t" && mv "$testdir/t" "$home/.config/opencode/opencode.json"
jq --arg u "$other" '.mcpServers.crw = {serverUrl: $u}' \
    "$home/.gemini/config/mcp_config.json" >"$testdir/t" && mv "$testdir/t" "$home/.gemini/config/mcp_config.json"
run
[[ "$(jq -r .mcp.crw.url "$home/.config/opencode/opencode.json")" == "$other" ]] \
    || fail "opencode hand entry was replaced"
[[ "$(jq -r .mcpServers.crw.serverUrl "$home/.gemini/config/mcp_config.json")" == "$other" ]] \
    || fail "agy hand entry was replaced"
grep -q 'not written by Vogt' "$testdir/stderr" || fail "no left-alone warning"
run VOGT_CRW_MCP_URL=
[[ "$(jq -r .mcp.crw.url "$home/.config/opencode/opencode.json")" == "$other" ]] \
    || fail "opencode hand entry was removed"
[[ "$(jq -r .mcpServers.crw.serverUrl "$home/.gemini/config/mcp_config.json")" == "$other" ]] \
    || fail "agy hand entry was removed"

echo "mcp-bootstrap-crw: ok"
