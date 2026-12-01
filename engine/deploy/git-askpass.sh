#!/bin/sh
set -eu
# Host is the exact hostname, not a substring.
# github.com.example and notgithub.com do not receive the GitHub token, and
# only the exact Forgejo host (FORGEJO_URL, falling back to GITEA_HOST)
# receives FORGEJO_TOKEN.
extract_host() {
  h=${1:-}
  case "$h" in
    *://*) h=${h##*://} ;;
  esac
  h=${h%%/*}
  h=${h%%\?*}
  h=${h##*@}
  h=${h%%:*}
  h=${h%\'}
  h=${h#\'}
  printf '%s' "$h" | tr '[:upper:]' '[:lower:]'
}

prompt=${1:-}
host=$(extract_host "$prompt")

forgejo_host=""
forgejo_base=${FORGEJO_URL:-${GITEA_HOST:-}}
case "$forgejo_base" in
  [Hh][Tt][Tt][Pp][Ss]://*|[Hh][Tt][Tt][Pp]://*)
    forgejo_host=$(extract_host "$forgejo_base")
    ;;
esac

# No token in the environment (WI-1331): ask the broker for an approved
# `git:<host>` grant, only at a Password prompt so a `once` grant is spent once
# per push. Prints the token line (the helper's second line); silent exit 1 on
# any refusal. The value is never logged and never on argv.
# Session pods carry VOGT_ENGINE_URL rather than VOGT_ENGINE_BROKER_URL
# (matching `vogt-agent-auth`'s `broker_url()`).
broker_password() {
  [ -n "${VOGT_ENGINE_BROKER_URL:-${VOGT_ENGINE_URL:-}}" ] || exit 1
  cred=$(vogt-agent-auth git-credential "$1" 2>/dev/null) || exit 1
  token=$(printf '%s\n' "$cred" | sed -n '2p')
  [ -n "$token" ] || exit 1
  printf '%s\n' "$token"
}

case "$prompt" in
  *[Uu]sername*)
    if [ "$host" = "github.com" ]; then
      printf '%s\n' x-access-token
    else
      printf '%s\n' git
    fi
    ;;
  *[Pp]assword*)
    if [ "$host" = "github.com" ]; then
      if [ -n "${ENGINE_WORKTREE_FETCH_TOKEN:-}" ]; then
        printf '%s\n' "$ENGINE_WORKTREE_FETCH_TOKEN"
      elif [ -n "${GH_TOKEN:-}" ]; then
        printf '%s\n' "$GH_TOKEN"
      else
        broker_password "$host"
      fi
    elif [ -n "$forgejo_host" ] && [ "$host" = "$forgejo_host" ]; then
      # GIT_AUTH_TOKEN is the dedicated git HTTP credential when a deployment
      # separates it from a REST/package FORGEJO_TOKEN; fall back to
      # FORGEJO_TOKEN when only that token is configured for this Forgejo host.
      if [ -n "${GIT_AUTH_TOKEN:-}" ]; then
        printf '%s\n' "$GIT_AUTH_TOKEN"
      elif [ -n "${FORGEJO_TOKEN:-}" ]; then
        printf '%s\n' "$FORGEJO_TOKEN"
      else
        broker_password "$host"
      fi
    else
      if [ -n "${GIT_AUTH_TOKEN:-}" ]; then
        printf '%s\n' "$GIT_AUTH_TOKEN"
      else
        broker_password "$host"
      fi
    fi
    ;;
  *)
    exit 1
    ;;
esac
