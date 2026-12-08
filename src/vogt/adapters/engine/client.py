"""A small client for the session engine's API.

Built on `urllib` rather than a third-party HTTP library, for the reason the
GitHub adapter gives: this is an optional adapter making a handful of
requests, and the core must stay installable and fully functional without
it (NFR-PO1, NFR-PO3).

The token is read from a *file* and never from argv or a URL, and it
carries only the engine's `sessions` capability — Vogt starts and stops
terminals; it has no business writing that pod's files.
"""

from __future__ import annotations

import json
import urllib.error
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Protocol

from vogt.errors import (
    Conflict,
    GrantRefused,
    InvalidRequest,
    NotFound,
    PersonRequired,
    VogtError,
)

USER_AGENT = "vogt"
DEFAULT_TIMEOUT_SECONDS = 20


class Transport(Protocol):
    """How this client actually talks, so tests never need an engine.

    Carries method and body as well as the URL, because what a test of
    `session.start` has to assert is the *spec that was sent* — the working
    directory above all. A transport that only saw the URL could not
    tell a session opened in the registry's tree from one opened in `$HOME`.
    """

    def __call__(
        self,
        url: str,
        headers: dict[str, str],
        body: bytes = b"",
        method: str = "GET",
    ) -> tuple[int, bytes]: ...


class EngineUnavailable(VogtError):
    """The engine could not be reached, or refused the request.

    Never fatal to anything but the session operations: a Vogt with no
    reachable engine still answers every question it ever answered. The
    inverse — an engine with no core — is the engine's own concern.
    """

    code = "engine_unavailable"
    http_status = 502


class EngineAuthRefused(VogtError):
    """The engine answered 401/403: it is up, and refused this credential.

    Deliberately not an `EngineUnavailable`. The many callers that degrade an
    unreachable engine to an empty list or a "not answering" note would
    otherwise pass a refusal off as an empty result. Unreachable still
    degrades; a refused credential fails loudly (code `unauthenticated` /
    `forbidden`), the same as the core's own 401/403.
    """

    def __init__(self, message: str, status: int) -> None:
        super().__init__(message)
        self.status = status
        self.code = "unauthenticated" if status == 401 else "forbidden"
        self.http_status = 401 if status == 401 else 403


@dataclass(frozen=True)
class EngineApproval:
    """A permission dialog an agent CLI is showing (engine `ApprovalPrompt`).

    Read off the rendered screen by the engine. `command_excerpt` is terminal
    output — untrusted data, shown, never acted on.
    """

    question: str
    command_excerpt: str
    detected_at: str
    deadline_seconds: int | None = None
    deadline_at: str | None = None
    kind: str = "permission"
    #: `(number, label, selected)` per option, in menu order.
    options: tuple[tuple[int, str, bool], ...] = ()

    @classmethod
    def from_payload(cls, payload: object) -> EngineApproval | None:
        if not isinstance(payload, dict):
            return None
        return cls(
            question=str(payload.get("question", "")),
            command_excerpt=str(payload.get("command_excerpt", "")),
            detected_at=str(payload.get("detected_at", "")),
            deadline_seconds=_optional_int(payload.get("deadline_seconds")),
            deadline_at=_optional_str(payload.get("deadline_at")),
            kind=str(payload.get("kind") or "permission"),
            options=tuple(
                (
                    int(o.get("number", 0)),
                    str(o.get("label", "")),
                    o.get("selected") is True,
                )
                for o in payload.get("options") or []
                if isinstance(o, dict)
            ),
        )


@dataclass(frozen=True)
class EngineBlocked:
    """An agent's own report that it is blocked on a person (engine
    `BlockedReport`). The text is the agent's: untrusted data."""

    reason: str
    items: tuple[str, ...] = ()
    since: str | None = None

    @classmethod
    def from_payload(cls, payload: object) -> EngineBlocked | None:
        if not isinstance(payload, dict):
            return None
        items = payload.get("items")
        return cls(
            reason=str(payload.get("reason", "")),
            items=tuple(str(i) for i in items) if isinstance(items, list) else (),
            since=_optional_str(payload.get("since")),
        )


@dataclass(frozen=True)
class EngineSession:
    """One terminal, as the engine describes it.

    A deliberately partial view: the engine's summary carries scrollback
    positions, continuity badges and more, none of which Vogt stores or
    reasons about. What Vogt needs is an identity, where it is running, and
    whether it is alive — the rest stays the engine's business, and reading
    only these fields is what keeps that true.

    `created_at` is the exception that earns its place: for a session the
    engine holds but Vogt never linked, it is the only honest start time
    there is, so `list_sessions` reads it rather than inventing one.
    """

    id: str
    name: str
    activity: str
    cwd: str
    exit_code: int | None = None
    activity_changed_at: str | None = None
    created_at: str | None = None
    #: Whether the session's process is still running. The engine keeps an
    #: exited session in its list (its output stays readable) until it is
    #: deleted, so being listed is not being alive. Read from the engine's
    #: own `alive` field; an older engine that does not send it is alive
    #: exactly when it reports no exit code.
    alive: bool = True
    #: When the current turn began and when the PTY last printed (RFC 3339);
    #: `None` from an engine that predates them.
    turn_started_at: str | None = None
    last_output_at: str | None = None
    #: When the agent declared itself done under autopilot this turn
    #: (WI-1518); `None` when it has not, or from an engine that predates it.
    done_at: str | None = None
    #: The permission dialog on screen, while `activity` is
    #: `awaiting-approval`.
    approval: EngineApproval | None = None
    #: The agent CLI command the session runs, as the engine displays it.
    command: str | None = None
    #: The agent's blocked report, when it made one.
    blocked: EngineBlocked | None = None
    #: The agent conversation the session runs, when the engine knows its id
    #: (what a wake resumes): the agent CLI and its own id.
    conversation_agent: str | None = None
    conversation_id: str | None = None
    #: Set while the session is hibernated (`activity` `hibernated`).
    hibernation: EngineHibernation | None = None
    #: Pinned awake: never hibernated by the engine's policy.
    keep_awake: bool = False
    #: On autopilot (WI-949), and how often the engine has re-prompted it.
    autopilot: bool = False
    autopilot_nudges: int = 0
    #: What the session is for (WI-957): `worker`, or `oversight` for one
    #: nominated to supervise the others. Absent on the wire means `worker`.
    role: str = "worker"
    #: The work item the session serves, as the engine carries it (WI-998):
    #: an opaque label the core writes on bind, never interpreted by the
    #: engine. For a linked session the core's row is the truth.
    work_item: str | None = None
    #: The process tree's last resource sample (WI-916).
    resources: EngineResources | None = None
    #: The template it was started from, by the name given (WI-919).
    template: str | None = None
    #: The permission posture, when not the default (WI-926).
    permission_mode: str | None = None
    #: Woken without the bypass its screen showed before it hibernated
    #: (WI-2252): a person must grant it again in the terminal.
    posture_lost_on_resume: bool = False
    #: The Claude Code account it runs under, when one was named.
    account: str | None = None
    #: The non-default pod placement it was started with (WI-5002).
    pod_placement: dict[str, Any] | None = None
    #: Active provider quota pause when the engine detected a quota wall (WI-5057).
    quota_paused: dict[str, Any] | None = None
    #: Who asked the session to stop, and why (WI-913).
    stopped_by: str | None = None
    stop_reason: str | None = None
    #: The engine's live reading of the agent transcript (WI-1245), when its
    #: tailer has one. `None` from an engine that predates it, or one that
    #: has not read the transcript yet.
    economics: dict[str, Any] | None = None
    #: The limits the session was started with (WI-1245), when the row carries
    #: them. Absent means no budget; the core does not invent one.
    budget: dict[str, Any] | None = None

    @property
    def hibernated(self) -> bool:
        return self.activity == "hibernated"

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineSession:
        exit_code = payload.get("exit_code")
        alive = payload.get("alive")
        conversation = payload.get("conversation")
        conversation = conversation if isinstance(conversation, dict) else {}
        return cls(
            id=str(payload.get("id", "")),
            name=str(payload.get("name", "")),
            activity=str(payload.get("activity", "unknown")),
            cwd=str(payload.get("cwd", "")),
            exit_code=exit_code,
            activity_changed_at=_optional_str(payload.get("activity_changed_at")),
            created_at=_optional_str(payload.get("created_at")),
            alive=bool(alive) if isinstance(alive, bool) else exit_code is None,
            turn_started_at=_optional_str(payload.get("turn_started_at")),
            last_output_at=_optional_str(payload.get("last_output_at")),
            done_at=_optional_str(payload.get("done_at")),
            approval=EngineApproval.from_payload(payload.get("approval")),
            command=_optional_str(payload.get("command")),
            blocked=EngineBlocked.from_payload(payload.get("blocked")),
            conversation_agent=_optional_str(conversation.get("agent")),
            conversation_id=_optional_str(conversation.get("id")),
            hibernation=EngineHibernation.from_payload(payload.get("hibernation")),
            keep_awake=payload.get("keep_awake") is True,
            autopilot=payload.get("autopilot") is True,
            autopilot_nudges=_nudges(payload.get("autopilot_nudges")),
            role="oversight" if payload.get("role") == "oversight" else "worker",
            work_item=_optional_str(payload.get("work_item")),
            resources=EngineResources.from_payload(payload.get("resources")),
            template=_optional_str(payload.get("template")),
            permission_mode=_optional_str(payload.get("permission_mode")),
            posture_lost_on_resume=payload.get("posture_lost_on_resume") is True,
            account=_optional_str(payload.get("account")),
            pod_placement=payload.get("pod_placement")
            if isinstance(payload.get("pod_placement"), dict)
            else None,
            quota_paused=payload.get("quota_paused")
            if isinstance(payload.get("quota_paused"), dict)
            else None,
            stopped_by=_optional_str((payload.get("stop") or {}).get("by"))
            if isinstance(payload.get("stop"), dict)
            else None,
            stop_reason=_optional_str((payload.get("stop") or {}).get("reason"))
            if isinstance(payload.get("stop"), dict)
            else None,
            economics=payload.get("economics")
            if isinstance(payload.get("economics"), dict)
            else None,
            budget=payload["budget"]
            if isinstance(payload.get("budget"), dict)
            else None,
        )


@dataclass(frozen=True)
class EngineResources:
    """What a session's process tree held at the engine's last sample."""

    rss_bytes: int
    cpu_pct: float
    processes: int
    sampled_at: str
    over_threshold: bool = False

    @classmethod
    def from_payload(cls, payload: object) -> EngineResources | None:
        if not isinstance(payload, dict):
            return None
        rss = payload.get("rss_bytes")
        cpu = payload.get("cpu_pct")
        procs = payload.get("processes")
        if not isinstance(rss, int):
            return None
        return cls(
            rss_bytes=rss,
            cpu_pct=float(cpu) if isinstance(cpu, (int, float)) else 0.0,
            processes=procs if isinstance(procs, int) else 0,
            sampled_at=str(payload.get("sampled_at", "")),
            over_threshold=payload.get("over_threshold") is True,
        )


@dataclass(frozen=True)
class EngineHibernation:
    """When and why the engine hibernated a session (engine `Hibernation`).

    `trigger` is `manual`, `idle`, `memory`, `shutdown` or `recovered` (found
    at the engine's boot without a process). `resumable` is false only for
    a shell hibernated on request, which wakes as a fresh process.
    """

    at: str
    trigger: str
    resumable: bool = True
    reason: str | None = None
    #: The session this one's work was handed to, when the hibernate named one.
    superseded_by: str | None = None

    @classmethod
    def from_payload(cls, payload: object) -> EngineHibernation | None:
        if not isinstance(payload, dict):
            return None
        return cls(
            at=str(payload.get("at", "")),
            trigger=str(payload.get("trigger", "")),
            resumable=payload.get("resumable") is not False,
            reason=_optional_str(payload.get("reason")),
            superseded_by=_optional_str(payload.get("superseded_by")),
        )


@dataclass(frozen=True)
class EngineSweepEntry:
    """One row of `GET /api/sessions/sweep`: a session and its screen's tail."""

    session: EngineSession
    screen_tail: tuple[str, ...] = ()
    ready: bool = False

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineSweepEntry:
        summary = payload.get("summary")
        tail = payload.get("screen_tail")
        return cls(
            session=EngineSession.from_payload(
                summary if isinstance(summary, dict) else {}
            ),
            screen_tail=tuple(str(line) for line in tail)
            if isinstance(tail, list)
            else (),
            ready=payload.get("ready") is True,
        )


@dataclass(frozen=True)
class EngineArchivedSession:
    """One terminal that has ended, as the engine's history records it.

    The engine archives a session when its process exits: `created_at`,
    `ended_at` and the exit code, in its own SQLite. This is the only place
    a *duration* can be had — Vogt's `stopped_at` says when Vogt asked for a
    kill, which is a different fact and is usually a different moment (
    `SCHEMA.md` §2.6). Absent means the engine has no archive for that id,
    which is "not collected", never "it exited with no code".
    """

    id: str
    created_at: str
    ended_at: str | None = None
    exit_code: int | None = None

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineArchivedSession:
        return cls(
            id=str(payload.get("id", "")),
            created_at=str(payload.get("created_at", "")),
            ended_at=_optional_str(payload.get("ended_at")),
            exit_code=_optional_int(payload.get("exit_code")),
        )


@dataclass(frozen=True)
class EngineHistorySession:
    """One row of the engine's session-history listing (`SessionMetadata`).

    The fuller shape the history list returns — name and scrollback size on
    top of the `EngineArchivedSession` facts — so a caller browsing history
    can label a session without a second round trip. A live session that the
    history list includes has a NULL `ended_at`/`exit_code`, same as the GUI.
    """

    id: str
    name: str
    created_at: str
    ended_at: str | None = None
    exit_code: int | None = None
    cwd: str | None = None
    command: str | None = None
    scrollback_bytes: int = 0
    template: str | None = None
    role: str | None = None
    conversation_agent: str | None = None
    conversation_id: str | None = None
    resume_template: str | None = None
    work_item: str | None = None

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineHistorySession:
        raw_bytes = payload.get("scrollback_bytes")
        return cls(
            id=str(payload.get("id", "")),
            name=str(payload.get("name", "")),
            created_at=str(payload.get("created_at", "")),
            ended_at=_optional_str(payload.get("ended_at")),
            exit_code=_optional_int(payload.get("exit_code")),
            cwd=_optional_str(payload.get("cwd")),
            command=_optional_str(payload.get("command")),
            scrollback_bytes=raw_bytes if isinstance(raw_bytes, int) else 0,
            template=_optional_str(payload.get("template")),
            role=_optional_str(payload.get("role")),
            conversation_agent=_optional_str(payload.get("conversation_agent")),
            conversation_id=_optional_str(payload.get("conversation_id")),
            resume_template=_optional_str(payload.get("resume_template")),
            work_item=_optional_str(payload.get("work_item")),
        )


@dataclass(frozen=True)
class EngineHistoryMatch:
    """One hit from a session-output search (`SearchResult`).

    `live` distinguishes a match in a *running* session's scrollback (found by
    the engine's on-demand scan) from one in the archived FTS index. The
    snippet is plain text — terminal output is untrusted, so the engine never
    marks it up and neither does anything downstream.
    """

    session_id: str
    session_name: str
    created_at: str
    match_snippet: str
    rank: float = 0.0
    live: bool = False

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineHistoryMatch:
        raw_rank = payload.get("rank")
        return cls(
            session_id=str(payload.get("session_id", "")),
            session_name=str(payload.get("session_name", "")),
            created_at=str(payload.get("created_at", "")),
            match_snippet=str(payload.get("match_snippet", "")),
            rank=float(raw_rank) if isinstance(raw_rank, (int, float)) else 0.0,
            live=bool(payload.get("live", False)),
        )


@dataclass(frozen=True)
class EngineSessionLog:
    """The tail of a session's raw output log (`SessionLogPreview`).

    `text` is the rendered tail (ANSI-stripped when the caller asked for it);
    `bytes`/`total_bytes`/`truncated` describe the raw window that was read, so
    a caller knows whether it is looking at the whole run.
    """

    session_id: str
    text: str
    bytes: int = 0
    total_bytes: int = 0
    truncated: bool = False

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineSessionLog:
        raw_bytes = payload.get("bytes")
        raw_total = payload.get("total_bytes")
        return cls(
            session_id=str(payload.get("session_id", "")),
            text=str(payload.get("text", "")),
            bytes=raw_bytes if isinstance(raw_bytes, int) else 0,
            total_bytes=raw_total if isinstance(raw_total, int) else 0,
            truncated=bool(payload.get("truncated", False)),
        )


@dataclass(frozen=True)
class EngineScreen:
    """A session's current visible screen (`GET /api/sessions/{id}/screen`).

    Rendered lines rather than the raw byte stream: what a person looking at
    the terminal would see now. Fields the engine leaves out stay `None`
    rather than being guessed.
    """

    id: str
    cols: int = 0
    rows: int = 0
    lines: tuple[str, ...] = ()
    cursor_row: int | None = None
    cursor_col: int | None = None
    title: str | None = None
    activity: str | None = None
    alive: bool | None = None
    ready: bool | None = None
    scrollback: tuple[str, ...] = ()
    turn_started_at: str | None = None
    last_output_at: str | None = None
    approval: EngineApproval | None = None
    blocked: EngineBlocked | None = None
    #: The input box (WI-5311): its text and `empty`/`suggestion`/`draft`/
    #: `unknown`, both `None` when the engine reports no box.
    input_text: str | None = None
    input_kind: str | None = None

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineScreen:
        raw_lines = payload.get("lines")
        raw_scrollback = payload.get("scrollback")
        cursor = payload.get("cursor")
        cursor = cursor if isinstance(cursor, dict) else {}
        return cls(
            id=str(payload.get("id", "")),
            cols=_optional_int(payload.get("cols")) or 0,
            rows=_optional_int(payload.get("rows")) or 0,
            lines=tuple(str(line) for line in raw_lines)
            if isinstance(raw_lines, list)
            else (),
            cursor_row=_optional_int(cursor.get("row")),
            cursor_col=_optional_int(cursor.get("col")),
            title=_optional_str(payload.get("title")),
            activity=_optional_str(payload.get("activity")),
            alive=_optional_bool(payload.get("alive")),
            ready=_optional_bool(payload.get("ready")),
            scrollback=tuple(str(line) for line in raw_scrollback)
            if isinstance(raw_scrollback, list)
            else (),
            turn_started_at=_optional_str(payload.get("turn_started_at")),
            last_output_at=_optional_str(payload.get("last_output_at")),
            approval=EngineApproval.from_payload(payload.get("approval")),
            blocked=EngineBlocked.from_payload(payload.get("blocked")),
            input_text=_input_field(payload.get("input"), "text"),
            input_kind=_input_field(payload.get("input"), "kind"),
        )


@dataclass(frozen=True)
class EngineWait:
    """Why `GET /api/sessions/{id}/wait` returned, and the screen then."""

    outcome: str
    matched: bool
    waited_ms: int
    screen: EngineScreen

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineWait:
        screen = payload.get("screen")
        return cls(
            outcome=str(payload.get("outcome", "")),
            matched=bool(payload.get("matched", False)),
            waited_ms=_optional_int(payload.get("waited_ms")) or 0,
            screen=EngineScreen.from_payload(
                screen if isinstance(screen, dict) else {}
            ),
        )


@dataclass(frozen=True)
class EngineChange:
    """One session delta from `GET /api/sessions/changes`."""

    seq: int
    at: str
    session: str
    kind: str
    summary: str

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineChange:
        return cls(
            seq=_optional_int(payload.get("seq")) or 0,
            at=_optional_str(payload.get("at")) or "",
            session=str(payload.get("session", "")),
            kind=str(payload.get("kind", "")),
            summary=str(payload.get("summary", "")),
        )


@dataclass(frozen=True)
class EngineChanges:
    """A page of session deltas since a cursor."""

    changes: tuple[EngineChange, ...]
    next_cursor: int
    truncated: bool

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineChanges:
        raw = payload.get("changes")
        return cls(
            changes=tuple(
                EngineChange.from_payload(row) for row in raw if isinstance(row, dict)
            )
            if isinstance(raw, list)
            else (),
            next_cursor=_optional_int(payload.get("next_cursor")) or 0,
            truncated=bool(payload.get("truncated", False)),
        )


@dataclass(frozen=True)
class EngineWorkspace:
    """One session's workspace block from `GET /api/workspaces` (WI-1340)."""

    session_id: str
    alive: bool
    size_bytes: int | None
    kind: str
    path: str
    repo_root: str
    branch: str
    base_sha: str | None
    base_ref: str | None = None
    cleaned_at: str | None = None

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineWorkspace:
        base_sha = payload.get("base_sha")
        base_ref = payload.get("base_ref")
        cleaned_at = payload.get("cleaned_at")
        return cls(
            session_id=str(payload.get("session_id", "")),
            alive=bool(payload.get("alive", False)),
            size_bytes=_optional_int(payload.get("size_bytes")),
            kind=str(payload.get("kind", "")),
            path=str(payload.get("path", "")),
            repo_root=str(payload.get("repo_root", "")),
            branch=str(payload.get("branch", "")),
            base_sha=base_sha if isinstance(base_sha, str) else None,
            base_ref=base_ref if isinstance(base_ref, str) else None,
            cleaned_at=cleaned_at if isinstance(cleaned_at, str) else None,
        )


@dataclass(frozen=True)
class EngineWaitAny:
    """Why `GET /api/sessions/wait-any` returned."""

    outcome: str
    change: EngineChange | None
    next_cursor: int

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineWaitAny:
        change = payload.get("change")
        return cls(
            outcome=str(payload.get("outcome", "")),
            change=(
                EngineChange.from_payload(change) if isinstance(change, dict) else None
            ),
            next_cursor=_optional_int(payload.get("next_cursor")) or 0,
        )


@dataclass(frozen=True)
class EngineTaskFinding:
    """Something a bound agent-task run reported about itself.

    Today there is exactly one producer: the notify-phrase watcher, which is
    the mechanism a task uses to say "I found something". It has always
    become a push notification; recording it on the run is what lets it also
    become evidence.
    """

    at: str
    text: str
    source: str = "notify-phrase"

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineTaskFinding:
        return cls(
            at=str(payload.get("at", "")),
            text=str(payload.get("text", "")),
            source=str(payload.get("source", "notify-phrase")),
        )


@dataclass(frozen=True)
class EngineTaskRun:
    """One execution of an agent task."""

    id: str
    session_id: str
    started_at: str
    status: str
    completed_at: str | None = None
    exit_code: int | None = None
    summary: str | None = None
    findings: tuple[EngineTaskFinding, ...] = ()

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineTaskRun:
        raw = payload.get("findings")
        findings = raw if isinstance(raw, list) else []
        return cls(
            id=str(payload.get("id", "")),
            session_id=str(payload.get("session_id", "")),
            started_at=str(payload.get("started_at", "")),
            status=str(payload.get("status", "running")),
            completed_at=_optional_str(payload.get("completed_at")),
            exit_code=_optional_int(payload.get("exit_code")),
            summary=_optional_str(payload.get("summary")),
            findings=tuple(
                EngineTaskFinding.from_payload(row)
                for row in findings
                if isinstance(row, dict)
            ),
        )


@dataclass(frozen=True)
class EngineAgentTask:
    """A scheduled agent task, and what Vogt subject it was bound to.

    The binding is carried as the names a person types — a project slug, a
    work-item ref — because the engine has no way to resolve a Vogt id and
    should not learn one. Resolution happens on this side, where the registry
    is.
    """

    id: str
    name: str
    cwd: str | None = None
    project: str | None = None
    work_item: str | None = None
    runs: tuple[EngineTaskRun, ...] = ()

    @property
    def is_bound(self) -> bool:
        return self.project is not None or self.work_item is not None

    @classmethod
    def from_payload(cls, payload: dict[str, Any]) -> EngineAgentTask:
        raw = payload.get("runs")
        runs = raw if isinstance(raw, list) else []
        return cls(
            id=str(payload.get("id", "")),
            name=str(payload.get("name", "")),
            cwd=_optional_str(payload.get("cwd")),
            project=_optional_str(payload.get("vogt_project")),
            work_item=_optional_str(payload.get("vogt_work_item")),
            runs=tuple(
                EngineTaskRun.from_payload(row) for row in runs if isinstance(row, dict)
            ),
        )


def _nudges(value: object) -> int:
    """A nudge count from the engine; anything else is none."""
    return value if isinstance(value, int) and not isinstance(value, bool) else 0


def _optional_str(value: object) -> str | None:
    if value is None:
        return None
    text = str(value).strip()
    return text or None


def _input_field(value: object, key: str) -> str | None:
    """One field of a screen's `input` object; `""` stays `""` (an empty box)."""
    if not isinstance(value, dict):
        return None
    field = value.get(key)
    return field if isinstance(field, str) else None


def _optional_int(value: object) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None


def _optional_bool(value: object) -> bool | None:
    return value if isinstance(value, bool) else None


@dataclass(frozen=True)
class EngineClient:
    """Access to one session engine."""

    base_url: str
    token: str | None = None
    transport: Transport | None = None
    timeout: int = DEFAULT_TIMEOUT_SECONDS
    #: Kept for the error message when a call fails, so an operator is told
    #: which engine did not answer without the token being anywhere near it.
    label: str = field(default="engine")

    @classmethod
    def from_config(
        cls,
        url: str | None,
        token_file: Path | None,
        *,
        transport: Transport | None = None,
    ) -> EngineClient | None:
        """Build a client, or `None` when no engine is configured.

        `None` is an ordinary answer, not an error: a Vogt with no engine is
        the shape v1 shipped in, and the session operations say so rather
        than failing in a way that reads like an outage.
        """
        if not url or not url.strip():
            return None
        token: str | None = None
        if token_file is not None:
            resolved = Path(token_file).expanduser()
            if resolved.is_file():
                token = resolved.read_text(encoding="utf-8").strip() or None
        return cls(base_url=url.strip().rstrip("/"), token=token, transport=transport)

    # -- what Vogt asks of the engine ---------------------------

    def create_session(
        self,
        *,
        name: str,
        command: list[str] | None = None,
        template: str | None = None,
        placement: str | None = None,
        pod_placement: dict[str, Any] | None = None,
        cwd: str,
        env: dict[str, str] | None = None,
        prompt: str | None = None,
        model: str | None = None,
        effort: str | None = None,
        resume: str | None = None,
        permission_mode: str | None = None,
        account: str | None = None,
        autopilot: bool = False,
        role: str = "worker",
        work_item: str | None = None,
        session_ref: str | None = None,
        companion: str | None = None,
        policy: dict[str, Any] | None = None,
        budget: dict[str, Any] | None = None,
        worktree: dict[str, str | bool] | None = None,
        charter: str | None = None,
    ) -> EngineSession:
        """Start a terminal, in `cwd`, running `command`.

        `cwd` is required here even though the engine would default it. The
        default is the engine's `workspace_root`, and a session that opened
        there when Vogt meant a project's tree would be *plausible* and
        wrong — the registry-owned `cwd` rule exists because that is the
        failure worth designing out.
        """
        spec: dict[str, Any] = {"name": name, "cwd": cwd}
        if command:
            spec["command"] = command
        if template:
            # A template *name*, not a command: the engine expands it against
            # its own `session_templates`, because the command a template runs
            # (a `vogt-agent-auth run -- claude` wrapper, say) is that
            # deployment's configuration and not Vogt's to spell out.
            spec["template"] = template
        if placement:
            spec["placement"] = placement
        if pod_placement:
            # WI-5002: node, resources and capabilities; the engine checks
            # them against the operator's policy and the caller's standing.
            spec["pod_placement"] = pod_placement
        if prompt:
            # The engine writes this to a file on its own state directory and
            # tells the child where it is. Vogt sends the text rather
            # than a path because the filesystem the agent will read it from
            # is the engine's, not Vogt's — even when they share a container.
            spec["prompt"] = prompt
        if env:
            # The engine takes pairs, not an object, so that ordering is the
            # caller's and duplicate keys are visible rather than merged.
            spec["env"] = [[key, value] for key, value in env.items()]
        # Sent only when asked for, so a session that named neither
        # is byte-for-byte the request this client has always made and the
        # engine's own defaults keep applying.
        if model:
            spec["model"] = model
        if effort:
            spec["effort"] = effort
        if resume:
            # The agent CLI's own conversation id; the engine turns it into
            # that CLI's resume form and refuses a command it cannot tell.
            spec["resume"] = resume
        if permission_mode and permission_mode != "default":
            # Sent only when not the default, so a default start is the
            # request this client has always made.
            spec["permission_mode"] = permission_mode.replace("_", "-")
        if account:
            # A Claude Code account *name* from the engine's own allowlist;
            # the engine maps it to a config directory and refuses a name it
            # does not know. Sent only when named, like the fields above.
            spec["account"] = account
        if autopilot:
            # The engine keeps it awake and re-prompts it at its prompt
            # (WI-949); sent only when on, like the fields above.
            spec["autopilot"] = True
        if role != "worker":
            # An oversight session (WI-957): pinned awake and listed first.
            spec["role"] = role
        if work_item:
            # The item the session serves (WI-998), as a label the engine
            # keeps with the record and reports back on the summary.
            spec["work_item"] = work_item
        if session_ref:
            # The core's own session id (WI-4124, WI-4229): the engine binds
            # a provider credential to it, and the pod exports it as
            # GRAFT_SESSION_ID, so commits and the token name one session.
            spec["session_ref"] = session_ref
        if companion:
            # The standing guide written beside the brief (WI-1243). The
            # brief points at it by name; the engine writes the text.
            spec["companion"] = companion
        if charter:
            # The scope's charters (WI-2038), already in the brief. The engine
            # also hands them to an agent CLI that keeps standing instructions
            # apart from its first prompt (Codex `developer_instructions`).
            spec["charter"] = charter
        if policy:
            # The project's agent policy (WI-1243), enforced by the session's
            # hook. Sent only when the project states one, so a project
            # without one is byte-for-byte the request this client has always
            # made.
            spec["policy"] = policy
        if budget is not None:
            # Present even when empty (WI-1245): `{}` is "no limits", which
            # the engine reads differently from a start that named no budget.
            spec["budget"] = budget
        if worktree:
            # Cut a worktree and start in it (WI-1298). Sent only when asked,
            # so a start that did not is byte-for-byte the request this client
            # has always made.
            spec["worktree"] = worktree
        payload = self._call("/api/sessions", method="POST", payload=spec)
        return EngineSession.from_payload(payload if isinstance(payload, dict) else {})

    def list_sessions(
        self, *, include_hidden: bool = False
    ) -> tuple[list[EngineSession], int]:
        """The engine's sessions, and how many the default list hides.

        `include_hidden` asks for the aged-out rows as well (`?include=hidden`,
        WI-1289). The default is the visible set, which is what every caller
        that does not name the flag has always read.

        The engine answers `{sessions, hidden_count}`. An older engine answers
        a bare list and says nothing about what it hid, so `hidden_count` is 0
        there: absence is not a count of hidden sessions.
        """
        path = "/api/sessions?include=hidden" if include_hidden else "/api/sessions"
        payload = self._call(path)
        if isinstance(payload, dict):
            rows = payload.get("sessions")
            hidden = payload.get("hidden_count")
            count = hidden if isinstance(hidden, int) and hidden >= 0 else 0
        else:
            rows = payload
            count = 0
        if not isinstance(rows, list):
            rows = []
        return (
            [EngineSession.from_payload(row) for row in rows if isinstance(row, dict)],
            count,
        )

    def get_pod_placement_policy(self) -> dict[str, Any]:
        """The engine's live pod placement policy (WI-5002)."""
        payload = self._call("/api/pod-placement/policy")
        return payload if isinstance(payload, dict) else {}

    def set_pod_placement_policy(
        self, policy: dict[str, Any], *, person: bool
    ) -> dict[str, Any]:
        """Replace the policy; the engine honours `person` from this core."""
        payload = self._call(
            "/api/pod-placement/policy",
            method="PUT",
            payload={"policy": policy, "person": person},
        )
        return payload if isinstance(payload, dict) else {}

    def list_session_templates(self) -> list[dict[str, Any]]:
        payload = self._call("/api/session-templates")
        return (
            [row for row in payload if isinstance(row, dict)]
            if isinstance(payload, list)
            else []
        )

    def sweep_sessions(self, *, screen_lines: int = 8) -> list[EngineSweepEntry] | None:
        """Every live and hibernated session with its screen's last lines,
        in one request; `None` from an engine that predates the route."""
        payload = self._call(
            f"/api/sessions/sweep?screen_lines={screen_lines}", allow_missing=True
        )
        if payload is None:
            return None
        rows = payload if isinstance(payload, list) else []
        return [
            EngineSweepEntry.from_payload(row) for row in rows if isinstance(row, dict)
        ]

    def get_session(self, session_id: str) -> EngineSession | None:
        """One session, or `None` if the engine has forgotten it.

        Forgetting is normal: a session the engine restarted without is gone,
        and a work item that still records its id should read as "the session
        is over", not as an error.
        """
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}", allow_missing=True
        )
        if not isinstance(payload, dict):
            return None
        # `GET /api/sessions/{id}` answers a detail object wrapping the same
        # summary the list returns; both shapes are read the same way.
        summary = payload.get("summary", payload)
        return EngineSession.from_payload(summary)

    def kill_session(
        self, session_id: str, *, reason: str | None = None, by: str | None = None
    ) -> bool:
        """Stop a session. `False` when the engine no longer had it.

        `reason` and `by` are recorded on the engine's session before the
        kill, so the exit reads `stopped` (with who and why) rather than
        `errored` (WI-913).
        """
        body: dict[str, Any] = {}
        if reason:
            body["reason"] = reason
        if by:
            body["by"] = by
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/kill",
            method="POST",
            payload=body,
            allow_missing=True,
        )
        return payload is not None

    def rename_session(self, session_id: str, *, name: str) -> bool:
        """Rename a session, live or hibernated. `False` when the engine no
        longer had it; a name the engine refuses is its 400, said."""
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}",
            method="PATCH",
            payload={"name": name},
            allow_missing=True,
        )
        return payload is not None

    def remove_session(self, session_id: str) -> bool:
        """Kill a session if it still runs and forget it: its record, its
        kept screen and its brief. `False` when the engine no longer had it."""
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}",
            method="DELETE",
            allow_missing=True,
        )
        return payload is not None

    def archived_session(self, session_id: str) -> EngineArchivedSession | None:
        """What the engine's history says about a terminal that has ended.

        `None` covers three different things the caller must not conflate
        with each other: history is switched off in that engine, the session
        is still running and has not been archived, and the archive was
        pruned. All three mean "the engine cannot tell us", which is why the
        outcome collector reports an unknown outcome rather than assuming the
        session ended cleanly.
        """
        payload = self._call(
            f"/api/history/{urllib.parse.quote(session_id)}", allow_missing=True
        )
        if not isinstance(payload, dict):
            return None
        return EngineArchivedSession.from_payload(payload)

    def list_agent_tasks(self) -> list[EngineAgentTask]:
        """Every scheduled agent task, with its runs.

        Read whole rather than filtered, because the engine has no index on
        the binding and the list is a handful of tasks. Filtering to the
        bound ones happens here, where the project registry is.
        """
        payload = self._call("/api/agent-tasks")
        rows = payload if isinstance(payload, list) else []
        return [
            EngineAgentTask.from_payload(row) for row in rows if isinstance(row, dict)
        ]

    def history_sessions(
        self, *, limit: int = 50, offset: int = 0
    ) -> list[EngineHistorySession]:
        """The engine's archived-session listing, newest-first, paginated.

        Reads whole rows (name, size, outcome) so a caller can browse history
        without a detail fetch per row. The engine may include live sessions
        in this list; those carry a NULL `ended_at`.
        """
        query = urllib.parse.urlencode({"limit": limit, "offset": offset})
        payload = self._call(f"/api/history/sessions?{query}")
        rows = payload if isinstance(payload, list) else []
        return [
            EngineHistorySession.from_payload(row)
            for row in rows
            if isinstance(row, dict)
        ]

    def search_history(
        self, query: str, *, limit: int = 20, include_live: bool = True
    ) -> list[EngineHistoryMatch]:
        """Full-text search over session output, live sessions included.

        `include_live` (default true) supplements the archived FTS index with
        a bounded scan of each running session's scrollback, so output that
        has not been archived yet is still found; those hits carry `live:
        true`. Snippets are plain text.
        """
        params = urllib.parse.urlencode(
            {
                "q": query,
                "limit": limit,
                "include_live": "true" if include_live else "false",
            }
        )
        payload = self._call(f"/api/history/search?{params}")
        rows = payload if isinstance(payload, list) else []
        return [
            EngineHistoryMatch.from_payload(row)
            for row in rows
            if isinstance(row, dict)
        ]

    def history_log(
        self,
        session_id: str,
        *,
        tail_bytes: int = 64 * 1024,
        strip_ansi: bool = True,
    ) -> EngineSessionLog | None:
        """The tail of a session's raw output log, or `None` when there is none.

        Works for a live session too — the engine reads the on-disk log by id
        with no archive row required (this is how a running session can be
        replayed). `strip_ansi` defaults true so a caller gets readable text;
        pass false for the raw escape stream.
        """
        params = urllib.parse.urlencode(
            {
                "tail_bytes": tail_bytes,
                "strip_ansi": "true" if strip_ansi else "false",
            }
        )
        payload = self._call(
            f"/api/history/{urllib.parse.quote(session_id)}/log?{params}",
            allow_missing=True,
        )
        if not isinstance(payload, dict):
            return None
        return EngineSessionLog.from_payload(payload)

    def send_input(
        self,
        session_id: str,
        text: str,
        *,
        submit: bool = False,
        person: bool = False,
        overseer: str | None = None,
    ) -> bool:
        """Write `text` to a session's PTY (`submit` appends a carriage return).

        `False` when the engine has no such session. The engine caps one
        write at 64 KiB; the caller checks that first so the refusal names
        the limit rather than an HTTP status. `person` says whether the
        principal behind the input is a person: the engine refuses anyone
        else's input while a permission prompt is showing (WI-983), raised
        here as `PersonRequired`. `overseer` is the engine id of the oversight
        session relayed, which the engine lets answer a permission prompt
        (WI-2028).
        """
        body: dict[str, Any] = {"text": text, "submit": submit, "person": person}
        if overseer is not None:
            body["overseer"] = overseer
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/input",
            method="POST",
            payload=body,
            allow_missing=True,
        )
        return payload is not None

    def session_screen(
        self, session_id: str, *, scrollback_lines: int = 0
    ) -> EngineScreen | None:
        """The session's current rendered screen, or `None` on a 404.

        A 404 means either the session is unknown or the engine predates the
        `/screen` route; the caller tells the two apart, because only it
        knows whether the session exists. `scrollback_lines` asks for that
        many lines of history above the screen (an older engine ignores it).
        """
        query = f"?scrollback_lines={scrollback_lines}" if scrollback_lines else ""
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/screen{query}",
            allow_missing=True,
        )
        if not isinstance(payload, dict):
            return None
        return EngineScreen.from_payload(payload)

    def session_replies(
        self, session_id: str, *, n: int = 1
    ) -> tuple[str | None, list[tuple[str, str | None]]] | None:
        """An opencode session's last `n` assistant replies, read by the engine
        from opencode's own store (WI-931): `(conversation_id, [(text, at)])`,
        oldest first, unredacted. `None` on a 404 (an unknown session, or an
        engine without the route); an empty list for any other agent.
        """
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/replies?n={int(n)}",
            allow_missing=True,
        )
        if not isinstance(payload, dict):
            return None
        replies = payload.get("replies")
        found: list[tuple[str, str | None]] = []
        for reply in replies if isinstance(replies, list) else []:
            if isinstance(reply, dict) and isinstance(reply.get("text"), str):
                found.append((reply["text"], _optional_str(reply.get("at"))))
        return _optional_str(payload.get("conversation_id")), found

    def wait_session(
        self, session_id: str, *, until: str, timeout_s: int
    ) -> EngineWait | None:
        """Block on the engine until the session reaches `until` (`ready`,
        `exited`, `any-change`) or `timeout_s` passes; `None` on a 404 (an
        unknown session, or an engine without the route).

        The HTTP timeout is the wait plus a margin, so a wait that runs its
        full course is answered rather than cut off by the client.
        """
        query = urllib.parse.urlencode({"until": until, "timeout_s": timeout_s})
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/wait?{query}",
            allow_missing=True,
            timeout=timeout_s + 15,
        )
        if not isinstance(payload, dict):
            return None
        return EngineWait.from_payload(payload)

    def session_changes(
        self,
        *,
        since: int,
        ids: list[str] | None = None,
        limit: int = 100,
    ) -> EngineChanges | None:
        """Session deltas published after `since` (0 reads the whole ring).

        `ids` restricts the page to those engine session ids (absent: every
        session). `None` on a 404 (an engine without the route).
        """
        query: dict[str, str] = {"since": str(int(since)), "limit": str(int(limit))}
        if ids:
            query["ids"] = ",".join(ids)
        payload = self._call(
            f"/api/sessions/changes?{urllib.parse.urlencode(query)}",
            allow_missing=True,
        )
        if not isinstance(payload, dict):
            return None
        return EngineChanges.from_payload(payload)

    def list_workspaces(self) -> list[EngineWorkspace] | None:
        """Every session's workspace block, with size and liveness.

        `None` on a 404 (an engine without the route).
        """
        payload = self._call("/api/workspaces", allow_missing=True)
        if not isinstance(payload, dict):
            return None
        rows = payload.get("workspaces")
        if not isinstance(rows, list):
            return []
        return [EngineWorkspace.from_payload(r) for r in rows if isinstance(r, dict)]

    def clean_workspace(
        self, *, path: str, mode: str, force: bool, reason: str
    ) -> dict[str, Any] | None:
        """`POST /api/workspaces/clean` (WI-1325). `None` on a 404 (an engine
        without the route); a refusal raises `Conflict` (409) or
        `InvalidRequest` (400) with the engine's reason."""
        payload = self._call(
            "/api/workspaces/clean",
            method="POST",
            payload={"path": path, "mode": mode, "force": force, "reason": reason},
            allow_missing=True,
        )
        return payload if isinstance(payload, dict) else None

    def wait_any(
        self,
        *,
        ids: list[str] | None = None,
        until: list[str] | None = None,
        cursor: int | str | None = None,
        timeout_s: int = 120,
    ) -> EngineWaitAny | None:
        """Block until one of `ids` publishes a kind in `until`, or time runs
        out. `None` on a 404 (an engine without the route).

        The HTTP timeout is the wait plus a margin, so a wait that runs its
        full course is answered rather than cut off by the client.
        """
        query: dict[str, str] = {"timeout_s": str(int(timeout_s))}
        if ids:
            query["ids"] = ",".join(ids)
        if until:
            query["until"] = ",".join(until)
        if cursor is not None:
            query["cursor"] = "now" if cursor == "now" else str(int(cursor))
        payload = self._call(
            f"/api/sessions/wait-any?{urllib.parse.urlencode(query)}",
            allow_missing=True,
            timeout=timeout_s + 15,
        )
        if not isinstance(payload, dict):
            return None
        return EngineWaitAny.from_payload(payload)

    def set_blocked(
        self,
        session_id: str,
        *,
        blocked: bool,
        reason: str | None = None,
        items: list[str] | None = None,
    ) -> EngineSession | None:
        """Set or clear a session's blocked report; `None` on a 404."""
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/blocked",
            method="POST",
            payload={"blocked": blocked, "reason": reason, "items": items or []},
            allow_missing=True,
        )
        if not isinstance(payload, dict):
            return None
        return EngineSession.from_payload(payload)

    def answer_session(
        self,
        session_id: str,
        *,
        option: int | None,
        label: str | None,
        expect_question: str | None,
        person: bool = False,
        overseer: str | None = None,
    ) -> dict[str, Any] | None:
        """Choose an option of the dialog on screen; the engine's
        `AnswerResult`, or `None` on a 404. A dialog that is gone, changed,
        or lacks the option is a `Conflict` naming why; a permission prompt
        answered without `person` is `PersonRequired` (WI-983), unless
        `overseer` names the oversight session answering, which the engine
        lets answer a permission prompt (WI-2028)."""
        body: dict[str, Any] = {"person": person}
        if overseer is not None:
            body["overseer"] = overseer
        if option is not None:
            body["option"] = option
        if label is not None:
            body["label"] = label
        if expect_question is not None:
            body["expect_question"] = expect_question
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/answer",
            method="POST",
            payload=body,
            allow_missing=True,
        )
        return payload if isinstance(payload, dict) else None

    # -- hibernation ---------------------------------------------------------

    def hibernate_session(
        self,
        session_id: str,
        *,
        reason: str | None = None,
        allow_shell: bool = False,
        superseded_by: str | None = None,
    ) -> EngineSession | None:
        """Stop the session's process tree, keeping it listed to wake later.

        `None` on a 404 (an unknown session, or an engine that predates
        hibernation). A session the engine cannot hibernate — no agent
        conversation to resume, an agent-task run, already exited — is a
        `Conflict` carrying the engine's reason.
        """
        body: dict[str, Any] = {"allow_shell": allow_shell}
        if reason:
            body["reason"] = reason
        # Omitted when unset, so a plain hibernate body stays exactly what it
        # has always been.
        if superseded_by:
            body["superseded_by"] = superseded_by
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/hibernate",
            method="POST",
            payload=body,
            allow_missing=True,
            # The engine gives the agent a few seconds to exit cleanly.
            timeout=self.timeout + 10,
        )
        if not isinstance(payload, dict):
            return None
        return EngineSession.from_payload(payload)

    def wake_session(
        self,
        session_id: str,
        *,
        env: dict[str, str] | None = None,
        force: bool = False,
        fresh_prompt: str | None = None,
    ) -> EngineSession | None:
        """Start a hibernated session again under its own id, resuming its
        conversation, with `env` set on top of what the engine recorded (which
        never holds a secret). A live session comes back as it is. `None` on
        a 404.

        With `fresh_prompt` (a cold-wake compaction, WI-2037) the engine does
        not resume: it starts a new conversation whose first prompt is this
        summary, followed by the session's git facts and original brief.
        """
        body: dict[str, Any] = {}
        if env:
            body["env"] = [[key, value] for key, value in env.items()]
        # The engine skips a false `force` on the wire too, so it is sent only
        # when it changes what the wake does.
        if force:
            body["force"] = True
        if fresh_prompt:
            body["fresh_prompt"] = fresh_prompt
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/wake",
            method="POST",
            payload=body,
            allow_missing=True,
        )
        if not isinstance(payload, dict):
            return None
        return EngineSession.from_payload(payload)

    def git_commit(
        self,
        *,
        session_id: str,
        message: str,
        paths: list[str],
        full_diff: bool,
        forbidden_text: list[str],
        worktree: str | None = None,
    ) -> dict[str, Any]:
        """Commit on a session's behalf (C14). The engine runs the checklist
        and commits in the repo that session works in, under the repo's own
        identity. A refusal arrives as `InvalidRequest` (400: conflict marker,
        secret, intent-to-add, forbidden text) or `Conflict` (409: mid-turn)."""
        body: dict[str, Any] = {
            "op": "commit",
            "session": session_id,
            "message": message,
            "paths": paths,
            "full_diff": full_diff,
            "forbidden_text": forbidden_text,
        }
        if worktree:
            body["worktree"] = worktree
        payload = self._call("/api/git/op", method="POST", payload=body)
        if not isinstance(payload, dict):
            msg = f"the {self.label} returned no commit for session {session_id}"
            raise EngineUnavailable(msg)
        return payload

    def land(
        self,
        *,
        repo: str,
        branch: str,
        head_sha: str,
        onto: str,
        mode: str,
        forbidden_text: list[str],
        linear_history: bool,
    ) -> dict[str, Any]:
        """Land `branch` on `onto` at the pinned `head_sha` (WI-1341): a
        fast-forward push, rebasing first when `mode` is `rebase`, never a
        merge commit. Only the core's own credential may send it; the engine's
        refusal (moved tip, behind in fast-forward mode, forbidden text)
        arrives as `InvalidRequest` or `Conflict` carrying its own words."""
        body: dict[str, Any] = {
            "op": "land",
            "repo": repo,
            "branch": branch,
            "head_sha": head_sha,
            "onto": onto,
            "mode": mode,
            "forbidden_text": forbidden_text,
            "linear_history": linear_history,
        }
        payload = self._call("/api/git/op", method="POST", payload=body)
        if not isinstance(payload, dict):
            msg = f"the {self.label} returned nothing for the land of {branch}"
            raise EngineUnavailable(msg)
        return payload

    def keep_awake(self, session_id: str, *, keep_awake: bool) -> EngineSession | None:
        """Pin a session awake (or unpin it); `None` on a 404."""
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/keep-awake",
            method="POST",
            payload={"keep_awake": keep_awake},
            allow_missing=True,
        )
        if not isinstance(payload, dict):
            return None
        return EngineSession.from_payload(payload)

    def set_role(self, session_id: str, *, role: str) -> EngineSession | None:
        """Nominate a session as oversight, or make it a worker again
        (WI-957); `None` on a 404."""
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/role",
            method="POST",
            payload={"role": role},
            allow_missing=True,
        )
        if not isinstance(payload, dict):
            return None
        return EngineSession.from_payload(payload)

    def set_work_item(
        self, session_id: str, *, work_item: str | None
    ) -> EngineSession | None:
        """Label a session with the work item it serves, or clear the label
        (WI-998); `None` on a 404 — no such session, or an engine that
        predates the route."""
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/work-item",
            method="POST",
            payload={"work_item": work_item},
            allow_missing=True,
        )
        if not isinstance(payload, dict):
            return None
        return EngineSession.from_payload(payload)

    def apply_grant(self, session_id: str, grant: dict[str, Any]) -> dict[str, Any]:
        """Hand the engine a person-approved grant for a live session (WI-973).

        Sent with the core's own credential, which is the only one the engine
        accepts for this. Raises `NotFound` when the engine does not know the
        session, `Conflict` when it cannot hold the grant (exited, no broker,
        a manifest name), `GrantRefused` for a project not open to grants and
        `InvalidRequest` for a field it rejects.
        """
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/grants",
            method="POST",
            payload=grant,
            allow_missing=True,
        )
        if payload is None:
            msg = f"the {self.label} has no session {session_id!r}"
            raise NotFound(msg)
        return payload if isinstance(payload, dict) else {}

    def revoke_grant(self, session_id: str, grant_id: str) -> bool:
        """Drop one grant at the engine; whether it still held it."""
        payload = self._call(
            f"/api/sessions/{urllib.parse.quote(session_id)}/grants/"
            f"{urllib.parse.quote(grant_id)}",
            method="DELETE",
            allow_missing=True,
        )
        return isinstance(payload, dict) and bool(payload.get("revoked"))

    # -- transport ---------------------------------------------------------

    # -- quick chats (WI-1097) ---------------------------------------------

    def chat_list(
        self, *, q: str | None, archived: str, limit: int
    ) -> list[dict[str, Any]] | None:
        """The engine's chats, or `None` when it has chats off (404)."""
        query = {"archived": archived, "limit": str(limit)}
        if q:
            query["q"] = q
        payload = self._call(
            f"/api/chats?{urllib.parse.urlencode(query)}", allow_missing=True
        )
        if payload is None:
            return None
        return (
            [row for row in payload if isinstance(row, dict)]
            if isinstance(payload, list)
            else []
        )

    def chat_get(self, chat_id: str, *, tail: int) -> dict[str, Any] | None:
        return self._chat_call(f"/{_quote(chat_id)}?tail={tail}")

    def chat_create(
        self, body: dict[str, Any], *, wait_s: int
    ) -> dict[str, Any] | None:
        return self._chat_call("", method="POST", payload=body, wait_s=wait_s)

    def chat_send(self, chat_id: str, body: dict[str, Any]) -> dict[str, Any] | None:
        wait = int(body.get("wait_secs") or 0)
        return self._chat_call(
            f"/{_quote(chat_id)}/messages", method="POST", payload=body, wait_s=wait
        )

    def chat_decide(
        self,
        chat_id: str,
        approval_id: str,
        *,
        allow: bool,
        message: str | None,
        person: bool,
    ) -> dict[str, Any] | None:
        """A person's answer to a chat's approval. `person` says whether the
        principal behind it is one; the engine refuses anyone else
        (`PersonRequired`), as for a session's permission prompt."""
        body: dict[str, Any] = {"allow": allow, "person": person}
        if message:
            body["message"] = message
        return self._chat_call(
            f"/{_quote(chat_id)}/approvals/{_quote(approval_id)}",
            method="POST",
            payload=body,
        )

    def chat_set_model(self, chat_id: str, model: str) -> dict[str, Any] | None:
        return self._chat_call(
            f"/{_quote(chat_id)}/model", method="POST", payload={"model": model}
        )

    def chat_interrupt(self, chat_id: str) -> dict[str, Any] | None:
        return self._chat_call(
            f"/{_quote(chat_id)}/interrupt", method="POST", payload={}
        )

    def chat_archive(self, chat_id: str, *, archived: bool) -> dict[str, Any] | None:
        return self._chat_call(
            f"/{_quote(chat_id)}/archive",
            method="POST",
            payload={"archived": archived},
        )

    def chat_promote(self, chat_id: str, body: dict[str, Any]) -> dict[str, Any] | None:
        return self._chat_call(
            f"/{_quote(chat_id)}/promote", method="POST", payload=body
        )

    def _chat_call(
        self,
        suffix: str,
        *,
        method: str = "GET",
        payload: dict[str, Any] | None = None,
        wait_s: int = 0,
    ) -> dict[str, Any] | None:
        """One `/api/chats` call; `None` on a 404 (no such chat, or chats off)."""
        answer = self._call(
            f"/api/chats{suffix}",
            method=method,
            payload=payload,
            allow_missing=True,
            # A send that waits for its reply outlasts the ordinary timeout.
            timeout=(wait_s + DEFAULT_TIMEOUT_SECONDS) if wait_s else None,
        )
        if answer is None:
            return None
        return answer if isinstance(answer, dict) else {}

    def healthz(self) -> None:
        """Raise `EngineUnavailable` unless the engine answers its liveness probe."""
        self._call("/healthz")

    def operational_status(self) -> dict[str, Any]:
        """The engine's own operational report (`GET /api/status`)."""
        payload = self._call("/api/status")
        if not isinstance(payload, dict):
            msg = f"the {self.label} answered GET /api/status with no object"
            raise EngineUnavailable(msg)
        return payload

    # -- runtime-pinned agent CLIs ------------------------------------

    def agent_clis(self, *, upstream: bool = False) -> dict[str, Any]:
        """The engine's agent CLI report: active, baked and (asked) upstream."""
        query = "?upstream=true" if upstream else ""
        payload = self._call(f"/api/agent-clis{query}")
        return payload if isinstance(payload, dict) else {}

    def update_agent_cli(self, tool: str, version: str) -> dict[str, Any]:
        """Ask the engine to make `version` of `tool` current; the new report.

        The engine's refusals are the caller's to hear verbatim — a malformed
        version, an unknown tool, an install that failed its smoke check —
        so the four statuses it uses for them are mapped to Vogt's errors
        rather than flattened into "the engine did not answer".
        """
        url = f"{self.base_url}/api/agent-clis/{urllib.parse.quote(tool, safe='')}"
        headers = {
            "Accept": "application/json",
            "Content-Type": "application/json",
            "User-Agent": USER_AGENT,
        }
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        body = json.dumps({"version": version}).encode("utf-8")
        status, response = self._fetch(url, headers, body=body, method="POST")
        text = response.decode("utf-8", errors="replace").strip()
        said = _engine_error_text(text)
        if status == 400:
            raise InvalidRequest(
                said or f"the {self.label} refused the version {version!r}"
            )
        if status == 404:
            msg = f"the {self.label} knows no agent CLI named {tool!r}"
            raise NotFound(msg)
        if status == 409:
            raise Conflict(said or f"{tool} {version} was not made current")
        if status in (401, 403):
            msg = (
                f"the {self.label} refused this request ({status}): the token "
                "is missing, unrecognised, or lacks the `agent-clis-write` "
                "capability (core scope `admin` grants it)"
            )
            raise EngineAuthRefused(msg, status)
        if status >= 400:
            msg = f"the {self.label} answered {status} for POST /api/agent-clis/{tool}"
            raise EngineUnavailable(msg)
        payload = json.loads(text) if text else {}
        return payload if isinstance(payload, dict) else {}

    def llm_providers(self) -> dict[str, Any]:
        payload = self._call("/api/llm-providers")
        return payload if isinstance(payload, dict) else {}

    def set_llm_provider(self, payload: dict[str, Any]) -> dict[str, Any]:
        result = self._call("/api/llm-providers", method="POST", payload=payload)
        return result if isinstance(result, dict) else {}

    def remove_llm_provider(self, name: str) -> dict[str, Any]:
        result = self._call(
            "/api/llm-providers/remove", method="POST", payload={"name": name}
        )
        return result if isinstance(result, dict) else {}

    def agent_auth_manifest(self) -> dict[str, Any]:
        payload = self._call("/api/agent-auth/manifest")
        return payload if isinstance(payload, dict) else {}

    def agent_auth_policy_check(self, payload: dict[str, Any]) -> dict[str, Any]:
        result = self._call(
            "/api/agent-auth/manifest/check", method="POST", payload=payload
        )
        return result if isinstance(result, dict) else {}

    def _call(
        self,
        path: str,
        *,
        method: str = "GET",
        payload: dict[str, Any] | None = None,
        allow_missing: bool = False,
        timeout: int | None = None,
    ) -> dict[str, Any] | list[Any] | None:
        url = f"{self.base_url}{path}"
        headers = {"Accept": "application/json", "User-Agent": USER_AGENT}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        body: bytes | None = None
        if payload is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(payload).encode("utf-8")

        status, response = self._fetch(
            url, headers, body=body, method=method, timeout=timeout
        )
        if status == 404 and allow_missing:
            return None
        if status == 403:
            said = _engine_error_text(response.decode("utf-8", errors="replace"))
            if said.startswith("forbidden: person required: "):
                # A permission prompt only a person answers (WI-983).
                raise PersonRequired(said.removeprefix("forbidden: "))
            if said.startswith("forbidden: "):
                # The engine understood the credential and refused the act
                # itself, saying why (a grant to a project not open to grants).
                raise GrantRefused(said.removeprefix("forbidden: "))
        if status in (401, 403):
            msg = (
                f"the {self.label} refused this request ({status}): the token "
                "is missing or unrecognised (401), or lacks the capability "
                "the route needs (403; `sessions` is granted by core scopes "
                "`admin`, `work.write` or `project.write`, not by `read`)"
            )
            raise EngineAuthRefused(msg, status)
        if status == 400:
            # The engine refused what Vogt sent it — a cwd outside the
            # workspace, an effort with no agent CLI to take it — and its
            # refusal names the reason. That sentence is the caller's to
            # act on; "answered 400" would leave them guessing at it.
            said = _engine_error_text(response.decode("utf-8", errors="replace"))
            raise InvalidRequest(said or f"the {self.label} refused {method} {path}")
        if status == 409:
            # The session is not in a state that allows this — hibernated,
            # exited, not hibernatable — and the engine says which.
            said = _engine_error_text(response.decode("utf-8", errors="replace"))
            raise Conflict(said or f"the {self.label} refused {method} {path} (409)")
        if status >= 400:
            msg = f"the {self.label} answered {status} for {method} {path}"
            raise EngineUnavailable(msg)
        text = response.decode("utf-8").strip()
        return json.loads(text) if text else {}

    def _fetch(
        self,
        url: str,
        headers: dict[str, str],
        *,
        body: bytes | None = None,
        method: str = "GET",
        timeout: int | None = None,
    ) -> tuple[int, bytes]:
        if self.transport is not None:
            return self.transport(url, headers, body or b"", method)
        request = urllib.request.Request(url, headers=headers, data=body, method=method)
        try:
            with urllib.request.urlopen(
                request, timeout=timeout or self.timeout
            ) as response:
                return int(response.status), bytes(response.read())
        except urllib.error.HTTPError as exc:  # pragma: no cover - network shape
            return int(exc.code), bytes(exc.read())
        except (urllib.error.URLError, TimeoutError, OSError) as exc:
            # Deliberately does not include the URL: it is loopback and
            # uninteresting, and the useful half of the answer is that
            # sessions are unavailable while everything else still works.
            msg = f"the {self.label} is not answering: {exc}"
            raise EngineUnavailable(msg) from exc


def _quote(value: str) -> str:
    return urllib.parse.quote(value, safe="")


def _engine_error_text(text: str) -> str:
    """The engine's `{"error": "..."}` body as a sentence, or the raw text."""
    try:
        payload = json.loads(text)
    except ValueError:
        return text
    if isinstance(payload, dict) and isinstance(payload.get("error"), str):
        return str(payload["error"])
    return text


__all__ = [
    "EngineAgentTask",
    "EngineApproval",
    "EngineArchivedSession",
    "EngineBlocked",
    "EngineClient",
    "EngineHistoryMatch",
    "EngineHistorySession",
    "EngineScreen",
    "EngineSession",
    "EngineSessionLog",
    "EngineTaskFinding",
    "EngineTaskRun",
    "EngineUnavailable",
    "EngineWait",
    "Transport",
]
