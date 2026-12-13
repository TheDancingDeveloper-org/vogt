#!/bin/sh
# vogt-graft-checkpoint: commit a pod session's uncommitted graft work as a
# draft on the graft server (WI-5564), so a pod that is deleted, hibernated,
# evicted or stopped at its deadline does not take that work with it.
#
#   vogt-graft-checkpoint [--reason WHY]        one checkpoint, then exit
#   vogt-graft-checkpoint --loop [--reason WHY] one every
#                                               VOGT_GRAFT_CHECKPOINT_INTERVAL
#                                               seconds (default 900, 0 = off)
#
# The session entrypoint writes the state file (the workspace root and the
# token file's path, never a token) once its graft clone succeeds; without it
# this script does nothing. It runs as the pod's preStop hook, so it never
# fails: every outcome exits 0, and each graft call is time-bounded below the
# pod's termination grace period.
#
# A checkpoint is an ordinary draft on the session's stack, with the message
# "vogt checkpoint (<reason>)". A session that resumes keeps working on top
# of it; squash checkpoints into the real change (`g stack squash`) before
# `g land`.
set -u
reason=periodic
loop=0
while [ $# -gt 0 ]; do
  case "$1" in
    --reason) reason=${2:-periodic}; shift ;;
    --loop) loop=1 ;;
    *) printf 'vogt-graft-checkpoint: unknown argument %s\n' "$1" >&2; exit 0 ;;
  esac
  shift
done
case "$reason" in ''|*[!A-Za-z0-9._-]*) reason=checkpoint ;; esac
state=${VOGT_GRAFT_CHECKPOINT_STATE:-/run/vogt/graft-checkpoint.env}
timeout_s=${VOGT_GRAFT_CHECKPOINT_TIMEOUT:-60}
say() { printf 'vogt-graft-checkpoint: %s\n' "$1" >&2; }

checkpoint() {
  [ -r "$state" ] || return 0
  dir=$(sed -n 's/^dir=//p' "$state" | head -n1)
  token=$(sed -n 's/^token=//p' "$state" | head -n1)
  [ -n "$dir" ] && [ -d "$dir/.graft" ] || return 0
  [ -n "$token" ] && [ -r "$token" ] || { say "no readable graft token; skipped"; return 0; }
  # One checkpoint at a time: the periodic loop and the preStop hook can meet.
  lock="$state.lock"
  mkdir "$lock" 2>/dev/null || { say "another checkpoint is running; skipped"; return 0; }
  out=$(cd "$dir" && timeout "$timeout_s" graft status 2>&1) || {
    say "graft status failed; skipped: $(printf '%s' "$out" | tail -n1 | cut -c1-200)"
    rmdir "$lock" 2>/dev/null; return 0
  }
  if [ "$(printf '%s\n' "$out" | tail -n1)" = clean ]; then
    rmdir "$lock" 2>/dev/null; return 0
  fi
  stamp=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  if out=$(timeout "$timeout_s" graft commit -C "$dir" --token-file "$token" \
      --author-kind agent --meta "vogt.checkpoint=$reason" \
      -m "vogt checkpoint ($reason): uncommitted work at $stamp" 2>&1); then
    say "committed a $reason checkpoint draft"
  else
    say "checkpoint commit failed: $(printf '%s' "$out" | tail -n1 | cut -c1-200)"
  fi
  rmdir "$lock" 2>/dev/null
  return 0
}

if [ "$loop" = 1 ]; then
  interval=${VOGT_GRAFT_CHECKPOINT_INTERVAL:-900}
  case "$interval" in ''|*[!0-9]*) say "VOGT_GRAFT_CHECKPOINT_INTERVAL must be whole seconds; periodic checkpoints off"; exit 0 ;; esac
  [ "$interval" -gt 0 ] || exit 0
  while :; do
    sleep "$interval"
    checkpoint
  done
fi
checkpoint
exit 0
