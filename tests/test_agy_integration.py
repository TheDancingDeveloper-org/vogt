"""Antigravity (`agy`) support scripts, driven through the real scripts (WI-4967).

The policy-hook adapter, the hooks.json installer, the MCP config written by
`mcp-bootstrap.sh`, and the `manifest-tarball` kind of `vogt-agent-cli-install`.
Everything is offline: the engine is a local HTTP stand-in, `curl` and `agy`
are shims, and no agy binary is run.
"""

from __future__ import annotations

import hashlib
import json
import shutil
import subprocess
import tarfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
DEPLOY = REPO_ROOT / "engine" / "deploy"
HOOK = DEPLOY / "policy-hook.sh"
BOOTSTRAP = DEPLOY / "mcp-bootstrap.sh"
INSTALL = DEPLOY / "agent-cli-install.sh"
VERSIONS = REPO_ROOT / "engine" / "agent-versions.env"

pytestmark = pytest.mark.skipif(
    not (HOOK.is_file() and BOOTSTRAP.is_file() and INSTALL.is_file())
    or any(shutil.which(t) is None for t in ("bash", "python3", "jq", "flock", "curl")),
    reason="needs engine/deploy (absent in core-alone job), bash, jq, flock, curl",
)

BASE_PATH = "/usr/bin:/bin"


def _sh(
    script: Path, args: list[str], env: dict[str, str], stdin: str = ""
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["bash", str(script), *args],
        input=stdin,
        capture_output=True,
        text=True,
        env=env,
        timeout=60,
        check=False,
    )


def _agy_payload(name: str, args: dict[str, object]) -> str:
    return json.dumps(
        {
            "conversationId": "c1",
            "cwd": "/w",
            "toolCall": {"id": "1", "name": name, "args": args},
        }
    )


class _Broker:
    def __init__(self, decision: str, reason: str = "") -> None:
        self.requests: list[dict[str, object]] = []
        broker = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                broker.requests.append(json.loads(body))
                out = json.dumps({"decision": decision, "reason": reason}).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(out)))
                self.end_headers()
                self.wfile.write(out)

            def log_message(self, format: str, *args: object) -> None:
                return

        self._server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        threading.Thread(target=self._server.serve_forever, daemon=True).start()

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self._server.server_address[1]}"

    def close(self) -> None:
        self._server.shutdown()


def _hook_env(tmp_path: Path, broker: _Broker | None) -> dict[str, str]:
    env = {"PATH": BASE_PATH, "HOME": str(tmp_path)}
    if broker is not None:
        env["VOGT_ENGINE_BROKER_URL"] = broker.url
        env["VOGT_ENGINE_BROKER_TOKEN"] = "t"
    return env


def test_agy_allows_a_tool_that_is_not_a_shell(tmp_path: Path) -> None:
    result = _sh(
        HOOK,
        ["agy"],
        _hook_env(tmp_path, None),
        _agy_payload("view_file", {"AbsolutePath": "/x"}),
    )
    assert result.stdout.strip() == ""
    assert result.returncode == 0


def test_agy_allows_a_harmless_command_without_asking_the_engine(
    tmp_path: Path,
) -> None:
    broker = _Broker("deny", "should not be asked")
    try:
        result = _sh(
            HOOK,
            ["agy"],
            _hook_env(tmp_path, broker),
            _agy_payload("run_command", {"CommandLine": "ls -la"}),
        )
    finally:
        broker.close()
    assert result.stdout.strip() == ""
    assert broker.requests == []


def test_agy_deny_carries_the_engines_reason_and_the_translated_command(
    tmp_path: Path,
) -> None:
    broker = _Broker("deny", "no hard resets")
    try:
        result = _sh(
            HOOK,
            ["agy"],
            _hook_env(tmp_path, broker),
            _agy_payload(
                "run_command", {"CommandLine": "git reset --hard", "Cwd": "sub"}
            ),
        )
    finally:
        broker.close()
    assert result.returncode == 0
    assert json.loads(result.stdout) == {"decision": "deny", "reason": "no hard resets"}
    assert broker.requests[0]["tool_name"] == "Bash"
    assert broker.requests[0]["tool_input"] == {"command": "git reset --hard"}
    assert broker.requests[0]["cwd"] == "/w/sub"


def test_agy_pass_from_the_engine_prints_no_allow_decision(tmp_path: Path) -> None:
    # A pass must leave agy's own permission prompt in place: no "allow".
    broker = _Broker("allow")
    try:
        result = _sh(
            HOOK,
            ["agy"],
            _hook_env(tmp_path, broker),
            _agy_payload("run_command", {"CommandLine": "git status"}),
        )
    finally:
        broker.close()
    assert result.returncode == 0
    assert result.stdout.strip() == ""
    assert "allow" not in result.stdout
    assert len(broker.requests) == 1


@pytest.mark.parametrize(
    "payload",
    ["not json", "[]", json.dumps({"cwd": "/w"}), _agy_payload("run_command", {})],
)
def test_agy_fails_closed_on_a_payload_it_cannot_read(
    tmp_path: Path, payload: str
) -> None:
    result = _sh(HOOK, ["agy"], _hook_env(tmp_path, None), payload)
    assert json.loads(result.stdout)["decision"] == "deny"


def test_agy_fails_closed_when_the_engine_is_unreachable(tmp_path: Path) -> None:
    env = _hook_env(tmp_path, None)
    env["VOGT_ENGINE_BROKER_URL"] = "http://127.0.0.1:9"
    env["VOGT_ENGINE_BROKER_TOKEN"] = "t"
    result = _sh(
        HOOK,
        ["agy"],
        env,
        _agy_payload("run_command", {"CommandLine": "git push --force"}),
    )
    assert json.loads(result.stdout)["decision"] == "deny"


def test_install_policy_agy_writes_once_and_keeps_other_entries(tmp_path: Path) -> None:
    hooks = tmp_path / ".gemini" / "config" / "hooks.json"
    hooks.parent.mkdir(parents=True)
    hooks.write_text(json.dumps({"mine": {"PreToolUse": []}}))
    env = _hook_env(tmp_path, None)
    for _ in range(2):
        assert _sh(HOOK, ["install-policy-agy"], env).returncode == 0
    data = json.loads(hooks.read_text())
    assert data["mine"] == {"PreToolUse": []}
    group = data["vogt-policy"]["PreToolUse"]
    assert len(group) == 1 and group[0]["matcher"] == "*"
    assert group[0]["hooks"][0]["command"].endswith("policy-hook.sh agy")
    assert (hooks.stat().st_mode & 0o777) == 0o600


def test_install_policy_agy_leaves_a_file_that_is_not_an_object(tmp_path: Path) -> None:
    hooks = tmp_path / "hooks.json"
    hooks.write_text("[1]")
    assert (
        _sh(
            HOOK, ["install-policy-agy", str(hooks)], _hook_env(tmp_path, None)
        ).returncode
        == 0
    )
    assert hooks.read_text() == "[1]"


def _bootstrap(tmp_path: Path, extra: dict[str, str] | None = None) -> Path:
    bin_dir = tmp_path / "bin"
    bin_dir.mkdir(exist_ok=True)
    shim = bin_dir / "agy"
    shim.write_text("#!/bin/sh\nexit 0\n")
    shim.chmod(0o755)
    env = {
        "PATH": f"{bin_dir}:{BASE_PATH}",
        "HOME": str(tmp_path / "home"),
        **(extra or {}),
    }
    (tmp_path / "home").mkdir(exist_ok=True)
    subprocess.run(
        ["bash", str(BOOTSTRAP)],
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    return tmp_path / "home" / ".gemini" / "config" / "mcp_config.json"


def test_bootstrap_registers_vogt_for_agy_without_a_token(tmp_path: Path) -> None:
    config = _bootstrap(tmp_path)
    servers = json.loads(config.read_text())["mcpServers"]
    assert servers["vogt"] == {"command": "/usr/local/bin/vogt-mcp", "args": []}
    assert "cadastre" not in servers
    assert (config.stat().st_mode & 0o777) == 0o600


def test_bootstrap_adds_and_drops_cadastre_and_keeps_foreign_entries(
    tmp_path: Path,
) -> None:
    config = _bootstrap(tmp_path)
    config.write_text(
        json.dumps({"mcpServers": {"mine": {"command": "x"}}, "other": 1})
    )
    _bootstrap(
        tmp_path,
        {"CADASTRE_MCP_URL": "http://c", "CADASTRE_HTTP_TOKEN": "secret-value"},
    )
    text = config.read_text()
    data = json.loads(text)
    assert data["other"] == 1 and data["mcpServers"]["mine"] == {"command": "x"}
    assert data["mcpServers"]["cadastre"]["command"] == "/usr/local/bin/cadastre-mcp"
    assert "secret-value" not in text
    _bootstrap(tmp_path)
    assert "cadastre" not in json.loads(config.read_text())["mcpServers"]


def test_bootstrap_leaves_a_config_that_is_not_an_object(tmp_path: Path) -> None:
    config = _bootstrap(tmp_path)
    config.write_text("[1]")
    _bootstrap(tmp_path)
    assert config.read_text() == "[1]"


def test_pin_in_agent_versions_env_is_complete() -> None:
    values = dict(
        line.split("=", 1)
        for line in VERSIONS.read_text().splitlines()
        if line.startswith("VOGT_AGY_")
    )
    assert values["VOGT_AGY_VERSION"]
    for arch in ("AMD64", "ARM64"):
        assert values[f"VOGT_AGY_URL_LINUX_{arch}"].startswith("https://")
        assert len(values[f"VOGT_AGY_SHA512_LINUX_{arch}"]) == 128


def _installer_env(tmp_path: Path, sha512: str, tarball: Path) -> dict[str, str]:
    bin_dir = tmp_path / "shimbin"
    bin_dir.mkdir(exist_ok=True)
    curl = bin_dir / "curl"
    curl.write_text(
        '#!/bin/sh\nwhile [ $# -gt 0 ]; do [ "$1" = -o ] && out=$2; shift; done\n'
        f'cp {tarball} "$out"\n'
    )
    curl.chmod(0o755)
    (tmp_path / "tools").write_text(
        "agy\thttps://x/manifests\tagy\tVOGT_AGY_VERSION\tmanifest-tarball\n"
    )
    (tmp_path / "baked").write_text("")
    (tmp_path / "pins.env").write_text(
        "VOGT_AGY_VERSION=1.5.20\n"
        f"VOGT_AGY_URL_LINUX_AMD64=https://x/a.tgz\nVOGT_AGY_SHA512_LINUX_AMD64={sha512}\n"
        f"VOGT_AGY_URL_LINUX_ARM64=https://x/a.tgz\nVOGT_AGY_SHA512_LINUX_ARM64={sha512}\n"
    )
    return {
        "PATH": f"{bin_dir}:{BASE_PATH}",
        "HOME": str(tmp_path),
        "VOGT_AGENT_CLI_ROOT": str(tmp_path / "root"),
        "VOGT_AGENT_CLI_BAKED_MANIFEST": str(tmp_path / "baked"),
        "VOGT_AGENT_CLI_TOOLS": str(tmp_path / "tools"),
        "VOGT_AGENT_VERSIONS_ENV": str(tmp_path / "pins.env"),
    }


def _tarball(tmp_path: Path) -> tuple[Path, str]:
    src = tmp_path / "src"
    src.mkdir()
    exe = src / "antigravity"
    exe.write_text('#!/bin/sh\necho "agy 1.5.20"\n')
    exe.chmod(0o755)
    tar = tmp_path / "a.tar.gz"
    with tarfile.open(tar, "w:gz") as handle:
        handle.add(exe, arcname="antigravity")
    return tar, hashlib.sha512(tar.read_bytes()).hexdigest()


def test_installer_installs_a_tarball_that_matches_its_sha512(tmp_path: Path) -> None:
    tar, digest = _tarball(tmp_path)
    env = _installer_env(tmp_path, digest, tar)
    result = _sh(INSTALL, ["agy", "1.5.20"], env)
    assert result.returncode == 0, result.stderr
    agy = tmp_path / "root" / "bin" / "agy"
    assert (
        subprocess.run(
            [str(agy), "--version"], capture_output=True, text=True, check=False
        ).stdout.strip()
        == "agy 1.5.20"
    )
    assert (tmp_path / "root" / "manifest").read_text().strip() == "agy=1.5.20"


def test_installer_refuses_a_tarball_that_does_not_match_and_installs_nothing(
    tmp_path: Path,
) -> None:
    tar, digest = _tarball(tmp_path)
    wrong = ("0" if digest[0] != "0" else "1") + digest[1:]
    env = _installer_env(tmp_path, wrong, tar)
    result = _sh(INSTALL, ["agy", "1.5.20"], env)
    assert result.returncode == 1
    assert "sha512" in result.stderr
    assert not (tmp_path / "root" / "agy" / "current").exists()
    assert not (tmp_path / "root" / "bin" / "agy").exists()


def test_the_images_turn_the_updater_off_with_true_not_one() -> None:
    for name in ("Dockerfile", "Dockerfile.pod", "Dockerfile.estate"):
        text = (REPO_ROOT / "engine" / name).read_text()
        assert "ENV AGY_CLI_DISABLE_AUTO_UPDATE=true\n" in text, name
        assert "AGY_CLI_DISABLE_AUTO_UPDATE=1" not in text, name
        assert "sha512sum -c" in text, name
