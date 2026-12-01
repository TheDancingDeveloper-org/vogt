#!/usr/bin/env bash
# WI-3162 / P1.4: the Rust toolchain in a dev pod image, as a session sees it.
#
# A session pod runs as uid 1000 on a read-only root filesystem, so the
# toolchain must work without writing anywhere under /opt/rust. This runs the
# checks that way and fails on the first one that cannot pass:
#
#   - cargo fmt, clippy, nextest and deny are installed and report a version
#   - both baked toolchains (1.100.0, the default, and 1.94.0) carry clippy and
#     rustfmt, and the default and `stable` resolve to 1.100.0
#   - a scratch crate whose rust-toolchain.toml says `channel = "stable"` with
#     rustfmt and clippy resolves to the installed toolchain and passes clippy
#   - a toolchain file that names a version the image does not have fails with
#     rustup's "not installed" error instead of trying to install it
#   - Go, gofmt and golangci-lint are installed, GOTOOLCHAIN=local and
#     GOMAXPROCS=2 are set, a scratch Go module builds/tests/lints on a
#     read-only rootfs, and an unavailable go.mod toolchain is refused
#
# Usage: pod-image-rust.sh <image-ref>
#   image-ref is a tag or, in CI, the digest reference the image was pushed as.
set -euo pipefail

image="${1:?usage: pod-image-rust.sh <image-ref>}"

# The checks run as the session user (uid 1000) in a container with a read-only
# root filesystem, as a session pod runs. Scratch space is tmpfs. CARGO_HOME
# moves to tmpfs because this test fetches no crates; the image's /cache/cargo
# belongs to the runtime.
#
# /tmp is mounted noexec (Docker's tmpfs default), as it is in a session pod,
# so `go test` cannot exec its test binary from there. The Go paths therefore
# live under /cache, which the pod mounts exec-capable (a per-pod emptyDir), and
# this test mounts /cache the same way: a fresh exec tmpfs owned by uid 1000.
# GOTMPDIR is the one that matters: go writes and runs test binaries there.
echo "pod image rust check: ${image}"
docker run --rm -i \
    --pull=missing \
    --read-only \
    --tmpfs /tmp \
    --tmpfs /home/vogt \
    --tmpfs /cache:rw,exec,nosuid,nodev,uid=1000,gid=1000,mode=0755 \
    --user 1000:1000 \
    --env CARGO_HOME=/tmp/cargo-home \
    --env CARGO_TARGET_DIR=/tmp/target \
    --env GOPATH=/cache/go \
    --env GOMODCACHE=/cache/go/pkg/mod \
    --env GOTMPDIR=/cache/go/tmp \
    --env GOCACHE=/cache/go-build \
    --env GOLANGCI_LINT_CACHE=/cache/golangci-lint \
    --entrypoint /bin/sh \
    "$image" -s <<'SH'
set -eu

# The image sets RUSTUP_AUTO_INSTALL=0 (engine/Dockerfile.pod, rust stage).
[ "${RUSTUP_AUTO_INSTALL:-}" = 0 ] || { echo "FAIL: RUSTUP_AUTO_INSTALL is '${RUSTUP_AUTO_INSTALL:-unset}', want 0" >&2; exit 1; }

# /opt/rust must not be writable from inside the pod.
if touch /opt/rust/.write-probe 2>/dev/null; then
    echo "FAIL: /opt/rust is writable; the pod must mount it read-only" >&2
    exit 1
fi

cargo fmt --version
cargo clippy --version
cargo nextest --version
cargo deny --version

# Both baked toolchains, with 1.100.0 as the default (engine/Dockerfile.pod).
for v in 1.100.0 1.94.0; do
    cargo +"$v" clippy --version
    rustfmt +"$v" --version
done
case "$(rustc --version)" in
    "rustc 1.100.0 "*) ;;
    *) echo "FAIL: default toolchain is not 1.100.0: $(rustc --version)" >&2; exit 1 ;;
esac
case "$(rustc +stable --version)" in
    "rustc 1.100.0 "*) ;;
    *) echo "FAIL: stable does not resolve to 1.100.0: $(rustc +stable --version)" >&2; exit 1 ;;
esac
gh --version
g version
g grep --help >/dev/null
test -x /usr/local/bin/vogt-git-askpass
test -x /usr/local/bin/git-forgejo
[ "$(GH_TOKEN=dummy /usr/local/bin/vogt-git-askpass "Password for 'https://x-access-token@github.com': ")" = dummy ]
[ "$(GITEA_HOST=https://repo.indexarr.net FORGEJO_TOKEN=dummy /usr/local/bin/vogt-git-askpass "Password for 'https://git@repo.indexarr.net': ")" = dummy ]

work=/tmp/scratch
mkdir -p "$work/src"
cd "$work"
printf '[package]\nname = "scratch"\nversion = "0.1.0"\nedition = "2021"\n' > Cargo.toml
printf 'fn main() {\n    println!("ok");\n}\n' > src/main.rs

printf '[toolchain]\nchannel = "stable"\ncomponents = ["rustfmt", "clippy"]\n' > rust-toolchain.toml
cargo clippy --all-targets -- -D warnings
cargo fmt --check

# A file that names a toolchain the image does not carry must fail, and say why.
printf '[toolchain]\nchannel = "1.0.0"\n' > rust-toolchain.toml
if out="$(cargo --version 2>&1)"; then
    echo "FAIL: a toolchain file for 1.0.0 resolved with auto-install off: ${out}" >&2
    exit 1
fi
case "$out" in
    *"not installed"*) echo "mismatch refused as expected" ;;
    *) echo "FAIL: mismatch failed without the 'not installed' error: ${out}" >&2; exit 1 ;;
esac

# Go toolchain checks (WI-5046): pinned version, read-only /usr/local/go,
# GOTOOLCHAIN=local, safe GOMAXPROCS=2 default, build/test/lint on read-only root.
# shellcheck source=/dev/null
. /usr/local/share/vogt/agent-versions.env
[ -n "${VOGT_GO_VERSION:-}" ] || { echo "FAIL: VOGT_GO_VERSION is unset in agent-versions.env" >&2; exit 1; }
[ "${GOTOOLCHAIN:-}" = local ] || { echo "FAIL: GOTOOLCHAIN is '${GOTOOLCHAIN:-unset}', want local" >&2; exit 1; }
[ "${GOMAXPROCS:-}" = 2 ] || { echo "FAIL: GOMAXPROCS is '${GOMAXPROCS:-unset}', want 2" >&2; exit 1; }
if touch /usr/local/go/.write-probe 2>/dev/null; then
    echo "FAIL: /usr/local/go is writable; the pod must mount it read-only" >&2
    exit 1
fi
[ "${GOTMPDIR:-}" = /cache/go/tmp ] || { echo "FAIL: GOTMPDIR is '${GOTMPDIR:-unset}', want /cache/go/tmp" >&2; exit 1; }
# The session entrypoint creates these; this test mounts a bare /cache, so make them here.
mkdir -p "$GOPATH" "$GOMODCACHE" "$GOTMPDIR" "$GOCACHE" "$GOLANGCI_LINT_CACHE"
go version
case "$(go version)" in
    "go version go${VOGT_GO_VERSION} "*) ;;
    *) echo "FAIL: unexpected Go version: $(go version) (want go${VOGT_GO_VERSION})" >&2; exit 1 ;;
esac
command -v gofmt >/dev/null
golangci-lint --version

gowork=/tmp/go-scratch
mkdir -p "$gowork"
cd "$gowork"
printf 'module example.com/scratch\n\ngo %s\n' "$VOGT_GO_VERSION" > go.mod
printf 'package scratch\n\nfunc Add(a, b int) int { return a + b }\n' > add.go
printf 'package scratch\n\nimport "testing"\n\nfunc TestAdd(t *testing.T) {\n\tif Add(1, 2) != 3 {\n\t\tt.Fatal("bad sum")\n\t}\n}\n' > add_test.go
go build ./...
go test ./...
golangci-lint run ./...

# GOTOOLCHAIN=local must refuse a go.mod asking for a newer toolchain rather
# than downloading one into cache at run time.
printf 'module example.com/scratch\n\ngo 1.99.0\n' > go.mod
if go_out="$(go build ./... 2>&1)"; then
    echo "FAIL: go.mod requiring go 1.99.0 succeeded with GOTOOLCHAIN=local: ${go_out}" >&2
    exit 1
fi
echo "go toolchain mismatch refused as expected"

echo "pod image rust checks passed"
SH
