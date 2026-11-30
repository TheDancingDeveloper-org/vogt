"""The session engine's HTTP routes, each answered for on MCP.

The core's own operations reach MCP by construction: one registry generates
REST, MCP and the CLI. The engine's routes do not — they are Rust handlers
the PWA calls directly — so an engine route the GUI gained could leave agents
with no way to do what a person can (renaming a session was exactly that).
This module is the parity rule for that half:

- `ENGINE_COUNTERPARTS` names, for each engine route an agent should be able
  to reach, the registry operation that is its MCP counterpart — the core
  operation that proxies it, or one that serves the same need.
- `ENGINE_ONLY` names every other engine route with the reason it has no
  counterpart.

`tests/test_engine_parity.py` reads the engine's router and fails when a route
is in neither table, when an entry names a route that no longer exists, or
when a counterpart is not a registered operation on MCP. Keys are
`"METHOD /path"` exactly as `engine/server/src/app.rs` writes the path.
"""

from __future__ import annotations

from collections.abc import Mapping

#: Engine route -> the registry operation that is its MCP counterpart.
ENGINE_COUNTERPARTS: Mapping[str, str] = {
    "GET /api/sessions": "session.list",
    "POST /api/sessions": "session.start",
    "GET /api/session-templates": "session.template_list",
    # The raw scrollback the GUI paints a terminal from; an agent reads the
    # rendered screen, or the log for more than one screen.
    "GET /api/sessions/{id}": "session.screen",
    "PATCH /api/sessions/{id}": "session.rename",
    "DELETE /api/sessions/{id}": "session.remove",
    "GET /api/sessions/sweep": "session.sweep",
    "GET /api/sessions/{id}/screen": "session.screen",
    "GET /api/sessions/{id}/replies": "session.last_reply",
    "POST /api/sessions/{id}/kill": "session.stop",
    "POST /api/sessions/{id}/input": "session.input",
    "GET /api/sessions/{id}/wait": "session.wait",
    "GET /api/sessions/changes": "session.changes",
    "GET /api/sessions/wait-any": "session.wait_any",
    "POST /api/sessions/{id}/blocked": "session.report_blocked",
    "POST /api/sessions/{id}/answer": "session.answer",
    "POST /api/sessions/{id}/hibernate": "session.hibernate",
    "POST /api/sessions/{id}/wake": "session.wake",
    "POST /api/sessions/{id}/keep-awake": "session.keep_awake",
    "POST /api/sessions/{id}/role": "session.set_role",
    "POST /api/sessions/{id}/work-item": "session.bind_work",
    "GET /api/sessions/{id}/grants": "session.grant_list",
    # A grant reaches the engine only once a person approves it.
    "POST /api/sessions/{id}/grants": "session.grant_decide",
    "DELETE /api/sessions/{id}/grants/{grant_id}": "session.grant_revoke",
    "GET /api/status": "engine.status",
    "GET /api/auth/check": "auth.whoami",
    "GET /api/agent-clis": "agent_cli.list",
    "POST /api/agent-clis/{tool}": "agent_cli.update",
    # Provider admin and workspace bookkeeping: the GUI configures providers
    # and cleans workspaces through the engine, and the same two things are
    # registry operations, so the CLI, REST and MCP reach them as well.
    "GET /api/llm-providers": "llm_provider.list",
    "POST /api/llm-providers": "llm_provider.set",
    "POST /api/llm-providers/remove": "llm_provider.remove",
    "GET /api/agent-auth/manifest": "agent_auth.manifest",
    "POST /api/agent-auth/manifest/check": "agent_auth.policy_check",
    "GET /api/workspaces": "workspace.list",
    "POST /api/workspaces/clean": "workspace.clean",
    "GET /api/history/sessions": "session.history_list",
    "GET /api/history/search": "session.search_output",
    "GET /api/history/{id}": "session.history_list",
    "GET /api/history/{id}/log": "session.log_tail",
    "GET /api/history/{id}/download": "session.log_tail",
    # Quick chats (WI-1097).
    "GET /api/chats": "chat.list",
    "POST /api/chats": "chat.create",
    "GET /api/chats/{id}": "chat.get",
    "POST /api/chats/{id}/messages": "chat.send",
    # Only a person answers; an agent's chat.decide is refused, as its
    # session.answer to a permission prompt is.
    "POST /api/chats/{id}/approvals/{approval_id}": "chat.decide",
    "POST /api/chats/{id}/model": "chat.set_model",
    "POST /api/chats/{id}/interrupt": "chat.interrupt",
    "POST /api/chats/{id}/archive": "chat.archive",
    "POST /api/chats/{id}/promote": "chat.promote",
    # The live event stream; chat.send waits for the reply and chat.get
    # reads the same record, which is MCP's request/response shape for it.
    "GET /api/chats/{id}/events": "chat.get",
}

_PROBE = (
    "A liveness/readiness probe or a path the front door forwards to the "
    "core's own health routes; a supervisor's concern, and `status` / "
    "`instance.diagnostics` are the agent's view of the same thing."
)
_BOOTSTRAP = (
    "Browser bootstrap, answered before the caller holds any credential "
    "(public config, first-run install, password login). An MCP caller "
    "already holds a token; `auth.whoami` and `connect` are its equivalents."
)
_FRONT_DOOR = (
    "The front door to the core's own REST or MCP surface. Every operation "
    "behind it is a registry operation, on MCP by construction."
)
_FALLBACK = (
    "Routing fallbacks: the `/api` namespace's 404 and the embedded PWA's "
    "assets. Not operations."
)
_PUSH = (
    "Device notification plumbing: a subscription is a browser's or phone's "
    "push endpoint, which an agent does not have, and test/flush operate that "
    "device fan-out. Agents read the same signal through `notifications` and "
    "`inbox.list`."
)
_ASSISTANT = (
    "The in-app assistant is itself an agent loop over these MCP tools whose "
    "every effector waits for a person's on-screen approval. Letting an MCP "
    "agent message it, resolve its actions or reset it would let one agent "
    "approve another's actions — the person-only gate this surface exists "
    "for. Speech (stt/tts, the live call) is audio for the person's device."
)
_PWA_ONLY = (
    "The PWA's own transport: its diagnostics log, the server-sent event "
    "stream and the terminal WebSocket (which also carries resize). MCP is "
    "request/response; `events.list`, `session.wait`, `session.screen` and "
    "`session.input` are its counterparts for the same information."
)
_WORKSPACE = (
    "The workspace file and git browser. An agent runs in a session inside "
    "the workspace and has the files and git directly. Over MCP these would "
    "give any remote token holder a tree read/write channel that the engine "
    "gates on `sessions`, `filesystem-write` and `git-write` (WI-1020) and "
    "that the core's own engine credential deliberately does not hold."
)
_SESSION_FILES = (
    "One session's own file browser (WI-4867): the GUI's view of a host "
    "session's cwd or a pod session's tree, which the pod's session agent "
    "serves. An agent runs inside that workspace and has its files directly. "
    "Over MCP these would give a remote token holder a read/write channel "
    "into another session's tree, which the engine gates on `sessions` and "
    "`filesystem-write` and the core's engine credential does not hold."
)
_CLIENT_DIAG = (
    "The PWA's terminal performance trace (WI-4950): `POST /api/client-diag` "
    'stores what "Send diagnostics" uploads (sizes and timings, no terminal '
    "text) and the `GET` reads it back for an agent holding a `sessions` "
    "token. Read it with `scripts/summarise_client_diag.py`; an MCP operation "
    "for it is tracked on WI-4950."
)
_GUI = (
    "`gui-control` is arbitrary code execution as the pod user (ENGINE.md "
    "§auth). The core's engine credential does not hold it, and an agent "
    "that needs a process starts a session."
)
_AGENT_TASKS = (
    "Scheduled agent tasks. Writes need `agent-tasks-write`, which is "
    "arbitrary code execution and is deliberately not held by the core's "
    "engine credential, and answering a task's gate is the only path that "
    "approves it. Putting them on MCP is an operator decision about that "
    "credential, tracked as WI-1095; until then agents start sessions."
)
_HISTORY_WRITE = (
    "Deleting archived session history. The archive is the record of what "
    "sessions — agents included — did, so erasing it is a person's call, and "
    "`history-write` is deliberately not held by the core's engine "
    "credential."
)
_AGENT_STREAM = (
    "The engine's relay for an outbound pod agent: `bootstrap` mints the "
    "per-session stream token and the `/sessions/{id}/agent` socket carries "
    "that agent's output frames. Agent plumbing rather than an operation a "
    "person or another agent performs; the session's own view of it is "
    "`session.screen`."
)
_POD_FILES = (
    "A session pod's own containers, not a person or another agent: its init "
    "container fetches the installed guidance tree it will work from "
    "(WI-4127), its session agent writes back project memory, and before the "
    "pod goes — an explicit stop or a hibernation — that agent uploads its "
    "uncommitted work as a salvage (WI-3371, WI-4132). Each presents the "
    "per-pod bootstrap credential or the per-session stream token its pod "
    "holds (the engine withholds its own bearer from sessions), and carries "
    "only that pod's files. An agent's equivalent is the session it runs in: "
    "its workspace, and `session.commit_for` for work it means to keep."
)
_POD_OPENCODE_REPLIES = (
    "A pod opencode session's own agent uploads the redacted assistant text "
    "of its replies (WI-4291) with the per-pod credential, so the engine can "
    "answer `session.last_reply` for a pod whose store stays in the pod. "
    "Pod-internal; an agent reads the result through `session.last_reply`."
)
_SESSION_SELF = (
    "A session's own calls with its per-session broker token (secret "
    "fetch/store, launch report, its conversation, its project-policy "
    "check, its grants), or the engine-side record of the conversation a "
    "session runs. Made by the session's launcher and hooks, not by a "
    "person or another agent."
)

_HIBERNATION_POLICY = (
    "The hibernation watcher's live caps (WI-4457), read and changed in the "
    "GUI. A change is limited to a person or an oversight session "
    "(`require_policy_authority`), and this first slice keeps the caps off "
    "MCP; exposing them as a tool is a later slice, once the bulk session "
    "sweep that uses them exists."
)

#: Engine route -> why it has no MCP counterpart.
_POD_PLACEMENT_POLICY = (
    "the engine's pod placement policy (WI-5002): node allowlist, resource "
    "profiles and capability approvals, read by anyone with `sessions` and "
    "changed by a person only; a core MCP counterpart is WI-5002 follow-up"
)

ENGINE_ONLY: Mapping[str, str] = {
    "GET /healthz": _PROBE,
    "GET /readyz": _PROBE,
    "GET /version": _PROBE,
    "GET /connection-info": _PROBE,
    "GET /health/ready": _PROBE,
    "GET /health/live": _PROBE,
    "GET /api/hibernation/policy": _HIBERNATION_POLICY,
    "PUT /api/hibernation/policy": _HIBERNATION_POLICY,
    "GET /api/pod-placement/policy": _POD_PLACEMENT_POLICY,
    "PUT /api/pod-placement/policy": _POD_PLACEMENT_POLICY,
    "GET /api/config": _BOOTSTRAP,
    "GET /api/install/status": _BOOTSTRAP,
    "POST /api/install/bootstrap": _BOOTSTRAP,
    "POST /api/auth/login": _BOOTSTRAP,
    "ANY /api/vogt": _FRONT_DOOR,
    "ANY /api/vogt/": _FRONT_DOOR,
    "ANY /api/vogt/{*path}": _FRONT_DOOR,
    "ANY /mcp": _FRONT_DOOR,
    "ANY /mcp/": _FRONT_DOOR,
    "ANY /mcp/{*path}": _FRONT_DOOR,
    "ANY /api": _FALLBACK,
    "ANY /api/": _FALLBACK,
    "ANY /api/{*path}": _FALLBACK,
    "GET /": _FALLBACK,
    "GET /{*path}": _FALLBACK,
    "GET /api/push/public-key": _PUSH,
    "POST /api/push/subscribe": _PUSH,
    "POST /api/push/update": _PUSH,
    "POST /api/push/unsubscribe": _PUSH,
    "GET /api/push/list": _PUSH,
    "POST /api/push/test": _PUSH,
    "POST /api/push/flush-digests": _PUSH,
    "POST /api/assistant/message": _ASSISTANT,
    "POST /api/assistant/actions/{id}": _ASSISTANT,
    "PATCH /api/assistant/actions/{id}": _ASSISTANT,
    "GET /api/assistant/history": _ASSISTANT,
    "GET /api/assistant/log": _ASSISTANT,
    "POST /api/assistant/reset": _ASSISTANT,
    "POST /api/assistant/stt": _ASSISTANT,
    "POST /api/assistant/tts": _ASSISTANT,
    "GET /api/assistant/call": _ASSISTANT,
    "POST /api/client-log": _PWA_ONLY,
    "GET /api/events": _PWA_ONLY,
    "GET /api/sessions/{id}/attach": _PWA_ONLY,
    "GET /api/files": _WORKSPACE,
    "PUT /api/files": _WORKSPACE,
    "PUT /api/files/upload": _WORKSPACE,
    "POST /api/files/op": _WORKSPACE,
    "GET /api/files/download": _WORKSPACE,
    "POST /api/client-diag": _CLIENT_DIAG,
    "GET /api/sessions/{id}/client-diag": _CLIENT_DIAG,
    "GET /api/sessions/{id}/files": _SESSION_FILES,
    "PUT /api/sessions/{id}/files": _SESSION_FILES,
    "PUT /api/sessions/{id}/files/upload": _SESSION_FILES,
    "POST /api/sessions/{id}/files/op": _SESSION_FILES,
    "GET /api/sessions/{id}/files/download": _SESSION_FILES,
    "GET /api/sessions/{id}/dir": _SESSION_FILES,
    "GET /api/sessions/{id}/tree": _SESSION_FILES,
    "GET /api/dir": _WORKSPACE,
    "GET /api/tree": _WORKSPACE,
    "GET /api/search": _WORKSPACE,
    "GET /api/search/files": _WORKSPACE,
    "GET /api/git/status": _WORKSPACE,
    "GET /api/git/diff": _WORKSPACE,
    "GET /api/git/log": _WORKSPACE,
    "GET /api/git/branch": _WORKSPACE,
    # One route, several ops. `land` (WI-1341) is reached only through the
    # core: "POST /api/git/op (Land)" is `work.land`, which checks the caller
    # and the verdict and sends it with the core's own credential, as
    # `session.commit_for` sends `commit`. The rest stay workspace-only.
    "POST /api/git/op": _WORKSPACE,
    "POST /api/gui/launch": _GUI,
    "GET /api/gui/processes": _GUI,
    "POST /api/gui/kill": _GUI,
    "GET /api/agent-tasks": _AGENT_TASKS,
    "POST /api/agent-tasks": _AGENT_TASKS,
    "GET /api/agent-tasks/{id}": _AGENT_TASKS,
    "PATCH /api/agent-tasks/{id}": _AGENT_TASKS,
    "DELETE /api/agent-tasks/{id}": _AGENT_TASKS,
    "POST /api/agent-tasks/{id}/pause": _AGENT_TASKS,
    "POST /api/agent-tasks/{id}/resume": _AGENT_TASKS,
    "POST /api/agent-tasks/{id}/run": _AGENT_TASKS,
    "POST /api/agent-tasks/{id}/steer": _AGENT_TASKS,
    "POST /api/agent-tasks/{id}/gates/{gate_id}/answer": _AGENT_TASKS,
    "POST /api/agent-tasks/artifacts/cleanup": _AGENT_TASKS,
    "POST /api/history/cleanup": _HISTORY_WRITE,
    "DELETE /api/history/{id}": _HISTORY_WRITE,
    "POST /api/sessions/{id}/conversation": _SESSION_SELF,
    "POST /api/agent-auth/fetch/{var}": _SESSION_SELF,
    "POST /api/agent-auth/store/{var}": _SESSION_SELF,
    "POST /api/agent-auth/launch-report": _SESSION_SELF,
    "POST /api/agent-auth/conversation": _SESSION_SELF,
    "POST /api/agent-auth/policy-check": _SESSION_SELF,
    "POST /api/agent-auth/github-check/{var}": _SESSION_SELF,
    "GET /api/sessions/{id}/grant-check": _SESSION_SELF,
    "GET /api/agent-auth/grants": _SESSION_SELF,
    "GET /api/agent-auth/git-credential": (
        "session-local credential fetch; the MCP counterpart is session.grant_request"
    ),
    "POST /api/agent-auth/store/{var}/bundle-file": _SESSION_SELF,
    "POST /api/agent-auth/bootstrap": _AGENT_STREAM,
    "GET /api/agent-auth/sessions/{id}/agent": _AGENT_STREAM,
    "GET /api/agent-auth/sessions/{id}/workspace": _POD_FILES,
    "POST /api/agent-auth/store/bundle/salvage": _POD_FILES,
    "POST /api/agent-auth/store/bundle/memory": _POD_FILES,
    "POST /api/agent-auth/store/bundle/opencode-replies": _POD_OPENCODE_REPLIES,
}
