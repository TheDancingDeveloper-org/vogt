#!/usr/bin/env bash
# Runtime-pinned agent CLIs.
#
# The engine image bakes the agent CLIs (Claude Code, Codex, ...) at the versions in
# `engine/agent-versions.env`, and every update path inside the running pod is
# deliberately closed (`DISABLE_UPDATES=1`). That made a new CLI version
# cost a Renovate PR, an image build, a promotion and a release cut — with
# upstream shipping roughly one release per working day. This script moves the
# pin from build time to deploy time without giving up "a pin is the contract":
#
#   vogt-agent-cli-install <tool> <version>
#
# installs `<version>` of `<tool>` (claude-code, codex, ...) into a
# versioned prefix under a volume-backed root and flips a `current` symlink
# that PATH prefers. The image's /usr/local copy is untouched and remains the
# fallback: `<version>` = `image` (or the baked version itself) points the pod
# back at it with no network access, and a failed install leaves `current`
# exactly where it was.
#
# Layout under $VOGT_AGENT_CLI_ROOT (default /opt/vogt/agent-clis):
#
#   claude-code/2.1.261/        one `npm --prefix` install per version
#   claude-code/current -> 2.1.261
#   codex/0.149.1/  codex/current -> 0.149.1
#   bin/claude -> ../claude-code/current/bin/claude   (PATH-first)
#   manifest                    active version per tool, `<tool>=<version>`
#
# Which tools exist, where each comes from and what its binary is called
# comes from a table the image writes beside its resolved versions
# (`agent-clis.tools`, tab-separated: tool, source, binary, env var, kind) — so
# this script names no tool and a deployment that bakes a different set needs
# no change here. The kind says how a version is fetched; a row without one is
# `npm`, the shape every row had before kinds existed:
#
#   npm       source is an npm package; `npm install -g --prefix` per version.
#   go-dist   source is a Go release mirror (https://go.dev/dl); the version's
#             linux tarball, checked against the sha256 the mirror's own
#             release index gives for it (WI-951). The prefix is a GOROOT.
#   github-release
#             source is a GitHub repository; the version is a full commit and
#             the asset is `<binary>-<target>.tar.gz` under the tag
#             `fork-<commit>`, checked against the SHA256SUMS published beside
#             it and, when the image recorded one, against that member's own
#             sha256 (WI-1142). The prefix records `source`
#             (`<repository>@<commit>`), the same shape as `go-src`.
#   manifest-tarball
#             source is a vendor manifest directory (agy, WI-4967): the
#             manifest for this machine, `<source>/linux_<amd64|arm64>.json`,
#             gives `{version,url,sha512}` and the tarball it names is checked
#             against that sha512. The pinned version uses the url and sha512
#             recorded in agent-versions.env (`VOGT_AGY_URL_*`,
#             `VOGT_AGY_SHA512_*`) instead, so the pin never depends on a
#             manifest fetched at install time; any other version must be
#             the one the manifest currently names. The tarball's one
#             executable (`antigravity`, or `agy`) is installed as `bin/<binary>`.
#   go-src    source is a git repository of a Go program whose main package
#             is `./cmd/<binary>`; the version is a full commit id, fetched
#             alone and built with the `go` on PATH, CGO off (WI-950). The
#             prefix records `source` (`<repository>@<commit>`). Codex is the one exception in *shape*: it gets no `bin/`
# link because `/usr/local/bin/codex` is the codex-full-access wrapper, which
# itself prefers `codex/current/bin/codex` when it exists, so the image's entry
# point and PATH lookup agree without a second copy of the bypass flags.
#
# A `codex` binary from any kind but `github-release` is refused (WI-1146):
# stock npm Codex has no managed-hook table, so the session policy hook
# in /etc/codex/requirements.toml would not run under it. The `codex-npm` row
# still names the package so a pin of it says why it is refused, and a refusal
# also drops any `current` an older image left, so nothing stale stays active.
#
# The baked manifest is a claim about the image, and this script checks it: a
# request for the baked version only resets to the image copy when that copy
# is actually on disk. An image whose manifest named a CLI the build never
# installed (WI-3761) used to answer "image copy is current", skip the
# download, and leave a session with no binary — so a missing copy now falls
# through to a real install.
#
# Versions are exact by default. The npm dist-tags `latest` and `stable` are
# accepted only with VOGT_AGENT_CLI_ALLOW_DIST_TAGS=1, so the human gate that
# caught 2.1.237 stays the default and floating is a deliberate opt-in.
#
# Exit status: 0 on success (including "already current"), 1 when the requested
# version could not be installed or failed its smoke check, 64 (EX_USAGE) for a
# bad tool or version string. Only `vogt-verify-agent-clis` decides whether the
# pod may start; this script only changes what `current` points at.

set -euo pipefail

root="${VOGT_AGENT_CLI_ROOT:-/opt/vogt/agent-clis}"
baked_manifest="${VOGT_AGENT_CLI_BAKED_MANIFEST:-/usr/local/share/vogt/agent-versions.resolved}"
tools_table="${VOGT_AGENT_CLI_TOOLS:-/usr/local/share/vogt/agent-clis.tools}"
image_bin="${VOGT_AGENT_CLI_IMAGE_BIN:-/usr/local/bin}"
image_libexec="${VOGT_AGENT_CLI_IMAGE_LIBEXEC:-/usr/local/libexec}"
keep="${VOGT_AGENT_CLI_KEEP:-3}"
allow_dist_tags="${VOGT_AGENT_CLI_ALLOW_DIST_TAGS:-0}"

log() { echo "vogt-agent-cli-install: $*" >&2; }
die() { log "error: $1"; exit "${2:-1}"; }

usage() {
    cat >&2 <<'USAGE'
usage: vogt-agent-cli-install <tool> <version>
  tool     a tool named in the image's agent CLI table (claude-code, codex,
           go, ...)
  version  an exact version (2.1.261, or a Go release like 1.27.1), `image`
           for the baked copy, or — only with VOGT_AGENT_CLI_ALLOW_DIST_TAGS=1
           — `latest` or `stable` (for Go, either means the newest stable)
USAGE
    exit 64
}

# One column of the tools table for a tool: 2 = source, 3 = binary, 5 = kind.
table_field() {
    local tool="$1" column="$2"
    [[ -r "$tools_table" ]] || return 1
    awk -F'\t' -v tool="$tool" -v column="$column" \
        '$1 == tool { print $column; found = 1; exit } END { exit !found }' "$tools_table"
}
package_for() { table_field "$1" 2; }
binary_for() { table_field "$1" 3; }
kind_for() {
    local kind
    kind="$(table_field "$1" 5 2>/dev/null || true)"
    printf '%s' "${kind:-npm}"
}

# Binaries a tool puts on PATH beyond its own: a Go toolchain is `go` and
# `gofmt`, and a `gofmt` left on the image copy beside a pinned `go` would be
# a second, older toolchain answering to the same name.
extra_binaries() {
    case "$(kind_for "$1")" in
        go-dist) echo gofmt ;;
    esac
}
all_tools() {
    [[ -r "$tools_table" ]] || return 0
    awk -F'\t' 'NF >= 4 && $1 !~ /^#/ { print $1 }' "$tools_table"
}

baked_version() {
    [[ -r "$baked_manifest" ]] || return 0
    sed -n "s/^$1=//p" "$baked_manifest" | head -n 1
}

# The version `current` points at, or nothing when the image copy is active.
active_version() {
    local link="$root/$1/current"
    [[ -L "$link" ]] || return 0
    basename "$(readlink "$link")"
}

# Where the image's own copy of a tool lives. `/usr/local/bin/codex` is the
# full-access wrapper, which the image copies in even when the fork release
# was never installed, so it is not evidence of a copy; the release itself is
# `/usr/local/libexec/codex-real`. Every other kind puts its binary on PATH.
image_copy_for() {
    local tool="$1"
    if [[ "$(kind_for "$tool")" == "github-release" ]]; then
        printf '%s/%s-real' "$image_libexec" "$(binary_for "$tool")"
    else
        printf '%s/%s' "$image_bin" "$(binary_for "$tool")"
    fi
}

image_copy_exists() {
    [[ -x "$(image_copy_for "$1")" ]]
}

# Rewrite `manifest` from what the filesystem says, never from what this run
# thinks it did — so a crash between two steps leaves a manifest that is
# still true.
write_manifest() {
    local tool version tmp
    tmp="$root/manifest.tmp.$$"
    for tool in $(all_tools); do
        version="$(active_version "$tool")"
        [[ -n "$version" ]] || version="$(baked_version "$tool")"
        printf '%s=%s\n' "$tool" "${version:-}"
    done > "$tmp"
    mv -f "$tmp" "$root/manifest"
}

# Point `current` (and the PATH-first bin link) at a versioned prefix.
# `ln -sfn` onto a temp name plus `mv -T` so a reader never sees a half-state.
flip_current() {
    local tool="$1" version="$2" binary name
    binary="$(binary_for "$tool")"
    ln -sfn "$version" "$root/$tool/current.tmp.$$"
    mv -fT "$root/$tool/current.tmp.$$" "$root/$tool/current"
    if [[ "$binary" != "codex" ]]; then
        mkdir -p "$root/bin"
        for name in "$binary" $(extra_binaries "$tool"); do
            ln -sfn "../$tool/current/bin/$name" "$root/bin/$name.tmp.$$"
            mv -fT "$root/bin/$name.tmp.$$" "$root/bin/$name"
        done
    fi
}

# Back to the image copy: no `current`, no bin link, nothing on PATH ahead of
# /usr/local/bin. Version directories are kept so a later flip is offline.
reset_to_image() {
    local tool="$1" binary name
    binary="$(binary_for "$tool")"
    rm -f "$root/$tool/current"
    for name in "$binary" $(extra_binaries "$tool"); do
        rm -f "$root/bin/$name"
    done
}

# Keep the newest $keep version directories (by mtime) plus whatever `current`
# names; delete the rest. Running sessions hold open files from the prefix
# they started with, so a version that is still in use is not removed — a
# prefix is deleted only when it has been superseded $keep times over.
prune() {
    local tool="$1" active dir count=0
    active="$(active_version "$tool")"
    (( keep > 0 )) || return 0
    while IFS= read -r dir; do
        [[ -n "$dir" ]] || continue
        [[ "$(basename "$dir")" == "$active" ]] && continue
        count=$(( count + 1 ))
        if (( count > keep )); then
            log "pruning $tool $(basename "$dir")"
            rm -rf "$dir"
        fi
    done < <(find "$root/$tool" -mindepth 1 -maxdepth 1 -type d ! -name '.tmp-*' \
                -printf '%T@ %p\n' 2>/dev/null | sort -rn | cut -d' ' -f2-)
}

# The install must prove itself the way the Dockerfile's does: `npm
# install -g` exiting 0 is not evidence that the binary runs — 2.1.237 shipped
# `bin/claude.exe` as a shell stub. `--version` has to succeed, and when it
# prints a version at all it has to be the one asked for; a CLI that prints
# nothing version-shaped is held to exit status alone.
smoke_check() {
    local tool="$1" version="$2" prefix="$3" binary output
    binary="$(binary_for "$tool")"
    [[ -x "$prefix/bin/$binary" ]] || { log "$prefix/bin/$binary is missing or not executable"; return 1; }
    if [[ "$(kind_for "$tool")" == "go-src" || "$(kind_for "$tool")" == "github-release" || "$(kind_for "$tool")" == "manifest-tarball" ]]; then
        # A program built from a commit names its own release, not the
        # commit: a clean `--version` is the check.
        output="$("$prefix/bin/$binary" --version 2>&1)" || { log "$binary --version failed: ${output:-<no output>}"; return 1; }
        return 0
    fi
    if [[ "$(kind_for "$tool")" == "go-dist" ]]; then
        # `go version`, not `--version`, and it names itself `go<version>`.
        output="$("$prefix/bin/$binary" version 2>&1)" || { log "$binary version failed: ${output:-<no output>}"; return 1; }
        [[ "$output" == *"go$version "* ]] || { log "$binary version says '${output}', not go$version"; return 1; }
        return 0
    fi
    if ! output="$("$prefix/bin/$binary" --version 2>&1)"; then
        log "$binary --version failed: ${output:-<no output>}"
        return 1
    fi
    if [[ "$output" =~ [0-9]+\.[0-9]+\.[0-9]+ && "$output" != *"$version"* ]]; then
        log "$binary --version says '${output}', not $version — a stub install"
        return 1
    fi
}

# The GOARCH of this machine, as Go's release tarballs name it.
go_arch() {
    case "$(uname -m)" in
        x86_64|amd64) echo amd64 ;;
        aarch64|arm64) echo arm64 ;;
        *) return 1 ;;
    esac
}

# go.dev's release index (every release, with each file's sha256), from the
# mirror the table names. VOGT_GO_DIST_INDEX points at a local copy instead —
# the tests' offline mirror, or a deployment's own.
go_index() {
    local source="$1"
    if [[ -n "${VOGT_GO_DIST_INDEX:-}" ]]; then
        cat "$VOGT_GO_DIST_INDEX"
    else
        curl -fsSL --max-time 60 "$source/?mode=json&include=all"
    fi
}

# The newest stable Go release the index lists, without its `go` prefix.
go_latest() {
    go_index "$1" | python3 -c '
import json, sys
for release in json.load(sys.stdin):
    if release.get("stable"):
        print(release["version"].removeprefix("go"))
        break
'
}

# Unpack one Go release into `prefix` (a GOROOT: `prefix/bin/go`), checked
# against the sha256 the index records for that exact file.
install_go_dist() {
    local tool="$1" version="$2" prefix="$3" source arch file sum archive
    source="$(package_for "$tool")"
    arch="$(go_arch)" || { log "no Go release for $(uname -m)"; return 1; }
    file="go$version.linux-$arch.tar.gz"
    sum="$(go_index "$source" | python3 -c '
import json, sys
name = sys.argv[1]
for release in json.load(sys.stdin):
    for f in release.get("files", []):
        if f.get("filename") == name and f.get("sha256"):
            print(f["sha256"])
            sys.exit(0)
sys.exit(1)
' "$file")" || { log "the Go release index lists no $file"; return 1; }
    archive="$prefix.tar.gz"
    if ! curl -fsSL --max-time 600 "$source/$file" -o "$archive"; then
        log "could not download $source/$file"
        rm -f "$archive"
        return 1
    fi
    if ! echo "$sum  $archive" | sha256sum -c - >/dev/null 2>&1; then
        log "$file does not match the sha256 the release index gives for it"
        rm -f "$archive"
        return 1
    fi
    tar -xzf "$archive" -C "$prefix" --strip-components=1
    local status=$?
    rm -f "$archive"
    return "$status"
}

# Build one commit of a Go program from its repository into `prefix/bin`.
# Only that commit is fetched; modules land in a cache on the volume, so the
# next build of a nearby commit is mostly offline.
install_go_src() {
    local tool="$1" version="$2" prefix="$3" source binary src build_log
    source="$(package_for "$tool")"
    binary="$(binary_for "$tool")"
    command -v go >/dev/null 2>&1 || { log "no go on PATH to build $tool"; return 1; }
    src="$prefix.src"
    build_log="$prefix.log"
    rm -rf "$src"
    if ! { git init -q "$src" \
            && git -C "$src" fetch -q --depth 1 "$source" "$version" \
            && git -C "$src" checkout -q --detach FETCH_HEAD; } >"$build_log" 2>&1; then
        log "could not fetch $source at $version; $(tail -n 3 "$build_log" | tr '\n' ' ')"
        rm -rf "$src" "$build_log"
        return 1
    fi
    if [[ "$(git -C "$src" rev-parse HEAD)" != "$version" ]]; then
        log "$source gave $(git -C "$src" rev-parse HEAD) for $version"
        rm -rf "$src" "$build_log"
        return 1
    fi
    mkdir -p "$prefix/bin" "$root/.gomodcache"
    log "building $tool $version from $source with $(go version | cut -d' ' -f3)"
    if ! (cd "$src" && CGO_ENABLED=0 GOFLAGS=-mod=readonly \
            GOMODCACHE="$root/.gomodcache" GOCACHE="$src.gocache" \
            go build -trimpath -o "$prefix/bin/$binary" "./cmd/$binary") >"$build_log" 2>&1; then
        log "go build failed; $(tail -n 5 "$build_log" | tr '\n' ' ')"
        rm -rf "$src" "$src.gocache" "$build_log"
        return 1
    fi
    printf '%s@%s\n' "$source" "$version" > "$prefix/source"
    rm -rf "$src" "$src.gocache" "$build_log"
}

# The architecture suffix agy's manifests and agent-versions.env use.
agy_arch() {
    case "$(uname -m)" in
        x86_64|amd64) echo linux_amd64 ;;
        aarch64|arm64) echo linux_arm64 ;;
        *) return 1 ;;
    esac
}

# A value from the image's agent-versions.env (or the environment, which
# wins), by name. The file is read as text, never sourced, so a bad line
# cannot run.
pinned_var() {
    local name="$1" file="${VOGT_AGENT_VERSIONS_ENV:-/usr/local/share/vogt/agent-versions.env}"
    if [[ -n "${!name:-}" ]]; then
        printf '%s' "${!name}"
    elif [[ -r "$file" ]]; then
        sed -n "s/^$name=//p" "$file" | head -n 1
    fi
}

# The manifest for this machine, from the directory the table names.
# VOGT_AGY_MANIFEST points at a local copy instead (the tests' offline mirror).
manifest_json() {
    local source="$1" arch
    if [[ -n "${VOGT_AGY_MANIFEST:-}" ]]; then
        cat "$VOGT_AGY_MANIFEST"
    else
        arch="$(agy_arch)" || return 1
        curl -fsSL --max-time 60 "${source%/}/$arch.json"
    fi
}

manifest_field() {
    python3 -c 'import json, sys
print(json.load(sys.stdin).get(sys.argv[1], ""))' "$1"
}

# Unpack one vendor tarball into `prefix/bin/<binary>`, checked against the
# sha512 its manifest (or the recorded pin) gives. A mismatch deletes the
# download and leaves `current` untouched: the caller only flips after this
# returns.
install_manifest_tarball() {
    local tool="$1" version="$2" prefix="$3" source binary arch_key manifest dir found url="" sum=""
    source="$(package_for "$tool")"
    binary="$(binary_for "$tool")"
    arch_key="$(agy_arch)" || { log "no $tool release for $(uname -m)"; return 1; }
    if [[ "$version" == "$(pinned_var VOGT_AGY_VERSION)" ]]; then
        local suffix="${arch_key#linux_}"
        suffix="$(printf '%s' "$suffix" | tr '[:lower:]' '[:upper:]')"
        url="$(pinned_var "VOGT_AGY_URL_LINUX_$suffix")"
        sum="$(pinned_var "VOGT_AGY_SHA512_LINUX_$suffix")"
    fi
    if [[ -z "$url" || -z "$sum" ]]; then
        manifest="$(manifest_json "$source")" || { log "could not read the $tool manifest"; return 1; }
        if [[ "$(manifest_field version <<<"$manifest")" != "$version" ]]; then
            log "the $tool manifest names $(manifest_field version <<<"$manifest"), not $version"
            return 1
        fi
        url="$(manifest_field url <<<"$manifest")"
        sum="$(manifest_field sha512 <<<"$manifest")"
    fi
    [[ "$url" == https://* && "$sum" =~ ^[0-9a-f]{128}$ ]] \
        || { log "no https url and sha512 for $tool $version"; return 1; }
    dir="$(mktemp -d "$prefix.dl.XXXXXX")"
    if ! curl -fsSL --max-time 900 "$url" -o "$dir/archive.tar.gz"; then
        log "could not download $url"
        rm -rf "$dir"
        return 1
    fi
    if ! echo "$sum  $dir/archive.tar.gz" | sha512sum -c - >/dev/null 2>&1; then
        log "$tool $version does not match the sha512 recorded for it"
        rm -rf "$dir"
        return 1
    fi
    mkdir "$dir/x"
    if ! tar -xzf "$dir/archive.tar.gz" -C "$dir/x"; then
        log "the $tool archive did not unpack"
        rm -rf "$dir"
        return 1
    fi
    found="$(find "$dir/x" -maxdepth 2 -type f \( -name antigravity -o -name "$binary" \) | head -n 1)"
    if [[ -z "$found" ]]; then
        log "the $tool archive carries no antigravity or $binary executable"
        rm -rf "$dir"
        return 1
    fi
    mkdir -p "$prefix/bin"
    install -m 0755 "$found" "$prefix/bin/$binary"
    printf '%s@%s\n' "$url" "$version" > "$prefix/source"
    rm -rf "$dir"
}

# The rustc target triple this machine's musl release is built for.
musl_target() {
    case "$(uname -m)" in
        x86_64|amd64) echo x86_64-unknown-linux-musl ;;
        aarch64|arm64) echo aarch64-unknown-linux-musl ;;
        *) return 1 ;;
    esac
}

# The sha256 the image recorded for this tool's release member, if any.
# VOGT_CODEX_SHA256_LINUX_AMD64 / _ARM64, named off the binary. An empty or
# unset value means the release does not publish that architecture (WI-1594:
# the fork is x86_64 only), so the caller skips the member check rather than
# treating the missing line as a mismatch.
recorded_member_sha() {
    local binary="$1" arch var
    case "$(uname -m)" in
        x86_64|amd64) arch=AMD64 ;;
        aarch64|arm64) arch=ARM64 ;;
        *) return 0 ;;
    esac
    var="VOGT_$(printf '%s' "$binary" | tr '[:lower:]-' '[:upper:]_')_SHA256_LINUX_${arch}"
    printf '%s' "${!var:-}"
}

# Unpack one `fork-<commit>` release into `prefix/bin`. The archive is checked
# against the SHA256SUMS published beside it, and the binary member against the
# sha256 the image recorded, when it recorded one for this commit. A mismatch
# deletes the archive and leaves `current` untouched: the caller only flips
# after this returns.
install_github_release() {
    local tool="$1" version="$2" prefix="$3" source binary target asset sums_url dir sum recorded
    source="$(package_for "$tool")"
    binary="$(binary_for "$tool")"
    target="$(musl_target)" || { log "no $tool release for $(uname -m)"; return 1; }
    asset="${binary}-${target}.tar.gz"
    dir="$(mktemp -d "$prefix.dl.XXXXXX")"
    if ! curl -fsSL --max-time 600 \
            "$source/releases/download/fork-${version}/${asset}" -o "$dir/$asset"; then
        log "could not download $source fork-$version $asset"
        rm -rf "$dir"
        return 1
    fi
    sums_url="$source/releases/download/fork-${version}/SHA256SUMS"
    if ! curl -fsSL --max-time 60 "$sums_url" -o "$dir/SHA256SUMS"; then
        log "could not download $sums_url"
        rm -rf "$dir"
        return 1
    fi
    # Two release layouts exist. Older forks list the archive itself in
    # SHA256SUMS and unpack flat; newer ones list each member as
    # `<target>/<file>` and unpack into `<target>/`. Check whichever applies.
    sum="$(awk -v asset="$asset" '$2 == asset { print $1; exit }' "$dir/SHA256SUMS")"
    if [[ -n "$sum" ]] && ! echo "$sum  $dir/$asset" | sha256sum -c - >/dev/null 2>&1; then
        log "$asset does not match the SHA256SUMS published for fork-$version"
        rm -rf "$dir"
        return 1
    fi
    if ! tar -xzf "$dir/$asset" -C "$dir"; then
        log "$asset did not unpack"
        rm -rf "$dir"
        return 1
    fi
    local root="$dir"
    if [[ -z "$sum" ]]; then
        if ! grep -qF "  ${target}/" "$dir/SHA256SUMS" \
                || ! (cd "$dir" && grep -F "  ${target}/" SHA256SUMS | sha256sum -c - >/dev/null 2>&1); then
            log "$asset members do not match the SHA256SUMS published for fork-$version"
            rm -rf "$dir"
            return 1
        fi
        root="$dir/$target"
    fi
    recorded="$(recorded_member_sha "$binary")"
    if [[ "$version" == "${VOGT_CODEX_SHA:-}" && -n "$recorded" ]]; then
        if ! echo "$recorded  $root/$binary" | sha256sum -c - >/dev/null 2>&1; then
            log "$binary does not match the sha256 recorded for $version"
            rm -rf "$dir"
            return 1
        fi
    elif [[ ! -x "$root/$binary" ]]; then
        log "$asset carries no $binary"
        rm -rf "$dir"
        return 1
    fi
    mkdir -p "$prefix/bin"
    install -m 0755 "$root/$binary" "$prefix/bin/$binary"
    [[ -f "$root/bwrap" ]] && install -m 0755 "$root/bwrap" "$prefix/bin/bwrap"
    [[ -f "$root/codex-code-mode-host" ]] && \
        install -m 0755 "$root/codex-code-mode-host" "$prefix/bin/codex-code-mode-host"
    printf '%s@%s\n' "$source" "$version" > "$prefix/source"
    rm -rf "$dir"
}

# Fetch `version` of `tool` into the fresh directory `prefix`, by its kind.
fetch_into() {
    local tool="$1" version="$2" prefix="$3" package log_file
    case "$(kind_for "$tool")" in
        npm)
            package="$(package_for "$tool")"
            log_file="$prefix.log"
            log "installing $package@$version into $root/$tool/$version"
            if ! npm install -g --prefix "$prefix" "$package@$version" >"$log_file" 2>&1; then
                log "npm install failed; $(tail -n 5 "$log_file" | tr '\n' ' ')"
                rm -f "$log_file"
                return 1
            fi
            rm -f "$log_file"
            ;;
        go-dist)
            log "installing Go $version into $root/$tool/$version"
            install_go_dist "$tool" "$version" "$prefix"
            ;;
        go-src)
            install_go_src "$tool" "$version" "$prefix"
            ;;
        github-release)
            log "installing $tool $version from $(package_for "$tool") fork-$version"
            install_github_release "$tool" "$version" "$prefix"
            ;;
        manifest-tarball)
            log "installing $tool $version from the vendor manifest"
            install_manifest_tarball "$tool" "$version" "$prefix"
            ;;
        *)
            log "'$(kind_for "$tool")' is not a kind of tool this installer knows"
            return 1
            ;;
    esac
}

main() {
    (( $# == 2 )) || usage
    local tool="$1" requested="$2" package binary version baked kind
    package="$(package_for "$tool")" || die "'$tool' is not a tool this image knows (see $tools_table)" 64
    binary="$(binary_for "$tool")"
    baked="$(baked_version "$tool")"
    kind="$(kind_for "$tool")"

    mkdir -p "$root/$tool" "$root/bin"

    if [[ "$binary" == "codex" && "$kind" != "github-release" ]] \
            && [[ -n "$requested" && "$requested" != "image" ]]; then
        reset_to_image "$tool"
        write_manifest
        die "$tool $requested is refused: only the Codex fork (kind github-release) runs managed hooks, and without them the session policy hook in /etc/codex/requirements.toml does not run. Pin VOGT_CODEX_SHA instead" 64
    fi

    # Resolve the request to an exact version, or to the image copy.
    case "$requested" in
        ""|image)
            version=""
            ;;
        latest|stable)
            if [[ "$allow_dist_tags" != "1" ]]; then
                die "'$requested' is an npm dist-tag; the pin is exact by default. Set VOGT_AGENT_CLI_ALLOW_DIST_TAGS=1 to float on purpose (the 2.1.237 gate is what you are opting out of)" 64
            fi
            if [[ "$kind" == "go-dist" ]]; then
                version="$(go_latest "$package" 2>/dev/null | tr -d '[:space:]')"
            elif [[ "$kind" == "manifest-tarball" ]]; then
                version="$(manifest_json "$package" 2>/dev/null | manifest_field version | tr -d '[:space:]')"
            elif [[ "$kind" == "go-src" ]]; then
                # The repository's default branch, as it is now.
                version="$(git ls-remote "$package" HEAD 2>/dev/null | cut -f1 | tr -d '[:space:]')"
            else
                version="$(npm view "$package@$requested" version 2>/dev/null | tail -n 1 | tr -d '[:space:]')"
            fi
            [[ -n "$version" ]] || die "could not resolve $tool $requested against $package"
            log "$tool $requested resolves to $version"
            ;;
        *)
            if [[ "$kind" == "go-src" || "$kind" == "github-release" ]]; then
                # A commit, in full: a short id is a prefix a later commit can
                # share, and a branch or tag can move under the pin.
                if [[ ! "$requested" =~ ^[0-9a-f]{40}$ ]]; then
                    die "'$requested' is not a full commit id (40 hex characters) or 'image'; $tool is built from a commit" 64
                fi
                version="$requested"
            elif [[ ! "$requested" =~ ^[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.+-]+)?$ ]]; then
                die "'$requested' is not an exact version (like 2.1.261), 'image', or an allowed dist-tag" 64
            fi
            version="$requested"
            ;;
    esac

    # The baked version is the image copy: nothing to download, nothing on
    # PATH ahead of /usr/local/bin. This is what makes "set it back" offline.
    # Only when that copy is really there: the manifest is the image's claim,
    # and an image that did not install the tool (INSTALL_AI_CLIENTS off, or
    # an arch with no release) must not be treated as carrying it (WI-3761).
    if [[ -z "$version" || ( -n "$baked" && "$version" == "$baked" ) ]]; then
        if image_copy_exists "$tool"; then
            reset_to_image "$tool"
            write_manifest
            log "$tool: image copy${baked:+ ($baked)} is current"
            exit 0
        elif [[ -z "$version" ]]; then
            reset_to_image "$tool"
            write_manifest
            log "$tool: this image carries no copy and none was requested"
            exit 0
        fi
        log "$tool: the manifest names $version but $(image_copy_for "$tool") is absent; installing it"
    fi

    local current
    current="$(active_version "$tool")"
    if [[ "$current" == "$version" && -x "$root/$tool/$version/bin/$binary" ]]; then
        write_manifest
        log "$tool $version is already current"
        exit 0
    fi

    if [[ ! -x "$root/$tool/$version/bin/$binary" ]]; then
        local tmp
        tmp="$root/$tool/.tmp-$version-$$"
        rm -rf "$tmp"
        mkdir -p "$tmp"
        if ! fetch_into "$tool" "$version" "$tmp"; then
            rm -rf "$tmp"
            die "$tool stays on ${current:-the image copy}"
        fi
        if ! smoke_check "$tool" "$version" "$tmp"; then
            rm -rf "$tmp"
            die "$tool stays on ${current:-the image copy}"
        fi
        rm -rf "${root:?}/${tool:?}/${version:?}"
        mv -T "$tmp" "$root/$tool/$version"
    else
        log "$tool $version is already installed; switching to it"
    fi

    flip_current "$tool" "$version"
    prune "$tool"
    write_manifest
    log "$tool $version is current (image carries ${baked:-nothing})"
}

main "$@"
