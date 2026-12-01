"""Session images must ship the same guarded Codex as the stack image."""

from pathlib import Path

import pytest

ENGINE = Path(__file__).resolve().parents[1] / "engine"

pytestmark = pytest.mark.skipif(
    not ENGINE.is_dir(),
    reason="needs engine/ (absent in the core-alone job)",
)


def test_session_image_uses_the_stack_codex_policy_and_pins() -> None:
    dockerfile = (ENGINE / "Dockerfile.pod").read_text()
    assert "@openai/codex" not in dockerfile
    assert (
        "COPY agent-versions.env /usr/local/share/vogt/agent-versions.env" in dockerfile
    )
    assert "fork-${VOGT_CODEX_SHA}/${asset}" in dockerfile
    assert 'echo "$codex_sum  /tmp/${target}/codex" | sha256sum -c -' in dockerfile
    assert "deploy/codex-full-access.sh /usr/local/bin/codex" in dockerfile
    assert (
        "deploy/driven-session-codex-requirements.toml /etc/codex/requirements.toml"
        in dockerfile
    )
    assert "klaudia" not in dockerfile.lower()


def test_session_image_installs_the_pinned_agent_clis_with_version_guards() -> None:
    """WI-4130: the pod image carries claude and opencode at the repo pins.

    The pins come from `agent-versions.env`, the same file the stack image
    reads, so the two images cannot drift apart. The `--version` guards are
    the stack image's: an npm install that resolves but leaves a stub must
    fail the build instead of producing a pod whose CLI cannot start.
    """
    dockerfile = (ENGINE / "Dockerfile.pod").read_text()
    assert ". /usr/local/share/vogt/agent-versions.env" in dockerfile
    assert "ARG CLAUDE_CODE_VERSION=" not in dockerfile
    assert "ARG OPENCODE_VERSION=" not in dockerfile
    assert '"@anthropic-ai/claude-code@${claude_code_version}"' in dockerfile
    assert '"opencode-ai@${opencode_version}"' in dockerfile
    assert "/usr/local/bin/claude --version" in dockerfile
    assert "/usr/local/bin/opencode --version" in dockerfile
    assert dockerfile.index("COPY agent-versions.env") < dockerfile.index(
        '"@anthropic-ai/claude-code@${claude_code_version}"'
    ), "the pins must be copied before the install reads them"


def test_session_image_codex_wires_the_shared_policy_hook() -> None:
    """The Codex launch spec runs the same policy hook a Claude session does.

    Codex reads `/etc/codex/requirements.toml` and no flag can point it
    elsewhere, so the image copy is the launch spec (WI-3755). A missing or
    rewritten hook refuses the launch in `engine/session-agent/src/
    codex_policy.rs`; this test keeps the shipped file and the image copy of
    the program from drifting apart.
    """
    requirements = (
        ENGINE / "deploy" / "driven-session-codex-requirements.toml"
    ).read_text()
    assert "[features]\nhooks = true" in requirements
    assert requirements.count('command = "/usr/local/bin/vogt-policy-hook codex"') == 2
    assert requirements.count("\nfailClosed = true") == 2
    matcher = 'matcher = "^(Bash|shell|exec_command|write_stdin|apply_patch)$"'
    assert matcher in requirements
    dockerfile = (ENGINE / "Dockerfile.pod").read_text()
    assert "deploy/policy-hook.sh /usr/local/bin/vogt-policy-hook" in dockerfile


def test_session_image_installs_pinned_go_toolchain_and_safe_defaults() -> None:
    """WI-5046: session pods carry Go (pinned via agent-versions.env),
    golangci-lint, private /cache paths, GOTOOLCHAIN=local and GOMAXPROCS=2.
    """
    dockerfile = (ENGINE / "Dockerfile.pod").read_text()
    versions = (ENGINE / "agent-versions.env").read_text()
    go_version = next(
        (
            line.split("=", 1)[1].strip()
            for line in versions.splitlines()
            if line.startswith("VOGT_GO_VERSION=")
        ),
        "",
    )
    assert tuple(int(p) for p in go_version.split(".")) >= (1, 27, 4), go_version
    assert "VOGT_GO_SHA256_LINUX_AMD64=" in versions
    assert "VOGT_GO_SHA256_LINUX_ARM64=" in versions
    for expected in (
        "GOPATH=/cache/go",
        "GOMODCACHE=/cache/go/pkg/mod",
        "GOTMPDIR=/cache/go/tmp",
        "GOCACHE=/cache/go-build",
        "GOLANGCI_LINT_CACHE=/cache/golangci-lint",
        "GOTOOLCHAIN=local",
        "GOMAXPROCS=2",
        'go_version="$VOGT_GO_VERSION"',
        'echo "$go_sum  /tmp/go.tar.gz" | sha256sum -c -',
        "ln -sfn /usr/local/go/bin/go /usr/local/bin/go",
        "ln -sfn /usr/local/go/bin/gofmt /usr/local/bin/gofmt",
        'go version | grep -qF "go${go_version} "',
        "ARG GOLANGCI_LINT_VERSION=",
        'echo "$gl_sum  /tmp/golangci-lint.tar.gz" | sha256sum -c -',
        'install -m 0755 "/tmp/${gl_dir}/golangci-lint" /usr/local/bin/golangci-lint',
        'golangci-lint --version | grep -qF "${GOLANGCI_LINT_VERSION}"',
    ):
        assert expected in dockerfile, expected
    assert dockerfile.index("COPY agent-versions.env") < dockerfile.index(
        'go_version="$VOGT_GO_VERSION"'
    ), "agent-versions.env must be copied before Go is installed"


def test_session_image_pins_graft_with_grep_subcommand() -> None:
    """WI-5045: session pods carry graft >= 0.1.3 (which includes `g grep`, WI-4982),
    checksummed per architecture, extracting only the binary and proving `g grep`
    at image build time.
    """
    dockerfile = (ENGINE / "Dockerfile.pod").read_text()
    graft_version = next(
        (
            line.split("=", 1)[1].strip()
            for line in dockerfile.splitlines()
            if line.startswith("ARG GRAFT_VERSION=")
        ),
        "",
    )
    assert tuple(int(p) for p in graft_version.split(".")) >= (0, 1, 3), graft_version
    for expected in (
        "ARG GRAFT_X64_SHA256=",
        "ARG GRAFT_ARM64_SHA256=",
        'echo "${graft_sha}  /tmp/graft.tar.gz" | sha256sum -c -',
        "tar -xzf /tmp/graft.tar.gz -C /tmp/graft ./graft",
        "install -m 0755 /tmp/graft/graft /usr/local/bin/graft",
        "ln -sfn /usr/local/bin/graft /usr/local/bin/g",
        '/usr/local/bin/g version | grep -qF "graft ${GRAFT_VERSION}"',
        "/usr/local/bin/g grep --help >/dev/null",
    ):
        assert expected in dockerfile, expected
    pod_test = (ENGINE / "deploy" / "tests" / "pod-image-rust.sh").read_text()
    assert "g version" in pod_test
    assert "g grep --help >/dev/null" in pod_test


def test_session_image_wires_git_askpass_and_forgejo_helpers() -> None:
    """WI-5052 / WI-5044: session pods install vogt-git-askpass and git-forgejo,
    wire GIT_ASKPASS + GIT_TERMINAL_PROMPT=0 in session-entrypoint.sh, and guard
    both binaries in pod-image-rust.sh so plain `git push` works for GitHub and
    Forgejo without interactive prompts or blocked `git config` / `git -c` calls.
    """
    dockerfile = (ENGINE / "Dockerfile.pod").read_text()
    assert (
        "COPY --chmod=0755 deploy/git-askpass.sh /usr/local/bin/vogt-git-askpass"
        in dockerfile
    )
    assert (
        "COPY --chmod=0755 deploy/git-forgejo.sh /usr/local/bin/git-forgejo"
        in dockerfile
    )
    entrypoint = (ENGINE / "deploy" / "session-entrypoint.sh").read_text()
    assert 'export GIT_ASKPASS="$git_askpass"' in entrypoint
    assert "export GIT_TERMINAL_PROMPT=0" in entrypoint
    pod_test = (ENGINE / "deploy" / "tests" / "pod-image-rust.sh").read_text()
    assert "test -x /usr/local/bin/vogt-git-askpass" in pod_test
    assert "test -x /usr/local/bin/git-forgejo" in pod_test


def test_session_image_pins_cargo_deny() -> None:
    """WI-5064: Rust session pods carry cargo-deny pinned by version and
    per-arch sha256 so workers can run scripts/pre-land-check.sh.
    """
    dockerfile = (ENGINE / "Dockerfile.pod").read_text()
    deny_version = next(
        (
            line.split("=", 1)[1].strip()
            for line in dockerfile.splitlines()
            if line.startswith("ARG CARGO_DENY_VERSION=")
        ),
        "",
    )
    assert tuple(int(p) for p in deny_version.split(".")) >= (0, 18, 9), deny_version
    for expected in (
        "ARG CARGO_DENY_X64_SHA256=",
        "ARG CARGO_DENY_ARM64_SHA256=",
        'echo "${deny_sha}  /tmp/cargo-deny.tar.gz" | sha256sum -c -',
        'install -m 0755 "/tmp/${deny_dir}/cargo-deny" /usr/local/bin/cargo-deny',
        'cargo-deny --version | grep -qF "cargo-deny ${CARGO_DENY_VERSION}"',
    ):
        assert expected in dockerfile, expected
    pod_test = (ENGINE / "deploy" / "tests" / "pod-image-rust.sh").read_text()
    assert "cargo deny --version" in pod_test
