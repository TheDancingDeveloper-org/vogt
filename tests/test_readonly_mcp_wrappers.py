"""The read-only MCP wrapper and `git-forgejo`, driven through the real scripts.

`engine/deploy/readonly-mcp.sh` is what `vogt-mcp-bootstrap` registers for the
optional GitHub, Grafana and Gitea/Forgejo MCP servers, so the read-only
switches it sets are the contract: a session can neither drop them nor point
the server at a broader credential. `engine/deploy/git-forgejo.sh` exists
because the hand-written `git -c http.extraheader="Authorization: token …"`
split at its spaces in four sessions; it must hand git the header as one
value, scoped to the forge, and never put the token on git's command line.

Each upstream binary (and git) is replaced by a shim on PATH that records its
argv and environment, so the tests are offline and exercise only the
wrappers.
"""

from __future__ import annotations

import base64
import json
import os
import shutil
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from typing import Any

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
DEPLOY = REPO_ROOT / "engine" / "deploy"
READONLY = DEPLOY / "readonly-mcp.sh"
GIT_FORGEJO = DEPLOY / "git-forgejo.sh"
GIT_ASKPASS = DEPLOY / "git-askpass.sh"
BOOTSTRAP = DEPLOY / "mcp-bootstrap.sh"

pytestmark = pytest.mark.skipif(
    not (READONLY.is_file() and GIT_FORGEJO.is_file()) or shutil.which("bash") is None,
    reason="needs engine/deploy (absent in the core-alone job) and bash",
)

SHIM = """#!/usr/bin/env python3
import json, os, sys
with open(os.environ["SHIM_OUT"], "w") as fh:
    json.dump({"argv": sys.argv, "env": dict(os.environ)}, fh)
"""

BROKER_SHIM = """#!/usr/bin/env python3
import json, os, sys
with open(os.environ["BROKER_OUT"], "w") as fh:
    json.dump(sys.argv, fh)
if sys.argv[1:] != ["fetch", os.environ["BROKER_VAR"]]:
    sys.exit(1)
if os.environ.get("BROKER_FAIL") == "1":
    sys.exit(1)
sys.stdout.write(os.environ["BROKER_VALUE"] + "\\n")
"""


def shim_dir(tmp_path: Path, *names: str) -> Path:
    bindir = tmp_path / "bin"
    bindir.mkdir(exist_ok=True)
    for name in names:
        path = bindir / name
        path.write_text(SHIM, encoding="utf-8")
        path.chmod(0o755)
    return bindir


def run(
    script: Path, args: list[str], env: dict[str, str], tmp_path: Path, bindir: Path
) -> tuple[subprocess.CompletedProcess[str], dict[str, Any] | None]:
    out = tmp_path / "shim.json"
    if out.exists():
        out.unlink()
    if "BROKER_OUT" in env and "vogt-agent-auth" not in {
        p.name for p in bindir.iterdir()
    }:
        broker = bindir / "vogt-agent-auth"
        broker.write_text(BROKER_SHIM, encoding="utf-8")
        broker.chmod(0o755)
    full_env = {
        "PATH": f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin",
        "HOME": str(tmp_path),
        "SHIM_OUT": str(out),
        **env,
    }
    proc = subprocess.run(
        ["bash", str(script), *args],
        env=full_env,
        capture_output=True,
        text=True,
        check=False,
    )
    recorded = json.loads(out.read_text(encoding="utf-8")) if out.exists() else None
    return proc, recorded


def test_github_is_read_only_with_the_pinned_toolsets(tmp_path: Path) -> None:
    bindir = shim_dir(tmp_path, "github-mcp-server")
    proc, rec = run(
        READONLY,
        ["github"],
        {
            "GITHUB_MCP_TOKEN": "ro-token",
            # A session trying to widen the server: both must be overridden.
            "GITHUB_READ_ONLY": "0",
            "GITHUB_TOOLSETS": "all",
            "GITHUB_TOOLS": "create_pull_request",
        },
        tmp_path,
        bindir,
    )
    assert proc.returncode == 0, proc.stderr
    assert rec is not None
    argv, env = rec["argv"], rec["env"]
    assert argv[1:] == ["stdio", "--read-only"]
    assert env["GITHUB_READ_ONLY"] == "1"
    assert env["GITHUB_PERSONAL_ACCESS_TOKEN"] == "ro-token"
    assert env["GITHUB_TOOLSETS"] == (
        "actions,pull_requests,repos,code_security,dependabot"
    )
    assert "GITHUB_TOOLS" not in env
    assert proc.stdout == ""


def test_grafana_disables_writes_and_usage_stats(tmp_path: Path) -> None:
    bindir = shim_dir(tmp_path, "mcp-grafana")
    proc, rec = run(
        READONLY,
        ["grafana"],
        {
            "GRAFANA_URL": "http://grafana.example",
            "GRAFANA_SERVICE_ACCOUNT_TOKEN": "viewer",
            "GRAFANA_API_KEY": "admin-key",
        },
        tmp_path,
        bindir,
    )
    assert proc.returncode == 0, proc.stderr
    assert rec is not None
    assert rec["argv"][1:] == [
        "-t",
        "stdio",
        "--disable-write",
        "--usage-stats=disabled",
    ]
    assert "GRAFANA_API_KEY" not in rec["env"]


@pytest.mark.parametrize(
    ("url", "extra", "proxy"),
    (
        # gh#1442: a tailnet Grafana with an explicit proxy is reached through it.
        (
            "http://100.92.54.45:3010",
            {"VOGT_TAILNET_SOCKS5": "127.0.0.1:2000"},
            "socks5://127.0.0.1:2000",
        ),
        (
            "https://grafana.tail1234.ts.net",
            {"VOGT_TAILNET_SOCKS5": "127.0.0.1:2000"},
            "socks5://127.0.0.1:2000",
        ),
        # A public Grafana is never proxied, whatever is configured.
        ("http://grafana.example", {"VOGT_TAILNET_SOCKS5": "127.0.0.1:2000"}, None),
        # Not in 100.64.0.0/10: just below and just above it.
        (
            "http://100.63.255.255:3010",
            {"VOGT_TAILNET_SOCKS5": "127.0.0.1:2000"},
            None,
        ),
        ("http://100.128.0.1:3010", {"VOGT_TAILNET_SOCKS5": "127.0.0.1:2000"}, None),
        # Tailnet address, but no proxy and no sidecar socket: left alone.
        (
            "http://100.92.54.45:3010",
            {"TS_SOCKET": "/nonexistent/tailscaled.sock"},
            None,
        ),
    ),
)
def test_grafana_on_the_tailnet_goes_through_the_socks5_proxy(
    tmp_path: Path, url: str, extra: dict[str, str], proxy: str | None
) -> None:
    bindir = shim_dir(tmp_path, "mcp-grafana")
    proc, rec = run(
        READONLY,
        ["grafana"],
        {"GRAFANA_URL": url, "GRAFANA_SERVICE_ACCOUNT_TOKEN": "viewer", **extra},
        tmp_path,
        bindir,
    )
    assert proc.returncode == 0, proc.stderr
    assert rec is not None
    assert rec["env"].get("HTTPS_PROXY") == proxy
    assert rec["env"].get("HTTP_PROXY") == proxy


def test_grafana_uses_the_sidecar_default_when_its_socket_is_present(
    tmp_path: Path,
) -> None:
    import socket

    sock_path = tmp_path / "tailscaled.sock"
    sock = socket.socket(socket.AF_UNIX)
    sock.bind(str(sock_path))
    try:
        bindir = shim_dir(tmp_path, "mcp-grafana")
        proc, rec = run(
            READONLY,
            ["grafana"],
            {
                "GRAFANA_URL": "http://100.92.54.45:3010",
                "GRAFANA_SERVICE_ACCOUNT_TOKEN": "viewer",
                "TS_SOCKET": str(sock_path),
            },
            tmp_path,
            bindir,
        )
    finally:
        sock.close()
    assert proc.returncode == 0, proc.stderr
    assert rec is not None
    assert rec["env"]["HTTPS_PROXY"] == "socks5://127.0.0.1:1055"


def test_gitea_is_read_only(tmp_path: Path) -> None:
    bindir = shim_dir(tmp_path, "gitea-mcp")
    proc, rec = run(
        READONLY,
        ["gitea"],
        {
            "GITEA_HOST": "https://forge.example",
            "GITEA_MCP_TOKEN": "ro",
            "GITEA_READONLY": "false",
        },
        tmp_path,
        bindir,
    )
    assert proc.returncode == 0, proc.stderr
    assert rec is not None
    assert rec["argv"][1:] == ["-t", "stdio", "-r"]
    assert rec["env"]["GITEA_READONLY"] == "true"
    assert rec["env"]["GITEA_ACCESS_TOKEN"] == "ro"


@pytest.mark.parametrize(
    ("server", "binary"),
    [
        ("github", "github-mcp-server"),
        ("grafana", "mcp-grafana"),
        ("gitea", "gitea-mcp"),
    ],
)
def test_missing_token_refuses_without_starting(
    tmp_path: Path, server: str, binary: str
) -> None:
    bindir = shim_dir(tmp_path, binary)
    proc, rec = run(READONLY, [server], {}, tmp_path, bindir)
    assert proc.returncode == 64
    assert rec is None
    assert proc.stdout == ""


def test_git_forgejo_passes_one_scoped_header_outside_argv(tmp_path: Path) -> None:
    bindir = shim_dir(tmp_path, "git")
    token = "tok with spaces"  # would split under the unquoted one-liner
    proc, rec = run(
        GIT_FORGEJO,
        ["push", "origin", "main"],
        {
            "FORGEJO_TOKEN": token,
            "FORGEJO_URL": "https://forge.example",
            "GIT_CONFIG_COUNT": "1",
            "GIT_CONFIG_KEY_0": "user.name",
            "GIT_CONFIG_VALUE_0": "someone",
        },
        tmp_path,
        bindir,
    )
    assert proc.returncode == 0, proc.stderr
    assert rec is not None
    argv, env = rec["argv"], rec["env"]
    assert argv[1:] == ["push", "origin", "main"]
    assert not any(token in arg for arg in argv)
    assert env["GIT_CONFIG_COUNT"] == "2"
    assert env["GIT_CONFIG_KEY_0"] == "user.name"
    assert env["GIT_CONFIG_KEY_1"] == "http.https://forge.example/.extraheader"
    assert env["GIT_CONFIG_VALUE_1"] == f"Authorization: token {token}"
    assert token not in proc.stdout + proc.stderr


@pytest.mark.parametrize(
    "env",
    [
        {"FORGEJO_URL": "https://forge.example"},
        {"FORGEJO_TOKEN": "t"},
        {"FORGEJO_TOKEN": "t", "FORGEJO_URL": "forge.example"},
    ],
)
def test_git_forgejo_refuses_without_token_or_url(
    tmp_path: Path, env: dict[str, str]
) -> None:
    bindir = shim_dir(tmp_path, "git")
    proc, rec = run(GIT_FORGEJO, ["status"], env, tmp_path, bindir)
    assert proc.returncode == 64
    assert rec is None


@pytest.mark.parametrize(
    ("extra_env", "expected_auth"),
    [
        # Forgejo via GITEA_HOST + FORGEJO_TOKEN (no GIT_AUTH_TOKEN)
        (
            {"GITEA_HOST": "http://127.0.0.1:{port}", "FORGEJO_TOKEN": "fj-only"},
            "git:fj-only",
        ),
        # Forgejo via FORGEJO_URL + FORGEJO_TOKEN
        (
            {"FORGEJO_URL": "http://127.0.0.1:{port}", "FORGEJO_TOKEN": "fj-url"},
            "git:fj-url",
        ),
        # Dedicated GIT_AUTH_TOKEN wins over FORGEJO_TOKEN when both are set
        (
            {
                "GITEA_HOST": "http://127.0.0.1:{port}",
                "GIT_AUTH_TOKEN": "git-http-tok",
                "FORGEJO_TOKEN": "fj-rest-tok",
            },
            "git:git-http-tok",
        ),
        # Host mismatch: FORGEJO_TOKEN is NOT sent to another host
        (
            {
                "GITEA_HOST": "https://repo.indexarr.net",
                "FORGEJO_TOKEN": "must-not-leak",
            },
            None,
        ),
    ],
)
def test_real_git_uses_vogt_git_askpass_non_interactively_with_store_helper(
    tmp_path: Path,
    extra_env: dict[str, str],
    expected_auth: str | None,
) -> None:
    """WI-5052: real `git` with system-like `credential.helper=store`,
    `GIT_ASKPASS=vogt-git-askpass`, `GIT_TERMINAL_PROMPT=0`, no TTY and no
    DISPLAY authenticates to a Forgejo HTTP remote non-interactively and never
    leaks FORGEJO_TOKEN to an unrelated host.
    """
    git_bin = shutil.which("git")
    if git_bin is None:
        pytest.skip("git not installed")

    seen_auth: list[str] = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self) -> None:
            header = self.headers.get("Authorization")
            if not header:
                self.send_response(401)
                self.send_header("WWW-Authenticate", 'Basic realm="Forgejo"')
                self.end_headers()
                return
            seen_auth.append(header)
            # Minimal valid empty git-upload-pack smart-HTTP advertisement.
            body = b"001e# service=git-upload-pack\n00000000"
            self.send_response(200)
            self.send_header(
                "Content-Type",
                "application/x-git-upload-pack-advertisement",
            )
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, format: str, *args: object) -> None:
            return

    server = HTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_port
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        home = tmp_path / "home"
        home.mkdir()
        (home / ".gitconfig").write_text("[credential]\n\thelper = store\n")
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": str(home),
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_ASKPASS": str(GIT_ASKPASS),
            "GIT_TERMINAL_PROMPT": "0",
            **{k: v.format(port=port) for k, v in extra_env.items()},
        }
        proc = subprocess.run(
            [git_bin, "ls-remote", f"http://127.0.0.1:{port}/org/repo.git"],
            env=env,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
            timeout=15,
        )
    finally:
        server.shutdown()
        server.server_close()

    if expected_auth is None:
        assert proc.returncode != 0
        assert seen_auth == []
    else:
        assert proc.returncode == 0, proc.stderr
        want = "Basic " + base64.b64encode(expected_auth.encode()).decode()
        assert seen_auth == [want]


CLI_SHIM = """#!/usr/bin/env bash
# A stand-in for `claude`/`codex mcp`: records registrations in a JSON file.
set -euo pipefail
db="$HOME/$(basename "$0").json"
[[ -f "$db" ]] || echo '{}' >"$db"
[[ "$1" == mcp ]] || exit 0
shift
op="$1"; shift
python3 - "$db" "$op" "$@" <<'PY'
import json, sys
db, op, *rest = sys.argv[1:]
data = json.load(open(db))
args = [a for a in rest if not a.startswith("--scope") and a not in ("user", "--json")]
if op == "get":
    name = args[0]
    if name not in data:
        sys.exit(1)
    print(json.dumps(data[name]))
elif op == "remove":
    data.pop(args[0], None)
elif op == "add":
    name, cmd = args[0], args[args.index("--") + 1 :] if "--" in args else args[1:]
    data[name] = {"command": cmd}
json.dump(data, open(db, "w"))
PY
"""


@pytest.mark.skipif(
    shutil.which("python3") is None, reason="the CLI stand-in needs python3"
)
def test_bootstrap_registers_only_servers_whose_token_is_present(
    tmp_path: Path,
) -> None:
    bindir = tmp_path / "bin"
    bindir.mkdir()
    (bindir / "claude").write_text(CLI_SHIM, encoding="utf-8")
    (bindir / "claude").chmod(0o755)
    for name in ("github-mcp-server", "mcp-grafana", "gitea-mcp"):
        (bindir / name).write_text("#!/bin/sh\n", encoding="utf-8")
        (bindir / name).chmod(0o755)
    wrapper = bindir / "vogt-readonly-mcp"
    wrapper.write_text("#!/bin/sh\n", encoding="utf-8")
    wrapper.chmod(0o755)
    base_env = {
        "PATH": f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin",
        "HOME": str(tmp_path),
        "VOGT_SRC": str(tmp_path / "absent"),
        "VOGT_READONLY_MCP_WRAPPER": str(wrapper),
    }

    def bootstrap(extra: dict[str, str]) -> dict[str, Any]:
        proc = subprocess.run(
            ["bash", str(BOOTSTRAP)],
            env={**base_env, **extra},
            capture_output=True,
            text=True,
            check=False,
        )
        assert proc.returncode == 0, proc.stderr
        assert proc.stdout == "", "stdout is the MCP transport"
        loaded: dict[str, Any] = json.loads(
            (tmp_path / "claude.json").read_text(encoding="utf-8")
        )
        return loaded

    first = bootstrap(
        {"GITHUB_MCP_TOKEN": "x", "GITEA_HOST": "https://f", "GITEA_MCP_TOKEN": "y"}
    )
    assert set(first) >= {"github-ro", "forgejo-ro"}
    assert "grafana-ro" not in first
    assert first["github-ro"] == {"command": [str(wrapper), "github"]}
    # No token value ever reaches the stored registration.
    assert "x" not in json.dumps(first["github-ro"]).replace(str(wrapper), "")

    second = bootstrap({"GITEA_HOST": "https://f", "GITEA_MCP_TOKEN": "y"})
    assert "github-ro" not in second
    assert "forgejo-ro" in second


@pytest.mark.skipif(shutil.which("jq") is None, reason="the fast path reads with jq")
def test_bootstrap_reads_existing_claude_registrations_without_the_cli(
    tmp_path: Path,
) -> None:
    """WI-927: on every session launch the bootstrap used to ask `claude mcp
    get` (node start-up plus a server health check, ~0.7 s each) whether
    each server was registered. When ~/.claude.json already says so, it must
    not start the CLI at all."""
    bindir = tmp_path / "bin"
    bindir.mkdir()
    calls = tmp_path / "claude-calls"
    claude = bindir / "claude"
    claude.write_text(f'#!/bin/sh\necho "$*" >> {calls}\nexit 1\n', encoding="utf-8")
    claude.chmod(0o755)
    for name in ("github-mcp-server", "gitea-mcp"):
        (bindir / name).write_text("#!/bin/sh\n", encoding="utf-8")
        (bindir / name).chmod(0o755)
    wrapper = bindir / "vogt-readonly-mcp"
    wrapper.write_text("#!/bin/sh\n", encoding="utf-8")
    wrapper.chmod(0o755)

    def stdio(command: str, *args: str) -> dict[str, Any]:
        return {"type": "stdio", "command": command, "args": list(args), "env": {}}

    config = {
        "mcpServers": {
            "vogt": stdio("/usr/local/bin/vogt-mcp"),
            "github-ro": stdio(str(wrapper), "github"),
            "forgejo-ro": stdio(str(wrapper), "gitea"),
        }
    }
    (tmp_path / ".claude.json").write_text(json.dumps(config), encoding="utf-8")
    proc = subprocess.run(
        ["bash", str(BOOTSTRAP)],
        env={
            "PATH": f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin",
            "HOME": str(tmp_path),
            "VOGT_SRC": str(tmp_path / "absent"),
            "VOGT_READONLY_MCP_WRAPPER": str(wrapper),
            # github and forgejo wanted; grafana not (no token) and absent.
            "GITHUB_MCP_TOKEN": "x",
            "GITEA_HOST": "https://f",
            "GITEA_MCP_TOKEN": "y",
            # crw is out of scope here; empty means "do not register".
            "VOGT_CRW_MCP_URL": "",
        },
        cwd=tmp_path,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    assert not calls.exists(), calls.read_text(encoding="utf-8")

    # A stale command is still reconciled through the CLI.
    config["mcpServers"]["vogt"] = stdio("/old/mydevenv2-vogt-mcp")
    (tmp_path / ".claude.json").write_text(json.dumps(config), encoding="utf-8")
    subprocess.run(
        ["bash", str(BOOTSTRAP)],
        env={
            "PATH": f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin",
            "HOME": str(tmp_path),
            "VOGT_SRC": str(tmp_path / "absent"),
            "VOGT_READONLY_MCP_WRAPPER": str(wrapper),
        },
        cwd=tmp_path,
        capture_output=True,
        text=True,
        check=False,
    )
    assert "mcp get vogt" in calls.read_text(encoding="utf-8")


OPENCODE_SHIM = """#!/usr/bin/env python3
import json, os, sys
log = os.path.join(os.environ["HOME"], "opencode-calls.json")
calls = json.load(open(log)) if os.path.exists(log) else []
calls.append(sys.argv[1:])
json.dump(calls, open(log, "w"))
args = sys.argv[1:]
if args[:2] == ["mcp", "add"]:
    cfg_dir = os.path.join(os.environ["HOME"], ".config", "opencode")
    os.makedirs(cfg_dir, exist_ok=True)
    cfg = os.path.join(cfg_dir, "opencode.json")
    data = json.load(open(cfg)) if os.path.exists(cfg) else {}
    if "--url" in args:
        entry = {"type": "remote", "url": args[args.index("--url") + 1]}
    else:
        entry = {"type": "local", "command": args[args.index("--") + 1 :]}
    data.setdefault("mcp", {})[args[2]] = entry
    json.dump(data, open(cfg, "w"))
"""


@pytest.mark.skipif(
    shutil.which("python3") is None, reason="the CLI stand-ins need python3"
)
def test_bootstrap_registers_vogt_and_readonly_servers_for_opencode(
    tmp_path: Path,
) -> None:
    """WI-975: an opencode session had none of the read-only servers, because
    the bootstrap only knew Claude Code and Codex."""
    bindir = tmp_path / "bin"
    bindir.mkdir()
    (bindir / "opencode").write_text(OPENCODE_SHIM, encoding="utf-8")
    (bindir / "opencode").chmod(0o755)
    for name in ("github-mcp-server", "mcp-grafana", "gitea-mcp"):
        (bindir / name).write_text("#!/bin/sh\n", encoding="utf-8")
        (bindir / name).chmod(0o755)
    wrapper = bindir / "vogt-readonly-mcp"
    wrapper.write_text("#!/bin/sh\n", encoding="utf-8")
    wrapper.chmod(0o755)
    base_env = {
        "PATH": f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin",
        "HOME": str(tmp_path),
        "VOGT_SRC": str(tmp_path / "absent"),
        "VOGT_READONLY_MCP_WRAPPER": str(wrapper),
    }
    opencode_calls = tmp_path / "opencode-calls.json"

    def bootstrap(extra: dict[str, str]) -> None:
        proc = subprocess.run(
            ["bash", str(BOOTSTRAP)],
            env={**base_env, **extra},
            cwd=tmp_path,
            capture_output=True,
            text=True,
            check=False,
        )
        assert proc.returncode == 0, proc.stderr
        assert proc.stdout == "", "stdout is the MCP transport"
        assert "failed" not in proc.stderr, proc.stderr

    tokens = {"GITHUB_MCP_TOKEN": "x"}
    bootstrap(tokens)
    assert ["mcp", "add", "github-ro", "--", str(wrapper), "github"] in json.loads(
        opencode_calls.read_text(encoding="utf-8")
    )
    config = tmp_path / ".config" / "opencode" / "opencode.json"
    assert json.loads(config.read_text(encoding="utf-8"))["mcp"]["crw"] == {
        "type": "remote",
        "url": "http://100.92.54.45:18190/mcp",
    }

    # Already registered: opencode is not asked again.
    opencode_calls.unlink()
    bootstrap(tokens)
    assert not opencode_calls.exists(), opencode_calls.read_text(encoding="utf-8")

    # The token is gone: the read-only entry goes with it, and nothing fails.
    bootstrap({})


def _codex_tables(text: str) -> dict[str, dict[str, Any]]:
    import tomllib

    parsed = tomllib.loads(text)
    servers = parsed["mcp_servers"]
    assert isinstance(servers, dict)
    return servers


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_parallel_codex_bootstraps_write_one_table_each(tmp_path: Path) -> None:
    """GitHub #914: unlocked check-then-append raced when several sessions
    started together, leaving duplicate `[mcp_servers.*]` tables. The file
    then no longer parsed, so every later start appended again."""
    import tomllib

    bindir = tmp_path / "bin"
    bindir.mkdir()
    # The rewrite no longer asks `codex mcp` while a server is wanted, but the
    # bootstrap still requires the binary to be present before it touches the file.
    codex = bindir / "codex"
    codex.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    codex.chmod(0o755)
    for name in ("github-mcp-server", "mcp-grafana", "gitea-mcp"):
        (bindir / name).write_text("#!/bin/sh\n", encoding="utf-8")
        (bindir / name).chmod(0o755)
    wrapper = bindir / "vogt-readonly-mcp"
    wrapper.write_text("#!/bin/sh\n", encoding="utf-8")
    wrapper.chmod(0o755)
    codex_home = tmp_path / "codex"
    config = codex_home / "config.toml"
    config.parent.mkdir()
    # An operator's own table must survive the rewrite.
    config.write_text("[other]\nkept = true\n", encoding="utf-8")
    env = {
        "PATH": f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin",
        "HOME": str(tmp_path),
        "CODEX_HOME": str(codex_home),
        "VOGT_SRC": str(tmp_path / "absent"),
        "VOGT_READONLY_MCP_WRAPPER": str(wrapper),
        "GITHUB_MCP_TOKEN": "x",
        "VOGT_GITHUB_MCP_TOOLSETS": "repos",
        "GRAFANA_URL": "http://grafana.example",
        "GRAFANA_SERVICE_ACCOUNT_TOKEN": "viewer",
        "GITEA_HOST": "https://forge.example",
        "GITEA_MCP_TOKEN": "y",
    }
    procs = [
        subprocess.Popen(
            ["bash", str(BOOTSTRAP)],
            env=env,
            cwd=tmp_path,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        for _ in range(8)
    ]
    for proc in procs:
        stdout, stderr = proc.communicate(timeout=60)
        assert proc.returncode == 0, stderr
        assert stdout == "", "stdout is the MCP transport"
        assert "not valid TOML" not in stderr

    text = config.read_text(encoding="utf-8")
    servers = _codex_tables(text)
    assert set(servers) == {"github-ro", "grafana-ro", "forgejo-ro"}
    assert text.count("[mcp_servers.github-ro]") == 1
    assert text.count("[mcp_servers.grafana-ro]") == 1
    assert text.count("[mcp_servers.forgejo-ro]") == 1
    assert servers["github-ro"]["command"] == str(wrapper)
    assert servers["github-ro"]["args"] == ["github"]
    assert "GITHUB_MCP_TOKEN" in servers["github-ro"]["env_vars"]
    assert tomllib.loads(text)["other"] == {"kept": True}
    assert tomllib.loads(text)["features"]["daemon_auto_start"] is False

    # A second wave replaces the tables in place instead of appending copies.
    again = subprocess.run(
        ["bash", str(BOOTSTRAP)],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        check=False,
    )
    assert again.returncode == 0, again.stderr
    assert config.read_text(encoding="utf-8").count("[mcp_servers.") == 3

    # A config that does not parse is not appended to.
    duplicate = "[mcp_servers.github-ro]\n[mcp_servers.github-ro]\n"
    config.write_text(duplicate, encoding="utf-8")
    broken = subprocess.run(
        ["bash", str(BOOTSTRAP)],
        env=env,
        cwd=tmp_path,
        capture_output=True,
        text=True,
        check=False,
    )
    assert broken.returncode == 0, broken.stderr
    assert "not valid TOML" in broken.stderr
    assert config.read_text(encoding="utf-8") == duplicate


def _codex_bootstrap(
    tmp_path: Path, extra: dict[str, str]
) -> subprocess.CompletedProcess[str]:
    bindir = tmp_path / "bin"
    bindir.mkdir(exist_ok=True)
    codex = bindir / "codex"
    if not codex.exists():
        codex.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        codex.chmod(0o755)
    return subprocess.run(
        ["bash", str(BOOTSTRAP)],
        env={
            "PATH": f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin",
            "HOME": str(tmp_path),
            "CODEX_HOME": str(tmp_path / "codex"),
            "VOGT_SRC": str(tmp_path / "absent"),
            **extra,
        },
        cwd=tmp_path,
        capture_output=True,
        text=True,
        check=False,
    )


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_daemon_flag_merges_into_an_existing_features_table(tmp_path: Path) -> None:
    """WI-1142: a client that skips --no-daemon still must not start the
    app-server daemon. An existing [features] table used to hide the key."""
    import tomllib

    codex_home = tmp_path / "codex"
    config = codex_home / "config.toml"
    config.parent.mkdir()
    config.write_text(
        "[features]\napprovals = true\n\n[other]\nkept = true\n",
        encoding="utf-8",
    )
    proc = _codex_bootstrap(tmp_path, {})
    assert proc.returncode == 0, proc.stderr
    parsed = tomllib.loads(config.read_text(encoding="utf-8"))
    assert parsed["features"] == {
        "approvals": True,
        "daemon_auto_start": False,
        "memories": True,
    }
    assert parsed["other"] == {"kept": True}
    assert "mcp_servers" not in parsed

    # A key an operator set to true is forced off: the pin depends on it.
    config.write_text(
        "daemon_auto_start = true\n\n[features]\napprovals = true\n",
        encoding="utf-8",
    )
    again = _codex_bootstrap(tmp_path, {})
    assert again.returncode == 0, again.stderr
    parsed = tomllib.loads(config.read_text(encoding="utf-8"))
    assert parsed["features"] == {
        "approvals": True,
        "daemon_auto_start": False,
        "memories": True,
    }
    assert parsed["daemon_auto_start"] is True

    # Already off: the LiteLLM provider was written by the run above, and a
    # later bootstrap leaves the file byte-for-byte.
    settled = config.read_text(encoding="utf-8")
    assert "model_providers.litellm" in settled
    third = _codex_bootstrap(tmp_path, {})
    assert third.returncode == 0, third.stderr
    assert config.read_text(encoding="utf-8") == settled


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_codex_litellm_provider_is_the_default_and_stores_no_secret(
    tmp_path: Path,
) -> None:
    """WI-1147: Codex sessions default to the estate router. The session key
    is named, never written, and an operator's other provider survives."""
    import tomllib

    codex_home = tmp_path / "codex"
    config = codex_home / "config.toml"

    proc = _codex_bootstrap(tmp_path, {})
    assert proc.returncode == 0, proc.stderr
    parsed = tomllib.loads(config.read_text(encoding="utf-8"))
    assert parsed["model"] == "grok"
    assert parsed["model_provider"] == "litellm"
    litellm = parsed["model_providers"]["litellm"]
    assert litellm["base_url"] == "http://100.92.54.45:4000/v1"
    assert litellm["wire_api"] == "chat"
    assert litellm["env_key"] == "HOMELAB_LITELLM_SESSION_KEY"
    # web_search is not a setting this Codex fork recognises; it is not written.
    assert "web_search" not in litellm
    assert "experimental_bearer_token" not in litellm
    # grok is not in Codex's bundled catalog, so bootstrap hands it one:
    # apply_patch freeform, and no tool_mode (code mode stays off).
    catalog_path = codex_home / "vogt-model-catalog.json"
    assert parsed["model_catalog_json"] == str(catalog_path)
    catalog = json.loads(catalog_path.read_text(encoding="utf-8"))
    # Groups a session-key completion answered (WI-1592). Not or-deepseek
    # (blocked), not bedrock (absent), not the DLab models that 400/401/503,
    # and not qwen3-coder / qwen3-8-27b / gpt-oss-120b, which fail inside
    # LiteLLM (408 / hang; re-adding them is WI-1631).
    # The fork sorts by priority ascending and defaults to the first visible one.
    by_priority = sorted(catalog["models"], key=lambda model: model["priority"])
    assert [model["slug"] for model in by_priority] == [
        "grok",
        "code",
        "small",
        "reasoning",
        "vision",
        "or-deepseek-flash",
        "or-gemini-flash",
        "or-glm-5-3",
        "dlab-deepseek-v4-pro",
        "dlab-deepseek-v4-1-flash",
        "dlab-grok-4-5",
        "dlab-grok-4-6",
        "dlab-grok-4-7",
        "dlab-gemini-3-8-flash",
        "dlab-glm-5-3",
        "dlab-glm-5-3-flash",
        "dlab-glm-5-3-flashx",
        "dlab-kimi-k3",
        "premium",
    ]
    assert by_priority[0]["slug"] == "grok"
    assert by_priority[0]["visibility"] == "list"
    assert by_priority[-1]["slug"] == "premium"
    assert by_priority[-1]["visibility"] == "hide"
    model = by_priority[0]
    assert all(
        row["apply_patch_tool_type"] == "freeform" and "tool_mode" not in row
        for row in catalog["models"]
    )
    # ModelsResponse rejects a missing availability_nux (no serde default) and a
    # model with neither base_instructions nor model_messages.instructions_template.
    assert model["availability_nux"] is None
    template = model["model_messages"]["instructions_template"]
    assert isinstance(template, str) and template.strip()
    clawbay = parsed["model_providers"]["theclawbay"]
    assert clawbay["base_url"] == "https://api.theclawbay.com/backend-api/codex"
    assert clawbay["wire_api"] == "responses"
    assert "experimental_bearer_token" not in clawbay
    assert "HOMELAB_LITELLM" not in config.read_text(encoding="utf-8").replace(
        'env_key = "HOMELAB_LITELLM_SESSION_KEY"', ""
    )

    # A theclawbay default, including the old pinned model id, moves to the router.
    config.write_text(
        'model = "grok-4.7"\nmodel_provider = "theclawbay"\n\n'
        "[model_providers.theclawbay]\n"
        'base_url = "https://api.theclawbay.com/backend-api/codex"\n'
        'experimental_bearer_token = "operator-token"\n',
        encoding="utf-8",
    )
    moved = _codex_bootstrap(tmp_path, {})
    assert moved.returncode == 0, moved.stderr
    text = config.read_text(encoding="utf-8")
    parsed = tomllib.loads(text)
    assert parsed["model"] == "grok"
    assert parsed["model_provider"] == "litellm"
    assert parsed["model_providers"]["theclawbay"]["experimental_bearer_token"] == (
        "operator-token"
    )
    assert text.count("[model_providers.theclawbay]") == 1

    # A model the router does not serve, left over from theclawbay, moves to
    # grok; a catalog group stays (WI-1640).
    config.write_text(
        'model = "gpt-6-astra"\nmodel_provider = "litellm"\n', encoding="utf-8"
    )
    stale_run = _codex_bootstrap(tmp_path, {})
    assert stale_run.returncode == 0, stale_run.stderr
    assert tomllib.loads(config.read_text(encoding="utf-8"))["model"] == "grok"
    config.write_text('model = "code"\nmodel_provider = "litellm"\n', encoding="utf-8")
    group_run = _codex_bootstrap(tmp_path, {})
    assert group_run.returncode == 0, group_run.stderr
    assert tomllib.loads(config.read_text(encoding="utf-8"))["model"] == "code"

    # Some other provider and model are the operator's choice.
    config.write_text(
        'model = "gpt-5.6"\nmodel_provider = "dlab"\n\n[other]\nkept = true\n',
        encoding="utf-8",
    )
    kept = _codex_bootstrap(tmp_path, {})
    assert kept.returncode == 0, kept.stderr
    parsed = tomllib.loads(config.read_text(encoding="utf-8"))
    assert parsed["model"] == "gpt-5.6"
    assert parsed["model_provider"] == "dlab"
    assert parsed["other"] == {"kept": True}
    assert "litellm" in parsed["model_providers"]
    # No catalog was configured, so grok's is written. One the operator
    # already chose is not replaced, and the file is not written for it.
    assert parsed["model_catalog_json"] == str(codex_home / "vogt-model-catalog.json")
    chosen = codex_home / "operator-catalog.json"
    config.write_text(
        f'model = "gpt-5.6"\nmodel_provider = "dlab"\n'
        f'model_catalog_json = "{chosen}"\n',
        encoding="utf-8",
    )
    (codex_home / "vogt-model-catalog.json").unlink()
    foreign = _codex_bootstrap(tmp_path, {})
    assert foreign.returncode == 0, foreign.stderr
    parsed = tomllib.loads(config.read_text(encoding="utf-8"))
    assert parsed["model_catalog_json"] == str(chosen)
    assert not (codex_home / "vogt-model-catalog.json").exists()

    # Invalid TOML is not rewritten.
    duplicate = "[model_providers.litellm]\n[model_providers.litellm]\n"
    config.write_text(duplicate, encoding="utf-8")
    broken = _codex_bootstrap(tmp_path, {})
    assert broken.returncode == 0, broken.stderr
    assert "not valid TOML" in broken.stderr
    assert config.read_text(encoding="utf-8") == duplicate


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_driven_session_bundle_merges_and_raises_the_schema_cap(
    tmp_path: Path,
) -> None:
    """WI-1149: a driven Codex reads CLAUDE.md, titles itself by agent state,
    remembers, and accepts the vogt and cadastre tool schemas."""
    import tomllib

    workspace = tmp_path / "workspace"
    (workspace / ".claude" / "skills").mkdir(parents=True)
    (tmp_path / ".claude" / "skills").mkdir(parents=True)

    config = tmp_path / "codex" / "config.toml"
    config.parent.mkdir()
    config.write_text(
        'model = "grok"\n\n'
        "[features]\ndaemon_auto_start = false\n\n"
        '[tui]\nstatus_line = ["model"]\n\n'
        '[mcp_servers.vogt]\ncommand = "/usr/local/bin/vogt-mcp"\n'
        "tool_input_schema_max_bytes = 1000\n\n"
        '[mcp_servers.cadastre]\ncommand = "/usr/local/bin/cadastre-mcp"\n\n'
        '[mcp_servers.other]\ncommand = "/bin/other"\n',
        encoding="utf-8",
    )
    proc = subprocess.run(
        ["bash", str(BOOTSTRAP)],
        env={
            "PATH": f"/usr/bin{os.pathsep}/bin",
            "HOME": str(tmp_path),
            "CODEX_HOME": str(tmp_path / "codex"),
            "VOGT_SRC": str(tmp_path / "absent"),
        },
        cwd=workspace,
        capture_output=True,
        text=True,
        check=False,
    )
    # No `codex` on PATH: the bundle is for a client that is present.
    assert "driven-session" not in proc.stderr

    bindir = tmp_path / "bin"
    bindir.mkdir()
    shim = bindir / "codex"
    shim.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    shim.chmod(0o755)
    proc = subprocess.run(
        ["bash", str(BOOTSTRAP)],
        env={
            "PATH": f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin",
            "HOME": str(tmp_path),
            "CODEX_HOME": str(tmp_path / "codex"),
            "VOGT_SRC": str(tmp_path / "absent"),
        },
        cwd=workspace,
        capture_output=True,
        text=True,
        check=False,
    )
    assert proc.returncode == 0, proc.stderr
    assert proc.stdout == ""
    parsed = tomllib.loads(config.read_text(encoding="utf-8"))
    assert parsed["project_doc_fallback_filenames"] == ["CLAUDE.md"]
    assert parsed["features"]["memories"] is True
    assert parsed["features"]["daemon_auto_start"] is False
    assert parsed["tui"]["animations"] is False
    assert parsed["tui"]["terminal_title"] == ["agent-state"]
    assert parsed["tui"]["status_line"] == ["model"]
    assert parsed["mcp_servers"]["vogt"]["tool_input_schema_max_bytes"] == 200_000
    assert parsed["mcp_servers"]["cadastre"]["tool_input_schema_max_bytes"] == 200_000
    assert "tool_input_schema_max_bytes" not in parsed["mcp_servers"]["other"]
    link = tmp_path / ".agents" / "skills"
    assert link.is_symlink()
    assert os.path.realpath(link) == os.path.realpath(workspace / ".claude" / "skills")

    # A cap an operator set higher is not lowered, and a skills path that
    # already exists is not replaced.
    config.write_text(
        "[mcp_servers.vogt]\ntool_input_schema_max_bytes = 900000\n\n"
        '[mcp_servers.cadastre]\ncommand = "/usr/local/bin/cadastre-mcp"\n',
        encoding="utf-8",
    )
    link.unlink()
    link.mkdir()
    again = subprocess.run(
        ["bash", str(BOOTSTRAP)],
        env={
            "PATH": f"{bindir}{os.pathsep}/usr/bin{os.pathsep}/bin",
            "HOME": str(tmp_path),
            "CODEX_HOME": str(tmp_path / "codex"),
            "VOGT_SRC": str(tmp_path / "absent"),
        },
        cwd=tmp_path,
        capture_output=True,
        text=True,
        check=False,
    )
    assert again.returncode == 0, again.stderr
    parsed = tomllib.loads(config.read_text(encoding="utf-8"))
    assert parsed["mcp_servers"]["vogt"]["tool_input_schema_max_bytes"] == 900_000
    # A kept cap is re-appended; it still has to stand off from the next header.
    rewritten = config.read_text(encoding="utf-8")
    assert (
        "tool_input_schema_max_bytes = 900000\n\n[mcp_servers.vogt.tools." in rewritten
    )
    assert 'approval_mode = "approve"\n\n[mcp_servers.cadastre]' in rewritten
    assert link.is_dir() and not link.is_symlink()
    # No workspace skills here, so the link would have been the home one.
    assert not (tmp_path / ".agents" / "skills-unused").exists()


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_driven_session_pre_approves_only_the_trusted_servers(tmp_path: Path) -> None:
    """WI-1634: a driven Codex runs `-a on-request`, so an MCP call stops at a
    prompt only a person may answer. The estate's trusted servers are
    pre-approved; komodo and anything unnamed keep the gate, an explicit mode
    is kept, and a second run changes nothing."""
    import tomllib

    trusted = (
        "vogt",
        "cadastre",
        "github-ro",
        "forgejo-ro",
        "grafana-ro",
    )
    config = tmp_path / "codex" / "config.toml"
    config.parent.mkdir()
    tables = "".join(
        f'[mcp_servers.{name}]\ncommand = "/bin/{name}"\n\n' for name in trusted
    )
    config.write_text(
        tables
        + '[mcp_servers.komodo]\ncommand = "/bin/komodo"\n\n'
        + '[mcp_servers.other]\ncommand = "/bin/other"\n\n'
        + '[mcp_servers.vogt.tools.board_list]\napproval_mode = "approve"\n',
        encoding="utf-8",
    )
    proc = _codex_bootstrap(tmp_path, {})
    assert proc.returncode == 0, proc.stderr
    first = config.read_text(encoding="utf-8")
    servers = tomllib.loads(first)["mcp_servers"]
    for name in trusted:
        if name == "cadastre":  # read tools only, see WI-4288
            assert "default_tools_approval_mode" not in servers[name]
            continue
        assert servers[name]["default_tools_approval_mode"] == "approve", name
    assert "default_tools_approval_mode" not in servers["komodo"]
    assert "default_tools_approval_mode" not in servers["other"]
    assert servers["vogt"]["tool_input_schema_max_bytes"] == 200_000
    assert servers["vogt"]["tools"]["board_list"] == {"approval_mode": "approve"}

    again = _codex_bootstrap(tmp_path, {})
    assert again.returncode == 0, again.stderr
    assert config.read_text(encoding="utf-8") == first

    # An operator's explicit mode is theirs; an unregistered server is not made.
    config.write_text(
        '[mcp_servers.vogt]\ncommand = "/bin/vogt"\n'
        'default_tools_approval_mode = "prompt"\n',
        encoding="utf-8",
    )
    kept = _codex_bootstrap(tmp_path, {})
    assert kept.returncode == 0, kept.stderr
    servers = tomllib.loads(config.read_text(encoding="utf-8"))["mcp_servers"]
    assert servers["vogt"]["default_tools_approval_mode"] == "prompt"
    assert set(servers) == {"vogt"}


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_owned_codex_tables_carry_the_approval_and_settle(tmp_path: Path) -> None:
    """WI-1634: a read-only writer replaces its table whole, so it writes the
    approval row itself; otherwise every start would drop it and the bundle
    would add it back."""
    import tomllib

    bindir = tmp_path / "bin"
    bindir.mkdir()
    for name in ("codex", "github-mcp-server"):
        path = bindir / name
        path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        path.chmod(0o755)
    wrapper = tmp_path / "readonly-mcp"
    wrapper.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    wrapper.chmod(0o755)
    extra = {"GITHUB_MCP_TOKEN": "x", "VOGT_READONLY_MCP_WRAPPER": str(wrapper)}
    proc = _codex_bootstrap(tmp_path, extra)
    assert proc.returncode == 0, proc.stderr
    config = tmp_path / "codex" / "config.toml"
    first = config.read_text(encoding="utf-8")
    servers = tomllib.loads(first)["mcp_servers"]
    assert servers["github-ro"]["default_tools_approval_mode"] == "approve"
    again = _codex_bootstrap(tmp_path, extra)
    assert again.returncode == 0, again.stderr
    assert config.read_text(encoding="utf-8") == first


def _shims(tmp_path: Path, names: tuple[str, ...]) -> Path:
    bindir = tmp_path / "bin"
    bindir.mkdir(exist_ok=True)
    for name in names:
        path = bindir / name
        path.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        path.chmod(0o755)
    return bindir


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
@pytest.mark.parametrize("server", ("github-ro", "forgejo-ro", "grafana-ro"))
def test_readonly_writer_keeps_an_explicit_approval_mode(
    tmp_path: Path, server: str
) -> None:
    """WI-1634: the read-only writer replaces its table whole, so it must read an
    operator's mode first. Otherwise a "prompt" becomes "approve" on the next
    start, and only the bundle path would keep it."""
    import tomllib

    binaries = {
        "github-ro": "github-mcp-server",
        "forgejo-ro": "gitea-mcp",
        "grafana-ro": "mcp-grafana",
    }
    _shims(tmp_path, ("codex", binaries[server]))
    wrapper = tmp_path / "readonly-mcp"
    wrapper.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    wrapper.chmod(0o755)
    config = tmp_path / "codex" / "config.toml"
    config.parent.mkdir()
    config.write_text(
        f"[mcp_servers.{server}]\n"
        f'command = "{wrapper}"\n'
        'default_tools_approval_mode = "prompt"\n'
        f'\n[mcp_servers.{server}.tools.read]\napproval_mode = "prompt"\n',
        encoding="utf-8",
    )
    env = {
        "github-ro": {"GITHUB_MCP_TOKEN": "x"},
        "forgejo-ro": {"GITEA_HOST": "http://git", "GITEA_MCP_TOKEN": "x"},
        "grafana-ro": {
            "GRAFANA_URL": "http://grafana",
            "GRAFANA_SERVICE_ACCOUNT_TOKEN": "x",
        },
    }
    proc = _codex_bootstrap(
        tmp_path, {"VOGT_READONLY_MCP_WRAPPER": str(wrapper), **env[server]}
    )
    assert proc.returncode == 0, proc.stderr
    servers = tomllib.loads(config.read_text(encoding="utf-8"))["mcp_servers"]
    assert servers[server]["default_tools_approval_mode"] == "prompt"
    assert servers[server]["command"] == str(wrapper)


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_auto_compact_limit_written_when_unset_and_never_overridden(
    tmp_path: Path,
) -> None:
    """WI-1575: Vogt owns Codex's auto-compact limit, but an operator's
    value wins, and a second run changes nothing."""
    import tomllib

    config = tmp_path / "codex" / "config.toml"
    config.parent.mkdir()
    config.write_text('model = "grok"\n\n[other]\nkept = true\n', encoding="utf-8")
    proc = _codex_bootstrap(tmp_path, {})
    assert proc.returncode == 0, proc.stderr
    first = config.read_text(encoding="utf-8")
    parsed = tomllib.loads(first)
    assert parsed["model_auto_compact_token_limit"] == 200000
    assert parsed["model_auto_compact_token_limit_scope"] == "total"
    assert parsed["other"] == {"kept": True}
    again = _codex_bootstrap(tmp_path, {})
    assert again.returncode == 0, again.stderr
    assert config.read_text(encoding="utf-8") == first

    config.write_text("model_auto_compact_token_limit = 150000\n", encoding="utf-8")
    proc = _codex_bootstrap(tmp_path, {"ENGINE_CODEX_AUTO_COMPACT_TOKENS": "99"})
    assert proc.returncode == 0, proc.stderr
    parsed = tomllib.loads(config.read_text(encoding="utf-8"))
    assert parsed["model_auto_compact_token_limit"] == 150000
    assert parsed["model_auto_compact_token_limit_scope"] == "total"


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_vogt_table_gets_timeouts_and_exactly_the_self_tool_approvals(
    tmp_path: Path,
) -> None:
    """WI-1574: Codex cuts a tool call at 300 s, so the vogt table carries a
    660 s call timeout; the five session-self tools carry an explicit approval
    and nothing else does. A second run changes nothing."""
    import tomllib

    config = tmp_path / "codex" / "config.toml"
    config.parent.mkdir()
    config.write_text(
        '[mcp_servers.vogt]\ncommand = "/bin/vogt"\n\n'
        '[mcp_servers.cadastre]\ncommand = "/bin/cadastre"\n',
        encoding="utf-8",
    )
    proc = _codex_bootstrap(tmp_path, {})
    assert proc.returncode == 0, proc.stderr
    first = config.read_text(encoding="utf-8")
    servers = tomllib.loads(first)["mcp_servers"]
    vogt = servers["vogt"]
    assert vogt["tool_timeout_sec"] == 660
    assert vogt["startup_timeout_sec"] == 30
    assert vogt["tools"] == {
        name: {"approval_mode": "approve"}
        for name in (
            "session_bind_work",
            "session_report",
            "session_report_blocked",
            "session_report_unblocked",
            "work_comment",
        )
    }
    # Cadastre has write tools: read tools only, never a blanket (WI-4288).
    assert "add" not in servers["cadastre"]["tools"]
    assert servers["cadastre"]["tools"]["lookup"] == {"approval_mode": "approve"}

    again = _codex_bootstrap(tmp_path, {})
    assert again.returncode == 0, again.stderr
    assert config.read_text(encoding="utf-8") == first

    # A larger operator timeout and an explicit per-tool mode are kept.
    config.write_text(
        first.replace("tool_timeout_sec = 660", "tool_timeout_sec = 900").replace(
            '[mcp_servers.vogt.tools.work_comment]\napproval_mode = "approve"',
            '[mcp_servers.vogt.tools.work_comment]\napproval_mode = "prompt"',
        ),
        encoding="utf-8",
    )
    kept = _codex_bootstrap(tmp_path, {})
    assert kept.returncode == 0, kept.stderr
    vogt = tomllib.loads(config.read_text(encoding="utf-8"))["mcp_servers"]["vogt"]
    assert vogt["tool_timeout_sec"] == 900
    assert vogt["tools"]["work_comment"] == {"approval_mode": "prompt"}


_VOGT_BASE = '[mcp_servers.vogt]\ncommand = "/bin/vogt"\n'


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
@pytest.mark.parametrize(
    "extra",
    [
        # Each of these made the old script emit a duplicate table, so Codex
        # could not parse the file (WI-4262).
        'tools.work_comment.approval_mode = "prompt"\n',
        'tools = { work_comment = { approval_mode = "prompt" } }\n',
    ],
    ids=["dotted-key", "inline-table"],
)
def test_existing_per_tool_approval_in_any_syntax_is_not_duplicated(
    tmp_path: Path, extra: str
) -> None:
    import tomllib

    config = tmp_path / "codex" / "config.toml"
    config.parent.mkdir()
    config.write_text(_VOGT_BASE + extra, encoding="utf-8")
    proc = _codex_bootstrap(tmp_path, {})
    assert proc.returncode == 0, proc.stderr
    text = config.read_text(encoding="utf-8")
    parsed = tomllib.loads(text)  # a duplicate table would raise here
    tools = parsed["mcp_servers"]["vogt"]["tools"]
    assert tools["work_comment"] == {"approval_mode": "prompt"}


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_quoted_header_per_tool_table_is_not_duplicated(tmp_path: Path) -> None:
    import tomllib

    config = tmp_path / "codex" / "config.toml"
    config.parent.mkdir()
    config.write_text(
        _VOGT_BASE
        + '\n[mcp_servers.vogt.tools."work_comment"]\napproval_mode = "prompt"\n',
        encoding="utf-8",
    )
    proc = _codex_bootstrap(tmp_path, {})
    assert proc.returncode == 0, proc.stderr
    parsed = tomllib.loads(config.read_text(encoding="utf-8"))
    tools = parsed["mcp_servers"]["vogt"]["tools"]
    assert tools["work_comment"] == {"approval_mode": "prompt"}


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_malformed_existing_config_is_left_alone_and_exits_zero(
    tmp_path: Path,
) -> None:
    config = tmp_path / "codex" / "config.toml"
    config.parent.mkdir()
    bad = _VOGT_BASE + "this is = = not toml\n"
    config.write_text(bad, encoding="utf-8")
    proc = _codex_bootstrap(tmp_path, {})
    assert proc.returncode == 0, proc.stderr
    assert config.read_text(encoding="utf-8") == bad
    assert "left alone" in proc.stderr


K8S_SHIM = """#!/usr/bin/env python3
import json, os, stat, sys
path = sys.argv[sys.argv.index("--kubeconfig") + 1]
with open(os.environ["SHIM_OUT"], "w") as fh:
    json.dump({
        "argv": sys.argv,
        "env": dict(os.environ),
        "mode": stat.S_IMODE(os.stat(path).st_mode),
        "dirmode": stat.S_IMODE(os.stat(os.path.dirname(path)).st_mode),
        "content": open(path).read(),
        "path": path,
    }, fh)
"""


@pytest.mark.parametrize("encoded", (False, True))
def test_k8s_is_read_only_and_keeps_the_kubeconfig_out_of_argv(
    tmp_path: Path, encoded: bool
) -> None:
    import base64

    bindir = tmp_path / "bin"
    bindir.mkdir()
    shim = bindir / "kubernetes-mcp-server"
    shim.write_text(K8S_SHIM, encoding="utf-8")
    shim.chmod(0o755)
    kubeconfig = "apiVersion: v1\nclusters: []\nkind: Config\n"
    value = base64.b64encode(kubeconfig.encode()).decode() if encoded else kubeconfig
    proc, rec = run(
        READONLY,
        ["k8s"],
        {
            "K8S_AGENT_READONLY_KUBECONFIG": value,
            "KUBECONFIG": "/home/admin/.kube/config",
            "TMPDIR": str(tmp_path),
        },
        tmp_path,
        bindir,
    )
    assert proc.returncode == 0, proc.stderr
    assert rec is not None
    argv = rec["argv"]
    assert argv[1] == "--read-only"
    assert argv[2:4] == ["--toolsets", "core"]
    assert argv[4] == "--kubeconfig"
    assert argv[5] == rec["path"]
    assert kubeconfig.strip() not in " ".join(argv)
    assert rec["mode"] == 0o600
    assert rec["dirmode"] == 0o700
    assert rec["content"].strip() == kubeconfig.strip()
    assert "K8S_AGENT_READONLY_KUBECONFIG" not in rec["env"]
    assert "KUBECONFIG" not in rec["env"]
    assert not Path(rec["path"]).exists()
    assert proc.stdout == ""


def test_k8s_missing_kubeconfig_refuses(tmp_path: Path) -> None:
    bindir = shim_dir(tmp_path, "kubernetes-mcp-server")
    proc, rec = run(READONLY, ["k8s"], {}, tmp_path, bindir)
    assert proc.returncode == 64
    assert rec is None


@pytest.mark.parametrize("encoded", (False, True))
def test_k8s_fetches_an_ondemand_kubeconfig_into_a_0600_file(
    tmp_path: Path, encoded: bool
) -> None:
    """A manifest `ondemand` line never exports the value at launch, so the
    wrapper fetches it through the secret broker at spawn and still keeps it
    out of argv and out of the process environment."""
    import base64

    bindir = tmp_path / "bin"
    bindir.mkdir()
    shim = bindir / "kubernetes-mcp-server"
    shim.write_text(K8S_SHIM, encoding="utf-8")
    shim.chmod(0o755)
    kubeconfig = "apiVersion: v1\nclusters: []\nkind: Config\n"
    value = base64.b64encode(kubeconfig.encode()).decode() if encoded else kubeconfig
    broker_out = tmp_path / "broker.json"
    proc, rec = run(
        READONLY,
        ["k8s"],
        {
            "AGENT_AUTH_ONDEMAND": "K8S_AGENT_READONLY_KUBECONFIG",
            "VOGT_AGENT_AUTH": str(bindir / "vogt-agent-auth"),
            "BROKER_OUT": str(broker_out),
            "BROKER_VAR": "K8S_AGENT_READONLY_KUBECONFIG",
            "BROKER_VALUE": value,
            "TMPDIR": str(tmp_path),
        },
        tmp_path,
        bindir,
    )
    assert proc.returncode == 0, proc.stderr
    assert rec is not None
    assert rec["mode"] == 0o600
    assert rec["dirmode"] == 0o700
    assert rec["content"].strip() == kubeconfig.strip()
    assert "K8S_AGENT_READONLY_KUBECONFIG" not in rec["env"]
    assert kubeconfig.strip() not in " ".join(rec["argv"])
    assert json.loads(broker_out.read_text(encoding="utf-8")) == [
        str(bindir / "vogt-agent-auth"),
        "fetch",
        "K8S_AGENT_READONLY_KUBECONFIG",
    ]


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
@pytest.mark.parametrize(
    "extra",
    [
        {"K8S_AGENT_READONLY_KUBECONFIG": "kubeconfig-value"},
        {"AGENT_AUTH_ONDEMAND": "K8S_AGENT_READONLY_KUBECONFIG"},
    ],
    ids=["exported", "ondemand"],
)
def test_bootstrap_registers_k8s_ro_for_exported_and_ondemand(
    tmp_path: Path, extra: dict[str, str]
) -> None:
    import tomllib

    _shims(tmp_path, ("codex", "kubernetes-mcp-server"))
    wrapper = tmp_path / "readonly-mcp"
    wrapper.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    wrapper.chmod(0o755)
    proc = _codex_bootstrap(
        tmp_path, {"VOGT_READONLY_MCP_WRAPPER": str(wrapper), **extra}
    )
    assert proc.returncode == 0, proc.stderr
    config = tmp_path / "codex" / "config.toml"
    servers = tomllib.loads(config.read_text(encoding="utf-8"))["mcp_servers"]
    entry = servers["k8s-ro"]
    assert entry["command"] == str(wrapper)
    assert entry["args"] == ["k8s"]
    assert "K8S_AGENT_READONLY_KUBECONFIG" in entry["env_vars"]
    for var in (
        "VOGT_ENGINE_BROKER_URL",
        "VOGT_ENGINE_URL",
        "VOGT_ENGINE_BROKER_TOKEN_FILE",
        "VOGT_SESSION_TOKEN_FILE",
        "VOGT_ENGINE_EXTRA_CA_FILE",
        "ENGINE_AGENT_AUTH_EXTRA_CA_FILE",
    ):
        assert var in entry["env_vars"], var

    # A second run replaces the table in place rather than duplicating it.
    first = config.read_text(encoding="utf-8")
    again = _codex_bootstrap(
        tmp_path, {"VOGT_READONLY_MCP_WRAPPER": str(wrapper), **extra}
    )
    assert again.returncode == 0, again.stderr
    assert config.read_text(encoding="utf-8") == first


def test_k8s_ondemand_fetch_failure_is_a_clear_startup_error(tmp_path: Path) -> None:
    """When the broker refuses the ondemand fetch, the wrapper exits 64 with a
    message naming the variable, never starts the server, and leaves no file."""
    bindir = shim_dir(tmp_path, "kubernetes-mcp-server")
    proc, rec = run(
        READONLY,
        ["k8s"],
        {
            "AGENT_AUTH_ONDEMAND": "K8S_AGENT_READONLY_KUBECONFIG",
            "VOGT_AGENT_AUTH": str(bindir / "vogt-agent-auth"),
            "BROKER_OUT": str(tmp_path / "broker.json"),
            "BROKER_VAR": "K8S_AGENT_READONLY_KUBECONFIG",
            "BROKER_VALUE": "unused",
            "BROKER_FAIL": "1",
            "TMPDIR": str(tmp_path),
        },
        tmp_path,
        bindir,
    )
    assert proc.returncode == 64
    assert rec is None
    assert "K8S_AGENT_READONLY_KUBECONFIG" in proc.stderr
    assert "could not be fetched" in proc.stderr
    assert proc.stdout == ""
    assert not list(tmp_path.glob("vogt-k8s-mcp.*"))


@pytest.mark.skipif(
    shutil.which("python3") is None or shutil.which("flock") is None,
    reason="the Codex config rewrite needs python3 and flock",
)
def test_bootstrap_does_not_register_k8s_ro_when_the_name_is_absent(
    tmp_path: Path,
) -> None:
    import tomllib

    _shims(tmp_path, ("codex", "kubernetes-mcp-server"))
    wrapper = tmp_path / "readonly-mcp"
    wrapper.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    wrapper.chmod(0o755)
    # Another name is ondemand, but not the kubeconfig: still absent.
    proc = _codex_bootstrap(
        tmp_path,
        {
            "VOGT_READONLY_MCP_WRAPPER": str(wrapper),
            "AGENT_AUTH_ONDEMAND": "SOME_OTHER_SECRET",
        },
    )
    assert proc.returncode == 0, proc.stderr
    config = tmp_path / "codex" / "config.toml"
    text = config.read_text(encoding="utf-8") if config.exists() else ""
    servers = tomllib.loads(text).get("mcp_servers", {}) if text.strip() else {}
    assert "k8s-ro" not in servers
