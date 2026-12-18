#!/usr/bin/env bash
# Prepare a named Antigravity CLI (agy) account profile: a HOME of its own, so
# the account's login, history and caches never mix with another account's.
# The analogue of `claude-profile` (WI-4964, follow-up (a) of the WI-4933 spike).
# Installed as `agy-profile`.
#
#   agy-profile prepare <name> [--dir DIR] [--trust PATH]...
#   agy-profile path    <name>
#   agy-profile env     <name>     # export lines: HOME, file token storage
#   agy-profile login   <name>     # run agy in the profile to sign in (interactive)
#   agy-profile list
#   agy-profile check   <name>     # is the token file there, and is it 0600?
#
# A profile is only a directory used as $HOME. agy keeps everything under
# ~/.gemini/, so a different HOME relocates all of it. By default agy keeps
# its login in the Linux Secret Service keyring; AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1
# makes it write a 0600 JSON file instead, with no dbus or keyring daemon:
#
#   $HOME/.gemini/antigravity-cli/antigravity-oauth-token
#
# `prepare` pre-seeds what the first-run dialogs would ask, so a driven session
# does not wait at a modal: onboarding marked complete, and the given folders
# trusted. The security notice's telemetry checkbox is on by default in agy; a
# profile never turns it on, and the onboarding seed skips that page.
#
# Login: `agy-profile login <name>` starts agy in the profile. agy prints a
# PKCE OAuth URL; open it in a browser, sign in, and paste the code it shows
# back at the prompt. This script never runs agy except for that command, never
# reads the token and never copies it. A pod session gets its login from the
# secrets store instead: session-entrypoint.sh fetches AGY_TOKEN_<ACCOUNT>
# through the broker into this token path, and stores a rotated one back when
# the session ends (WI-5001).
#
# Credentials are never copied between profiles: a refresh token rotates on
# use, so two copies of one login fight. Each profile logs in once, itself.
# Whether and how often agy rotates it over days is still being watched.
#
# agy's background updater is pinned off with AGY_CLI_DISABLE_AUTO_UPDATE=true.
# It must be exactly "true": "1" still spawned the updater in the spike.
#
# Environment:
#   AGY_ACCOUNTS_ROOT  where profiles live (default ~/.agy-accounts)
#   AGY_PROFILE_BIN    the agy binary `login` runs (default agy on PATH)
set -euo pipefail

readonly ROOT="${AGY_ACCOUNTS_ROOT:-$HOME/.agy-accounts}"
readonly STATE_REL=".gemini/antigravity-cli"
readonly TOKEN_REL="$STATE_REL/antigravity-oauth-token"

die() {
    printf 'agy-profile: %s\n' "$*" >&2
    exit 1
}

valid_name() {
    [[ "$1" =~ ^[a-z0-9][a-z0-9_-]{0,31}$ ]]
}

profile_dir() {
    local name="$1"
    valid_name "$name" || die "invalid profile name '$name' (use [a-z0-9][a-z0-9_-]{0,31})"
    printf '%s/%s\n' "$ROOT" "$name"
}

# Merge the seed into the profile's files without losing anything already
# there: onboarding flags are set, trusted folders are added to the list.
seed_state() {
    local dir="$1"
    shift
    command -v jq >/dev/null 2>&1 || die "jq is needed to seed the profile"
    local state="$dir/$STATE_REL" onboarding settings trust_json existing tmp
    onboarding="$state/cache/onboarding.json"
    mkdir -p "$state/cache"
    chmod 0700 "$state" "$state/cache"
    if [[ -f "$onboarding" ]]; then
        existing="$(cat "$onboarding")"
    else
        existing="{}"
    fi
    tmp="$(mktemp "$state/cache/.seed.XXXXXX")"
    if ! printf '%s' "$existing" | jq '
        (if type == "object" then . else {} end)
        | .onboardingComplete = true
        | .consumerOnboardingComplete = true
    ' >"$tmp"; then
        rm -f "$tmp"
        die "could not update $onboarding"
    fi
    chmod 0600 "$tmp"
    mv -f "$tmp" "$onboarding"

    settings="$state/settings.json"
    mkdir -p "$state"
    chmod 0700 "$state"
    if (( $# )); then
        trust_json="$(printf '%s\n' "$@" | jq -R . | jq -s .)"
    else
        trust_json="[]"
    fi
    if [[ -f "$settings" ]]; then
        existing="$(cat "$settings")"
    else
        existing="{}"
    fi
    tmp="$(mktemp "$state/.seed.XXXXXX")"
    if ! printf '%s' "$existing" | jq --argjson trust "$trust_json" '
        (if type == "object" then . else {} end)
        | .trustedWorkspaces = reduce $trust[] as $p (
            (.trustedWorkspaces | if type == "array" then . else [] end);
            if index($p) == null then . + [$p] else . end
          )
    ' >"$tmp"; then
        rm -f "$tmp"
        die "could not update $settings"
    fi
    chmod 0600 "$tmp"
    mv -f "$tmp" "$settings"
}

token_state() {
    local dir="$1" token="$1/$TOKEN_REL" mode
    if [[ ! -f "$token" ]]; then
        printf 'no-login\n'
        return 0
    fi
    mode="$(stat -c '%a' "$token")"
    if [[ "$mode" == 600 ]]; then
        printf 'logged-in\n'
    else
        printf 'logged-in-mode-%s\n' "$mode"
    fi
}

cmd_prepare() {
    local name="${1:-}" dir="" trust=()
    [[ -n "$name" ]] || die "usage: agy-profile prepare <name> [--dir DIR] [--trust PATH]..."
    shift
    dir="$(profile_dir "$name")"
    while (($#)); do
        case "$1" in
            --dir)
                [[ -n "${2:-}" ]] || die "--dir needs a directory"
                [[ "$2" = /* ]] || die "--dir must be an absolute path"
                dir="$2"
                shift 2
                ;;
            --trust)
                [[ -n "${2:-}" ]] || die "--trust needs a folder"
                [[ "$2" = /* ]] || die "--trust must be an absolute path"
                trust+=("$2")
                shift 2
                ;;
            *) die "unknown option '$1'" ;;
        esac
    done
    mkdir -p "$dir"
    chmod 700 "$dir"
    # The marker identifies a directory as an agy account, like claude-profile's.
    : > "$dir/.vogt-agy-profile"
    seed_state "$dir" "${trust[@]}"
    printf 'profile %s ready: %s\n' "$name" "$dir"
    printf 'token file: %s/%s (%s)\n' "$dir" "$TOKEN_REL" "$(token_state "$dir")"
    if [[ ! -f "$dir/$TOKEN_REL" ]]; then
        printf 'login: none yet. Run once:  agy-profile login %s\n' "$name"
    fi
}

cmd_login() {
    local name="${1:-}" dir bin="${AGY_PROFILE_BIN:-agy}"
    [[ -n "$name" ]] || die "usage: agy-profile login <name>"
    dir="$(profile_dir "$name")"
    [[ -d "$dir" ]] || die "no profile '$name' at $dir (run: agy-profile prepare $name)"
    command -v "$bin" >/dev/null 2>&1 || [[ -x "$bin" ]] || die "$bin not found"
    printf 'agy-profile: starting agy as profile %s. Open the OAuth URL it prints,\n' "$name" >&2
    printf 'sign in, and paste the code back here.\n' >&2
    HOME="$dir" AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 AGY_CLI_DISABLE_AUTO_UPDATE=true \
        exec "$bin"
}

cmd_list() {
    local dir
    [[ -d "$ROOT" ]] || return 0
    for dir in "$ROOT"/*/; do
        [[ -d "$dir" ]] || continue
        dir="${dir%/}"
        [[ -f "$dir/.vogt-agy-profile" ]] || continue
        printf '%s\t%s\t%s\n' "$(basename "$dir")" "$dir" "$(token_state "$dir")"
    done
}

cmd_check() {
    local name="${1:-}" dir state
    [[ -n "$name" ]] || die "usage: agy-profile check <name>"
    dir="$(profile_dir "$name")"
    [[ -d "$dir" ]] || die "no profile '$name' at $dir"
    state="$(token_state "$dir")"
    case "$state" in
        logged-in) printf 'profile %s: token file present, mode 600\n' "$name" ;;
        no-login) die "profile $name: no token file; run agy-profile login $name" ;;
        *) die "profile $name: token file mode is not 600 ($state); chmod 600 it" ;;
    esac
}

case "${1:-}" in
    prepare)
        shift
        cmd_prepare "$@"
        ;;
    login)
        cmd_login "${2:-}"
        ;;
    path)
        profile_dir "${2:-}"
        ;;
    env)
        dir="$(profile_dir "${2:-}")"
        printf 'export HOME=%q\n' "$dir"
        printf 'export AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1\n'
        printf 'export AGY_CLI_DISABLE_AUTO_UPDATE=true\n'
        ;;
    list)
        cmd_list
        ;;
    check)
        cmd_check "${2:-}"
        ;;
    *)
        sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//' >&2
        exit 2
        ;;
esac
