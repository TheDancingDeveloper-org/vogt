"""Pool telemetry gathering and budget-aware pool selection for session starts
(WI-5061). Mirrors `engine/core/src/application/services/sessions/pools.rs`.
"""

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import asdict
from datetime import datetime, timedelta
from typing import Any

from vogt.adapters import usage as usage_sources
from vogt.adapters.engine import EngineClient, EngineSession
from vogt.application.context import AppContext
from vogt.application.models import StartSessionParams
from vogt.application.services import _resolve
from vogt.config import ProviderPool
from vogt.core import pool_dispatch, usage_board
from vogt.core.pool_dispatch import (
    PoolRefusal,
    PoolRequest,
    PoolSpec,
    PoolTelemetry,
    SelectedPool,
)
from vogt.errors import InvalidRequest
from vogt.observability import logger

_LOG = logger("vogt.sessions")


def pool_specs(pools: Sequence[ProviderPool]) -> tuple[PoolSpec, ...]:
    """Convert deployment `ProviderPool` config entries into pure `PoolSpec`s."""
    return tuple(
        PoolSpec(
            name=pool.name,
            provider=pool.provider,
            account=pool.account,
            template=pool.template,
            family=pool.family,
            models=pool.models,
            tiers=pool.tiers,
            limit_5h_tokens=pool.limit_5h_tokens,
            limit_7d_tokens=pool.limit_7d_tokens,
            max_concurrent=pool.max_concurrent,
            purposes=pool.purposes,
            priority=pool.priority,
        )
        for pool in pools
    )


def _session_agent_tag(session: EngineSession) -> str | None:
    if session.conversation_agent:
        tag = pool_dispatch.template_tag(session.conversation_agent)
        if tag:
            return tag
    if session.template:
        tag = pool_dispatch.template_tag(session.template)
        if tag:
            return tag
    return None


def session_matches_pool(session: EngineSession, pool: PoolSpec) -> bool:
    agent = _session_agent_tag(session)
    if agent != pool.provider:
        return False
    if pool.provider in ("claude", "agy"):
        return session.account == pool.account
    if session.account is not None:
        return pool.account == session.account
    if pool.models and isinstance(session.economics, dict):
        model = session.economics.get("model")
        if isinstance(model, str) and model:
            return pool.serves_model(model)
    return True


def _parse_iso(text: object) -> datetime | None:
    if not isinstance(text, str) or not text:
        return None
    try:
        return datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        return None


def _measured_tokens(session: EngineSession) -> int | None:
    econ = session.economics
    if not isinstance(econ, dict) or econ.get("usage_measured") is not True:
        return None
    total = 0
    for key in (
        "input_tokens",
        "output_tokens",
        "cache_read_tokens",
        "cache_creation_tokens",
    ):
        val = econ.get(key)
        if isinstance(val, int) and not isinstance(val, bool):
            total += val
    return total


def gather_pool_telemetry(
    ctx: AppContext,
    specs: Sequence[PoolSpec],
    live_sessions: Sequence[EngineSession],
    now: datetime,
) -> tuple[PoolTelemetry, ...]:
    """Gather per-pool telemetry from live sessions and `usage_accounts`."""
    out: list[PoolTelemetry] = []
    for pool in specs:
        active_sessions = 0
        quota_paused_until: datetime | None = None
        quota_paused_message: str | None = None
        live_tokens = 0
        live_measured = False

        for session in live_sessions:
            if not session_matches_pool(session, pool):
                continue
            if session.alive and not session.hibernated:
                active_sessions += 1
            if isinstance(session.quota_paused, dict):
                until = _parse_iso(session.quota_paused.get("resumes_at"))
                if until is None:
                    until = now + timedelta(hours=1)
                if until > now and (
                    quota_paused_until is None or until > quota_paused_until
                ):
                    quota_paused_until = until
                    msg = session.quota_paused.get("message")
                    quota_paused_message = msg if isinstance(msg, str) else None
            tokens = _measured_tokens(session)
            if tokens is not None:
                live_tokens += tokens
                live_measured = True

        account_limited = False
        tokens_5h: int | None = None
        tokens_7d: int | None = None
        used_percent_5h: float | None = None
        used_percent_7d: float | None = None
        usage_source = "unknown"
        observed_at: datetime | None = None

        matched = next(
            (
                acct
                for acct in ctx.config.usage_accounts
                if acct.agent == pool.provider
                and (
                    pool.account == acct.name
                    or (pool.account is None and acct.name == pool.name)
                )
            ),
            None,
        )
        if matched is not None:
            tails = usage_sources.transcript_tails(matched.agent, matched.dir)
            if matched.agent == "codex":
                reading = usage_board.AccountReading()
                for tail in tails:
                    reading = usage_board.codex_reading(tail)
                    if reading.observed_at is not None:
                        break
            else:
                reading = usage_board.claude_reading(tails, now=now)
            account_limited = usage_board.is_limited(reading, now=now)
            observed_at = reading.observed_at
            for window in reading.windows:
                if window.resets_at is not None and window.resets_at <= now:
                    continue
                if window.name == "primary" or window.window_minutes == 300:
                    used_percent_5h = window.used_percent
                elif window.name == "secondary" or window.window_minutes == 10_080:
                    used_percent_7d = window.used_percent
            if matched.agent == "claude" and tails:
                tokens_5h = reading.tokens_5h
                usage_source = "transcript"
            elif reading.observed_at is not None:
                usage_source = "transcript"

        if usage_source == "unknown" and live_measured:
            tokens_5h = live_tokens
            tokens_7d = live_tokens
            usage_source = "live_sessions"
            observed_at = now

        out.append(
            PoolTelemetry(
                pool_name=pool.name,
                active_sessions=active_sessions,
                quota_paused_until=quota_paused_until,
                quota_paused_message=quota_paused_message,
                account_limited=account_limited,
                tokens_5h=tokens_5h,
                tokens_7d=tokens_7d,
                used_percent_5h=used_percent_5h,
                used_percent_7d=used_percent_7d,
                usage_source=usage_source,
                observed_at=observed_at,
            )
        )
    return tuple(out)


def author_family_for_work_item(ctx: AppContext, work_item_ref: str) -> str | None:
    """Author's model/provider family for cross-family review routing."""
    with ctx.declared.read() as view:
        try:
            item = _resolve.work_item(view, work_item_ref)
        except Exception:
            return None
        sessions = view.list_sessions(
            work_item_id=item.id, include_stopped=True, limit=100, offset=0
        )
        comments = view.comments_for(item.id, limit=100, order="newest")
        for comment in comments:
            if comment.kind == "handoff" and comment.handoff is not None:
                handoff_session = comment.handoff.session
                if isinstance(handoff_session, str) and handoff_session:
                    for session in sessions:
                        if handoff_session in (session.id, session.engine_session_id):
                            fam = pool_dispatch.model_family(
                                session.template, session.model
                            )
                            if fam != "unknown":
                                return fam
        for session in sessions:
            if session.purpose == "review":
                continue
            fam = pool_dispatch.model_family(session.template, session.model)
            if fam != "unknown":
                return fam
    return None


def route_session_start(
    ctx: AppContext,
    engine: EngineClient,
    original: StartSessionParams,
    effective_purpose: str | None,
    exclude_pools: Sequence[str] = (),
) -> SelectedPool | None:
    """Pick a pool with headroom when `provider_pools` is configured."""
    if not ctx.config.provider_pools or original.resume is not None:
        return None
    has_template = original.template is not None
    has_model = original.model is not None
    if has_template and has_model:
        return None
    is_agent_start = (
        effective_purpose is not None
        or original.role == "oversight"
        or has_template
        or has_model
        or bool(original.task and original.task.strip())
    )
    if not is_agent_start:
        return None

    specs = pool_specs(ctx.config.provider_pools)
    live_sessions, _ = engine.list_sessions()
    now = ctx.clock()
    telemetry = gather_pool_telemetry(ctx, specs, live_sessions, now)
    author_family: str | None = None
    if effective_purpose == "review":
        item_ref = original.review_of or original.work_item or original.from_handoff
        if item_ref is not None:
            author_family = author_family_for_work_item(ctx, item_ref)

    decision = pool_dispatch.select_pool(
        specs,
        telemetry,
        PoolRequest(
            now=now,
            purpose=effective_purpose,
            role=original.role,
            explicit_template=original.template,
            explicit_model=original.model,
            explicit_account=original.account,
            author_family=author_family,
            exclude_pools=tuple(exclude_pools),
        ),
    )
    if isinstance(decision, PoolRefusal):
        _LOG.warning(
            "session.start refused by pool dispatcher purpose=%s role=%s reason=%s",
            effective_purpose or "",
            original.role,
            decision.reason,
        )
        raise InvalidRequest(decision.reason)
    return decision


def apply_selected_pool(
    params: StartSessionParams,
    selected: SelectedPool,
    *,
    caller_set_account: bool,
    caller_set_effort: bool,
) -> StartSessionParams:
    updates: dict[str, Any] = {
        "template": selected.template,
        "model": selected.model,
    }
    if (
        pool_dispatch.template_tag(selected.template) == "opencode"
        and not caller_set_effort
    ):
        updates["effort"] = None
    if (
        not caller_set_account
        and selected.account is not None
        and selected.provider in ("claude", "agy")
    ):
        updates["account"] = selected.account
    return params.model_copy(update=updates)


def selected_pool_audit(selected: SelectedPool) -> dict[str, Any]:
    data = asdict(selected)
    data["rejected"] = [asdict(item) for item in selected.rejected]
    return data
