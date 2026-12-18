#!/usr/bin/env bash
# WI-3885: vogt-agent-auth on the paths that do not have an engine broker
# token, and the rule that no secret ever reaches a command's argv.
#
# A pod session holds VOGT_SESSION_TOKEN_FILE + VOGT_ENGINE_URL, not the
# engine-side broker pair. `fetch`, `store` and `grants` must use those the way
# `policy-hook.sh` already does, and must still refuse with no credential at
# all. The fake engine below receives the credential through a header read
# from a file descriptor and records what it saw.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
script="$root/agent-auth.sh"
dockerfile_pod="$(cd "$root/../.." && pwd)/engine/Dockerfile.pod"
testdir="$(mktemp -d)"
server_pid=""
cleanup() {
    [[ -z "$server_pid" ]] || kill "$server_pid" 2>/dev/null || true
    rm -rf "$testdir"
}
trap cleanup EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

cat >"$testdir/server.py" <<'PY'
import json, os, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import parse_qs, urlparse

log_path, port_path, store_dir = sys.argv[1:]
RAW = "/api/v3/secrets/raw/"


def store_path(name):
    return os.path.join(store_dir, name)


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def record(self, body):
        with open(log_path, "a", encoding="utf-8") as fh:
            fh.write("%s|%s|%s\n" % (
                self.path, self.headers.get("Authorization", ""), body))

    def send(self, code, body):
        data = body.encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def raw_secret(self, method, body):
        # A fake Infisical secrets API (WI-4908). A secret is a file named
        # after it. CORRUPT stores something else than it was sent, so the
        # read-back check has a mismatch to catch.
        name = urlparse(self.path).path[len(RAW):]
        if self.headers.get("Authorization") != "Bearer access-token-value":
            self.send(401, '{"message":"bad token"}')
            return
        exists = os.path.exists(store_path(name))
        if method == "GET":
            if not exists:
                self.send(404, '{"message":"Secret not found"}')
                return
            with open(store_path(name), encoding="utf-8") as fh:
                value = fh.read()
            self.send(200, json.dumps({"secret": {"secretKey": name, "secretValue": value}}))
            return
        payload = json.loads(body)
        if payload.get("workspaceId") != "proj" or payload.get("environment") != "prod":
            self.send(400, '{"message":"bad scope"}')
            return
        if name == "FORBIDDEN" and method == "PATCH":
            self.send(403, '{"message":"You are not allowed to update this secret"}')
            return
        if name == "FORBIDDEN_CREATE" and method == "POST":
            self.send(403, '{"message":"You are not allowed to create this secret"}')
            return
        if method == "PATCH" and not exists:
            self.send(404, '{"message":"Secret not found"}')
            return
        if method == "POST" and exists:
            self.send(400, '{"message":"Secret already exists"}')
            return
        value = payload["secretValue"]
        if name == "CORRUPT":
            value = "something-else"
        with open(store_path(name), "w", encoding="utf-8") as fh:
            fh.write(value)
        self.send(200, json.dumps({"secret": {"secretKey": name}}))

    def do_PATCH(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length).decode("utf-8", "replace") if length else ""
        self.record("<body>")
        if self.path.startswith(RAW):
            self.raw_secret("PATCH", body)
        else:
            self.send(404, "not found")

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(length).decode("utf-8", "replace") if length else ""
        self.record("<body>" if self.path.startswith(RAW) else body)
        if self.path.startswith(RAW):
            self.raw_secret("POST", body)
        elif self.path == "/api/agent-auth/fetch/DEMO":
            self.send(200, "demo-value")
        elif self.path == "/api/agent-auth/fetch/E401":
            self.send(401, '{"error":"unknown caller zeta"}')
        elif self.path == "/api/agent-auth/fetch/E403":
            self.send(403, '{"error":"E403 is not in the manifest, ask for a grant"}')
        elif self.path == "/api/agent-auth/fetch/E502":
            self.send(502, '{"error":"helper failed: HTTP 404: Secret not found"}')
        elif self.path == "/api/agent-auth/store/WRITABLE":
            self.send(200, "stored")
        elif self.path == "/api/agent-auth/grants":
            self.send(200, "[]")
        elif self.path == "/api/agent-auth/launch-report":
            self.send(200, "{}")
        elif self.path == "/api/mcp":
            self.send(200, '{"jsonrpc":"2.0","id":1,"result":{}}')
        elif self.path == "/api/v1/auth/universal-auth/login":
            try:
                payload = json.loads(body)
            except ValueError:
                self.send(400, "not json")
                return
            if payload.get("clientSecret") != "client-secret-value":
                self.send(401, "bad identity")
                return
            if payload.get("clientId") == "no-token-id":
                # A 200 that carries no token is a failed login, not a
                # credential with an empty value.
                self.send(200, "{}")
                return
            if payload.get("clientId") != "client-id":
                self.send(401, "bad identity")
                return
            self.send(200, '{"accessToken":"access-token-value"}')
        else:
            self.send(404, "not found")

    def do_GET(self):
        self.record("")
        if self.path.startswith(RAW):
            self.raw_secret("GET", "")
        elif self.path == "/api/agent-auth/grants":
            self.send(200, "[]")
        else:
            self.send(404, "not found")


server = HTTPServer(("127.0.0.1", 0), Handler)
with open(port_path, "w", encoding="utf-8") as fh:
    fh.write(str(server.server_address[1]))
server.serve_forever()
PY

mkdir -p "$testdir/store"
python3 "$testdir/server.py" "$testdir/requests.log" "$testdir/port" "$testdir/store" &
server_pid=$!
for _ in $(seq 1 100); do
    [[ -s "$testdir/port" ]] && break
    sleep 0.05
done
[[ -s "$testdir/port" ]] || fail "fake engine did not start"
port="$(cat "$testdir/port")"
base="http://127.0.0.1:$port"

token_file="$testdir/session-token"
printf 'session-token\n' >"$token_file"
chmod 600 "$token_file"

# 1. A pod session (no broker pair) fetches through VOGT_ENGINE_URL +
#    VOGT_SESSION_TOKEN_FILE. The engine sees that credential, not an empty one.
out="$(env -u VOGT_ENGINE_BROKER_URL -u VOGT_ENGINE_BROKER_TOKEN \
    -u VOGT_ENGINE_BROKER_TOKEN_FILE \
    VOGT_ENGINE_URL="$base" VOGT_SESSION_TOKEN_FILE="$token_file" \
    bash "$script" fetch DEMO)" || fail "pod fallback fetch failed"
[[ "$out" == "demo-value" ]] || fail "pod fallback fetch printed '$out'"

# 2. The same fallback powers `store` and `grants` (they share broker_curl).
out="$(printf 'written-value' | env -u VOGT_ENGINE_BROKER_URL \
    -u VOGT_ENGINE_BROKER_TOKEN -u VOGT_ENGINE_BROKER_TOKEN_FILE \
    VOGT_ENGINE_URL="$base" VOGT_SESSION_TOKEN_FILE="$token_file" \
    bash "$script" store WRITABLE)" || fail "pod fallback store failed"
[[ "$out" == "stored" ]] || fail "pod fallback store printed '$out'"

out="$(env -u VOGT_ENGINE_BROKER_URL -u VOGT_ENGINE_BROKER_TOKEN \
    -u VOGT_ENGINE_BROKER_TOKEN_FILE \
    VOGT_ENGINE_URL="$base" VOGT_SESSION_TOKEN_FILE="$token_file" \
    bash "$script" grants)" || fail "pod fallback grants failed"
[[ "$out" == "no approved grants for this session" ]] || fail "grants printed '$out'"

grep -q '^/api/agent-auth/fetch/DEMO|Bearer session-token|$' "$testdir/requests.log" \
    || fail "fetch did not present the stream credential"
grep -q '^/api/agent-auth/store/WRITABLE|Bearer session-token|written-value$' \
    "$testdir/requests.log" || fail "store did not present the stream credential"

# 3. Without any address the helper still refuses, names the missing half and
#    the fix (WI-4310): a plain shell is not a Vogt session.
if env -u VOGT_ENGINE_BROKER_URL -u VOGT_ENGINE_BROKER_TOKEN \
    -u VOGT_ENGINE_BROKER_TOKEN_FILE -u VOGT_ENGINE_URL \
    -u VOGT_SESSION_TOKEN_FILE bash "$script" fetch DEMO \
    >/dev/null 2>"$testdir/noauth.err"; then
    fail "fetch without any credential should fail"
fi
grep -q 'no Vogt secret broker address' "$testdir/noauth.err" \
    || fail "missing-broker-address message: $(cat "$testdir/noauth.err")"
grep -q 'Fix: start the shell through Vogt' "$testdir/noauth.err" \
    || fail "missing-broker-address fix: $(cat "$testdir/noauth.err")"

# 3a. With the address but no credential (a plain pod shell keeps the address
#     and loses the token) the refusal names the credential and the same fix.
if env -u VOGT_ENGINE_BROKER_URL -u VOGT_ENGINE_BROKER_TOKEN \
    -u VOGT_ENGINE_BROKER_TOKEN_FILE -u VOGT_SESSION_TOKEN_FILE \
    VOGT_ENGINE_URL="$base" bash "$script" fetch DEMO \
    >/dev/null 2>"$testdir/nocred.err"; then
    fail "fetch without a credential should fail"
fi
grep -q 'no Vogt secret broker credential' "$testdir/nocred.err" \
    || fail "missing-broker-credential message: $(cat "$testdir/nocred.err")"
grep -q 'Fix: start the shell through Vogt' "$testdir/nocred.err" \
    || fail "missing-broker-credential fix: $(cat "$testdir/nocred.err")"

# 3b. A broker refusal's own message reaches the caller (gh#1424): 401, 403
#     and 502 each name the server's cause, not a fixed text.
for pair in "E401:unknown caller zeta" "E403:ask for a grant" "E502:HTTP 404: Secret not found"; do
    var="${pair%%:*}"; want="${pair#*:}"
    if env -u VOGT_ENGINE_BROKER_URL -u VOGT_ENGINE_BROKER_TOKEN \
        -u VOGT_ENGINE_BROKER_TOKEN_FILE VOGT_ENGINE_URL="$base" \
        VOGT_SESSION_TOKEN_FILE="$token_file" bash "$script" fetch "$var" \
        >/dev/null 2>"$testdir/$var.err"; then
        fail "fetch $var should fail"
    fi
    grep -qF "$want" "$testdir/$var.err" \
        || fail "fetch $var lost the server message: $(cat "$testdir/$var.err")"
done

# 4. The universal-auth login carries the client secret in the body, not argv,
#    and still yields the access token. A jq shim records jq's real argv, the
#    way the reviewer found the `--arg secret "$..."` leak with `pgrep -a jq`.
shimdir="$testdir/shim"
mkdir -p "$shimdir"
real_jq="$(command -v jq)"
cat >"$shimdir/jq" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$testdir/jq-argv.log"
exec "$real_jq" "\$@"
EOF
chmod +x "$shimdir/jq"

# shellcheck disable=SC2016 # the sourced shell expands $1, not this one
out="$(env -u VOGT_ENGINE_BROKER_URL -u VOGT_ENGINE_BROKER_TOKEN \
    -u VOGT_ENGINE_BROKER_TOKEN_FILE -u VOGT_SESSION_TOKEN_FILE \
    PATH="$shimdir:$PATH" \
    INFISICAL_API_URL="$base/api" INFISICAL_CLIENT_ID=client-id \
    INFISICAL_CLIENT_SECRET=client-secret-value \
    bash -c 'source "$1"; mint_access_token' _ "$script")" \
    || fail "mint_access_token failed"
[[ "$out" == "access-token-value" ]] || fail "mint_access_token printed '$out'"
grep -q '^/api/v1/auth/universal-auth/login|.*client-secret-value' \
    "$testdir/requests.log" || fail "login body did not carry the client secret"
[[ -s "$testdir/jq-argv.log" ]] || fail "jq shim observed no invocation"
if grep -q 'client-secret-value' "$testdir/jq-argv.log"; then
    fail "client secret appeared in jq argv: $(cat "$testdir/jq-argv.log")"
fi

# 4b. A login response with a 200 and no access token is a failure, so the
#     callers fall back or die instead of using an empty credential.
# shellcheck disable=SC2016 # the sourced shell expands $1, not this one
if env -u VOGT_ENGINE_BROKER_URL -u VOGT_ENGINE_BROKER_TOKEN \
    -u VOGT_ENGINE_BROKER_TOKEN_FILE -u VOGT_SESSION_TOKEN_FILE \
    INFISICAL_API_URL="$base/api" INFISICAL_CLIENT_ID=no-token-id \
    INFISICAL_CLIENT_SECRET=client-secret-value \
    bash -c 'source "$1"; mint_access_token' _ "$script" \
    >"$testdir/no-token.out" 2>&1; then
    fail "mint_access_token succeeded without an access token: $(cat "$testdir/no-token.out")"
fi
if [[ -s "$testdir/no-token.out" ]]; then
    fail "mint_access_token printed an empty token: $(cat "$testdir/no-token.out")"
fi

# 5. A probe's bearer reaches curl through a descriptor, never argv.
# shellcheck disable=SC2016 # the sourced shell expands $1 and $2, not this one
out="$(env -u VOGT_ENGINE_BROKER_URL -u VOGT_ENGINE_BROKER_TOKEN \
    -u VOGT_ENGINE_BROKER_TOKEN_FILE -u VOGT_SESSION_TOKEN_FILE \
    bash -c 'source "$1"
        response="$(mktemp)"; error="$(mktemp)"
        probe_mcp "Demo MCP" "$2/api/mcp" probe-token "Demo token" "$response" "$error" ""
        rm -f "$response" "$error"' _ "$script" "$base")" \
    || fail "probe_mcp failed"
[[ "$out" == "ok: Demo MCP ($base/api/mcp)" ]] || fail "probe printed '$out'"
grep -q '^/api/mcp|Bearer probe-token|' "$testdir/requests.log" \
    || fail "probe did not present its token"

# 6. No secret variable is expanded into a command's argv anywhere in the
#    helper. Comments may name the retired flags; command lines may not use
#    them. That includes `jq --arg name "$SECRET"` (the reviewer's `pgrep -a
#    jq` leak) and a secret interpolated into a single-quoted jq program.
#    curl headers go through @<(printf ...).
secret_var='[A-Za-z_][A-Za-z0-9_]*(secret|token|password|passwd|credential|api_?key|private_key)'
leaks="$(grep -vE '^[[:space:]]*#' "$script" \
    | grep -niE -- '--client-secret|--token([= ]|$)|-H "Authorization|=[$]value|--arg(json)?[[:space:]]+[A-Za-z_][A-Za-z0-9_]*[[:space:]]+"\$\{?'"$secret_var" || true)"
[[ -z "$leaks" ]] || fail "secret expanded into argv:
$leaks"
jq_leaks="$(grep -vE '^[[:space:]]*#' "$script" \
    | grep -nE "jq[^']*'[^']*\\\$\\{?${secret_var}" || true)"
[[ -z "$jq_leaks" ]] || fail "secret interpolated into a jq program:
$jq_leaks"
grep -q -- '-H @<(printf .Authorization: Bearer' "$script" \
    || fail "curl no longer reads the bearer from a descriptor"

# 7. The pod image ships the helper the session needs (WI-3243 did the COPY;
#    WI-3885 keeps it from regressing).
[[ -f "$dockerfile_pod" ]] || fail "missing $dockerfile_pod"
grep -q '^COPY --chmod=0755 deploy/agent-auth.sh /usr/local/bin/vogt-agent-auth$' \
    "$dockerfile_pod" || fail "Dockerfile.pod does not install vogt-agent-auth"

# 8. WI-4814: tier-scoped identity passthrough keeps the machine identity
#    only for a tier spawn; `1`/`true` keep the old full passthrough; the
#    brokered default drops the identity.
passthrough_case() {
    local desc="$1" want_mode="$2" want_identity="$3"
    local passthrough="${PASSTHROUGH_VALUE:-}" tier="${VOGT_AGENT_AUTH_TIER_VALUE:-}"
    local out
    out="$(env -u ENGINE_AGENT_AUTH_IDENTITY_PASSTHROUGH -u VOGT_AGENT_AUTH_TIER \
        ${passthrough:+ENGINE_AGENT_AUTH_IDENTITY_PASSTHROUGH="$passthrough"} \
        ${tier:+VOGT_AGENT_AUTH_TIER="$tier"} \
        INFISICAL_API_URL="$base/api" INFISICAL_CLIENT_ID=client-id \
        INFISICAL_CLIENT_SECRET=client-secret ENGINE_INFISICAL_ENV=prod \
        bash -c "source \"\$1\"; agent_auth_passthrough_decision; printf '%s|%s|%s' \"\$AGENT_AUTH_MODE\" \"\${INFISICAL_CLIENT_ID-unset}\" \"\${INFISICAL_API_URL-unset}\"" _ "$script")" \
        || fail "$desc: decision failed"
    local mode="${out%%|*}" rest="${out#*|}"
    local client="${rest%%|*}" api="${rest#*|}"
    [[ "$mode" == "$want_mode" ]] || fail "$desc: mode=$mode want=$want_mode"
    if [[ "$want_identity" == "kept" ]]; then
        [[ "$client" == "client-id" && "$api" == "$base/api" ]] \
            || fail "$desc kept the identity: $out"
    else
        [[ "$client" == "unset" && "$api" == "unset" ]] \
            || fail "$desc dropped the identity: $out"
    fi
}
PASSTHROUGH_VALUE=1 VOGT_AGENT_AUTH_TIER_VALUE='' passthrough_case "full passthrough" identity kept
PASSTHROUGH_VALUE=tier VOGT_AGENT_AUTH_TIER_VALUE=estate_admin passthrough_case "tier spawn" identity kept
PASSTHROUGH_VALUE=tier VOGT_AGENT_AUTH_TIER_VALUE='' passthrough_case "tier non-spawn" brokered dropped
PASSTHROUGH_VALUE='' VOGT_AGENT_AUTH_TIER_VALUE='' passthrough_case "brokered default" brokered dropped

# 9. WI-4815: a `tier` manifest line is exported (or named ondemand) only for
#    an estate-admin tier spawn; WOODPECKER_ADMIN_TOKEN with `tier` becomes
#    WOODPECKER_TOKEN for that spawn only.
tier_case() {
    local tier="$1"
    env -u VOGT_AGENT_AUTH_TIER ${tier:+VOGT_AGENT_AUTH_TIER="$tier"} \
        WOODPECKER_TOKEN=read-only \
        ENGINE_AGENT_AUTH_SECRETS=$'WOODPECKER_ADMIN_TOKEN p wp-admin tier\nOPS_KUBE p kube ondemand,tier\nPLAIN p plain\nTIER_W p tw ondemand,writable,tier\n' \
        bash -c "
            source \"\$1\"
            declare -gA PROJECT_OUTCOME=([p]=ok)
            resolve_secret() { printf -v \"\$1\" \"%s\" \"v-\$5\"; }
            load_manifest_secrets tok
            printf \"%s|%s|%s|%s|%s|%s\" \"\${WOODPECKER_TOKEN-}\" \"\${WOODPECKER_ADMIN_TOKEN-unset}\" \
                \"\$AGENT_AUTH_GRANTED_VARS\" \"\$AGENT_AUTH_ONDEMAND_VARS\" \"\$AGENT_AUTH_WRITABLE_VARS\" \"\${PLAIN-}\"
        " _ "$script"
}
out="$(tier_case estate_admin)" || fail "tier spawn load failed"
[[ "$out" == "v-WOODPECKER_ADMIN_TOKEN|v-WOODPECKER_ADMIN_TOKEN|WOODPECKER_ADMIN_TOKEN PLAIN WOODPECKER_TOKEN|OPS_KUBE TIER_W|TIER_W|v-PLAIN" ]] \
    || fail "tier spawn: $out"
out="$(tier_case '')" || fail "worker load failed"
[[ "$out" == "read-only|unset|PLAIN|||v-PLAIN" ]] || fail "worker got tier names or token: $out"
case "$out" in *OPS_KUBE*|*TIER_W*|*WOODPECKER_ADMIN*) fail "worker breadcrumbs name a tier secret: $out" ;; esac

# 9b. WI-4815: the tier's WOODPECKER_TOKEN alias must not depend on manifest
#     line order. Both tokens are manifest lines (not env), in both orders.
wp_order_case() {
    local tier="$1" manifest="$2"
    env -u VOGT_AGENT_AUTH_TIER -u WOODPECKER_TOKEN ${tier:+VOGT_AGENT_AUTH_TIER="$tier"} \
        ENGINE_AGENT_AUTH_SECRETS="$manifest" \
        bash -c "
            source \"\$1\"
            declare -gA PROJECT_OUTCOME=([p]=ok)
            resolve_secret() { printf -v \"\$1\" \"%s\" \"v-\$5\"; }
            load_manifest_secrets tok
            printf \"%s\" \"\${WOODPECKER_TOKEN-}\"
        " _ "$script"
}
wp_admin_first=$'WOODPECKER_ADMIN_TOKEN p wp-admin tier\nWOODPECKER_TOKEN p wp-ro\n'
wp_ro_first=$'WOODPECKER_TOKEN p wp-ro\nWOODPECKER_ADMIN_TOKEN p wp-admin tier\n'
for m in "$wp_admin_first" "$wp_ro_first"; do
    out="$(wp_order_case estate_admin "$m")" || fail "tier order load failed"
    [[ "$out" == "v-WOODPECKER_ADMIN_TOKEN" ]] || fail "tier spawn did not get the admin token: $out"
    out="$(wp_order_case '' "$m")" || fail "worker order load failed"
    [[ "$out" == "v-WOODPECKER_TOKEN" ]] || fail "worker did not get the read-only token: $out"
done

# 10. WI-4908: `set` stores the value itself, not the path of a temp file.
#     The old helper ran `infisical secrets set "NAME=@$tmp"`; the shipped CLI
#     has no @file form and stored "@/tmp/tmp.XXXX" while reporting success.
#     This stub CLI does what the real one did: it stores the text after `=`
#     verbatim. The helper must not depend on it, and must read back what it
#     wrote before it says `updated` or `created`.
clidir="$testdir/cli"
mkdir -p "$clidir"
cat >"$clidir/infisical" <<EOF
#!/usr/bin/env bash
printf '%s\n' "\$*" >>"$testdir/infisical-argv.log"
[[ "\$1" == secrets ]] || exit 1
case "\$2" in
    set) kv="\$3"; printf '%s' "\${kv#*=}" >"$testdir/store/\${kv%%=*}"; echo updated ;;
    get) cat "$testdir/store/\$3" 2>/dev/null || exit 1 ;;
    *) exit 1 ;;
esac
EOF
chmod +x "$clidir/infisical"

set_case() {
    local var="$1" value="$2"
    printf '%s' "$value" | env -u VOGT_ENGINE_BROKER_URL -u VOGT_ENGINE_BROKER_TOKEN \
        -u VOGT_ENGINE_BROKER_TOKEN_FILE -u VOGT_SESSION_TOKEN_FILE \
        PATH="$clidir:$PATH" ENGINE_INFISICAL_ENV=prod \
        INFISICAL_API_URL="$base/api" INFISICAL_CLIENT_ID=client-id \
        INFISICAL_CLIENT_SECRET=client-secret-value \
        ENGINE_AGENT_AUTH_SECRETS=$'NEW_TOKEN proj NEW_TOKEN ondemand,writable\nOLD_TOKEN proj OLD_TOKEN ondemand,writable\nCORRUPT proj CORRUPT ondemand,writable\nFORBIDDEN proj FORBIDDEN ondemand,writable\nFORBIDDEN_CREATE proj FORBIDDEN_CREATE ondemand,writable\n' \
        bash "$script" set "$var"
}

stored_value='s3cr3t value with spaces'
out="$(set_case NEW_TOKEN "$stored_value")" || fail "set of a new secret failed"
[[ "$out" == "created" ]] || fail "set of a new secret printed '$out'"
[[ "$(cat "$testdir/store/NEW_TOKEN")" == "$stored_value" ]] \
    || fail "set stored the wrong value for a new secret (a temp-file path?)"

printf 'old-value' >"$testdir/store/OLD_TOKEN"
out="$(set_case OLD_TOKEN "$stored_value-2")" || fail "set of an existing secret failed"
[[ "$out" == "updated" ]] || fail "set of an existing secret printed '$out'"
[[ "$(cat "$testdir/store/OLD_TOKEN")" == "$stored_value-2" ]] \
    || fail "set stored the wrong value for an existing secret (a temp-file path?)"

# The value never reached any command's argv (the CLI stub logs its own).
if grep -rqF "$stored_value" "$testdir/infisical-argv.log" "$testdir/jq-argv.log" \
    "$testdir/requests.log" 2>/dev/null; then
    fail "the stored value appeared in argv or the request log"
fi

# 10b. A read-back that does not match fails non-zero and reports nothing.
if out="$(set_case CORRUPT "$stored_value" 2>"$testdir/corrupt.err")"; then
    fail "set succeeded although the secret read back differently: '$out'"
fi
[[ -z "$out" ]] || fail "a failed set printed '$out'"
grep -q 'readback mismatch' "$testdir/corrupt.err" \
    || fail "mismatch category missing: $(cat "$testdir/corrupt.err")"
grep -q 'did not read back as written' "$testdir/corrupt.err" \
    || fail "mismatch message: $(cat "$testdir/corrupt.err")"
if grep -qF "$stored_value" "$testdir/corrupt.err"; then
    fail "the failure message printed the value"
fi

# 10c. HTTP 403 on PATCH or POST reports the real status/category, never the value.
for fvar in FORBIDDEN FORBIDDEN_CREATE; do
    if out="$(set_case "$fvar" "$stored_value" 2>"$testdir/$fvar.err")"; then
        fail "set $fvar succeeded despite HTTP 403: '$out'"
    fi
    [[ -z "$out" ]] || fail "a failed set $fvar printed '$out'"
    grep -q 'HTTP 403 forbidden' "$testdir/$fvar.err" \
        || fail "$fvar missing HTTP 403 forbidden: $(cat "$testdir/$fvar.err")"
    if grep -qF "$stored_value" "$testdir/$fvar.err"; then
        fail "$fvar failure message printed the value"
    fi
done

# 10d. No `NAME=@file` form survives in the helper's command lines.
if grep -vE '^[[:space:]]*#' "$script" | grep -nE '=@\$' ; then
    fail "agent-auth.sh still passes a value as NAME=@file"
fi

echo "agent-auth: ok"
