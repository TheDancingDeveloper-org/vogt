"""`agy-profile`: a HOME per Antigravity CLI account, file token storage.

Offline: a shim stands in for `agy`, so the tests never run the real binary.
"""

from __future__ import annotations

import json
import os
import shutil
import stat
import subprocess
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "engine" / "deploy" / "agy-profile.sh"

pytestmark = pytest.mark.skipif(
    not SCRIPT.is_file()
    or shutil.which("bash") is None
    or shutil.which("python3") is None,
    reason="needs engine/deploy, bash and python3",
)

TOKEN_REL = ".gemini/antigravity-cli/antigravity-oauth-token"


@pytest.fixture
def env(tmp_path: Path) -> dict[str, str]:
    shim = tmp_path / "agy-shim"
    shim.write_text(
        '#!/bin/sh\nprintf "HOME=%s\\nFILE=%s\\nUPDATE=%s\\n" '
        '"$HOME" "$AGY_CLI_FORCE_FILE_TOKEN_STORAGE" "$AGY_CLI_DISABLE_AUTO_UPDATE"\n'
    )
    shim.chmod(0o755)
    return {
        **os.environ,
        "HOME": str(tmp_path / "home"),
        "AGY_ACCOUNTS_ROOT": str(tmp_path / "accounts"),
        "AGY_PROFILE_BIN": str(shim),
    }


def run(env: dict[str, str], *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["bash", str(SCRIPT), *args],
        env=env,
        capture_output=True,
        text=True,
        check=False,
    )


def profile(env: dict[str, str], name: str) -> Path:
    return Path(env["AGY_ACCOUNTS_ROOT"]) / name


def test_prepare_seeds_onboarding_and_trust(env: dict[str, str]) -> None:
    result = run(env, "prepare", "work", "--trust", "/work/a")
    assert result.returncode == 0, result.stderr
    state = profile(env, "work") / ".gemini/antigravity-cli"
    onboarding = json.loads((state / "cache/onboarding.json").read_text())
    assert onboarding == {
        "onboardingComplete": True,
        "consumerOnboardingComplete": True,
    }
    settings = json.loads((state / "settings.json").read_text())
    assert settings["trustedWorkspaces"] == ["/work/a"]
    assert "telemetry" not in json.dumps(settings).lower()
    # Owner-only. Only the permission bits: GNU chmod keeps a directory's
    # setgid bit, which a setgid parent (CI runner work dirs) passes down.
    assert stat.S_IMODE(profile(env, "work").stat().st_mode) & 0o777 == 0o700
    assert "login: none yet" in result.stdout


def test_prepare_is_idempotent_and_keeps_existing_state(env: dict[str, str]) -> None:
    run(env, "prepare", "work", "--trust", "/work/a")
    settings_path = profile(env, "work") / ".gemini/antigravity-cli/settings.json"
    data = json.loads(settings_path.read_text())
    data["theme"] = "dark"
    settings_path.write_text(json.dumps(data))
    again = run(env, "prepare", "work", "--trust", "/work/a", "--trust", "/work/b")
    assert again.returncode == 0
    data = json.loads(settings_path.read_text())
    assert data["theme"] == "dark"
    assert data["trustedWorkspaces"] == ["/work/a", "/work/b"]


def test_prepare_never_touches_the_token(env: dict[str, str]) -> None:
    token = profile(env, "work") / TOKEN_REL
    token.parent.mkdir(parents=True)
    token.write_text("secret")
    token.chmod(0o600)
    run(env, "prepare", "work")
    assert token.read_text() == "secret"


def test_check_reports_login_state_and_mode(env: dict[str, str]) -> None:
    run(env, "prepare", "work")
    assert run(env, "check", "work").returncode == 1
    token = profile(env, "work") / TOKEN_REL
    token.write_text("x")
    token.chmod(0o644)
    result = run(env, "check", "work")
    assert result.returncode == 1 and "not 600" in result.stderr
    token.chmod(0o600)
    assert run(env, "check", "work").returncode == 0


def test_list_shows_only_profiles(env: dict[str, str]) -> None:
    run(env, "prepare", "a")
    run(env, "prepare", "b")
    (Path(env["AGY_ACCOUNTS_ROOT"]) / "stray").mkdir()
    token = profile(env, "b") / TOKEN_REL
    token.write_text("x")
    token.chmod(0o600)
    rows = [line.split("\t") for line in run(env, "list").stdout.splitlines()]
    assert [(r[0], r[2]) for r in rows] == [("a", "no-login"), ("b", "logged-in")]


def test_env_sets_home_file_storage_and_updater_off(env: dict[str, str]) -> None:
    out = run(env, "env", "work").stdout
    assert f"export HOME={profile(env, 'work')}" in out
    assert "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1" in out
    assert "AGY_CLI_DISABLE_AUTO_UPDATE=true" in out


def test_login_runs_agy_in_the_profile_home(env: dict[str, str]) -> None:
    run(env, "prepare", "work")
    result = run(env, "login", "work")
    assert result.returncode == 0, result.stderr
    assert f"HOME={profile(env, 'work')}" in result.stdout
    assert "FILE=1" in result.stdout and "UPDATE=true" in result.stdout


def test_login_needs_a_prepared_profile(env: dict[str, str]) -> None:
    assert run(env, "login", "nope").returncode == 1


@pytest.mark.parametrize("bad", ["", "Up", "../x", "-x"])
def test_invalid_names_are_refused(env: dict[str, str], bad: str) -> None:
    assert run(env, "path", bad).returncode == 1
