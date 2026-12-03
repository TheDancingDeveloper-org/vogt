---
name: spawn-agy-session
description: Use when asked to spawn, open, or launch an Antigravity (`agy`) session through Vogt MCP `session_start`, including starting one under a named agy account or starting a clean idle session that waits for operator instructions.
---

# Spawn an Antigravity (agy) session

Launch an Antigravity CLI session with the Vogt MCP `session_start` tool. Full
background: `docs/ENGINE.md`, "Antigravity (agy) accounts and session launch".

## 1. Required parameters

- `template="agy"`: the built-in `Antigravity (protected)` template. It is
  pod-only; it does not run on a host.
- `project="<slug>"`, or `work_item` when the session is for one work item.
- Leave `role` at its default (`worker`). An agent caller cannot pass
  `role="oversight"`.

## 2. Choose the account

`account` selects which stored Antigravity login the pod signs in with. The
allowlist is the engine's `ENGINE_AGENT_AGY_ACCOUNTS` (WI-5026, WI-5001).

- `account` is a short lowercase identifier matching
  `[a-z0-9][a-z0-9_-]{0,31}`, such as `workspace` or `agy2`. It is **not** an
  email address.
- Omit `account` to use the pod default: `VOGT_AGY_ACCOUNT`, else `workspace`.
- An account that is not configured is refused with HTTP 400 naming the
  configured allowlist. The engine never falls back silently to another login.
- If the operator names an email address or a subscription tier instead of a
  slug, find the mapping rather than guessing: `cadastre` (`lookup`,
  `context_for`), the workspace charter (`vogt.charter_get`), or Vogt work items
  (`vogt.work_list`). If none records it, ask the operator.

## 3. Pitfalls

- **Omit `purpose`.** Dispatch profiles such as `purpose="implement"` pin a
  Claude model alias (`sonnet`), which agy cannot run (WI-5050).
- **Clean idle session** that waits for operator input: set `autopilot=false`,
  omit `task`, and give a neutral `reason`, for example
  `"Stand by for operator instructions (clean agy session)."`.
  `session_start` uses `reason` as the brief's `Task` when `task` is omitted, so
  a `reason` that reads like work becomes the session's assignment.

## 4. Example

```json
{
  "template": "agy",
  "project": "<slug>",
  "account": "workspace",
  "autopilot": false,
  "reason": "Stand by for operator instructions (clean agy session)."
}
```

## 5. Verify before reporting ready

1. Poll `vogt.session_screen(id=<session id>)` until the Antigravity CLI has
   finished signing in. It shows its login screen if the token fetch failed.
2. Confirm the banner shows the expected signed-in account or tier, the model,
   and the working directory.
3. Report the session id and those three facts. If the banner shows a login
   screen or the wrong account, say so; do not report the session ready.

A successor session (context rotation or budget hand-off) currently starts on
the default account, not the original's (WI-5027). Re-check its banner.
