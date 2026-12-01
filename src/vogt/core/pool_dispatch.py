"""Budget-aware provider pool dispatcher (WI-5061).

Pure domain rules mirroring `engine/core/src/core/pool_dispatch.rs`: given the
deployment's declared provider pools, each pool's live telemetry (concurrency,
5h/7d token usage or provider window percentages, and active `quota_paused` /
limit signals), and a session start request, pick the pool with the best
headroom or refuse with an explanation naming every pool.

Pure: nothing here reads storage, the engine, files, or ambient time.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from datetime import datetime
from typing import Literal

Tier = Literal["small", "mid", "high"]

_SMALL_KEYWORDS = ("haiku", "flash", "mini", "lite", "nano", "small")
_HIGH_KEYWORDS = ("opus", "pro", "max", "heavy", "high", "ultra")
_MID_KEYWORDS = ("sonnet", "mid", "medium", "standard")


@dataclass(frozen=True)
class PoolSpec:
    """Pure domain view of a configured `ProviderPool`."""

    name: str
    provider: str
    account: str | None = None
    template: str | None = None
    family: str | None = None
    models: tuple[str, ...] = ()
    tiers: Mapping[str, str] = field(default_factory=dict)
    limit_5h_tokens: int | None = None
    limit_7d_tokens: int | None = None
    max_concurrent: int | None = None
    purposes: tuple[str, ...] = ()
    priority: int = 0

    @property
    def effective_template(self) -> str:
        return self.template or self.provider

    def serves_model(self, model: str) -> bool:
        if not self.models and not self.tiers:
            return True
        return model in self.models or model in self.tiers.values()


@dataclass(frozen=True)
class PoolTelemetry:
    """Live telemetry for one pool."""

    pool_name: str
    active_sessions: int = 0
    quota_paused_until: datetime | None = None
    quota_paused_message: str | None = None
    account_limited: bool = False
    tokens_5h: int | None = None
    tokens_7d: int | None = None
    used_percent_5h: float | None = None
    used_percent_7d: float | None = None
    usage_source: str = "unknown"
    observed_at: datetime | None = None


@dataclass(frozen=True)
class PoolRequest:
    """What a start asks the pool dispatcher to route."""

    now: datetime
    purpose: str | None = None
    role: str = "worker"
    explicit_template: str | None = None
    explicit_model: str | None = None
    explicit_account: str | None = None
    author_family: str | None = None
    exclude_pools: tuple[str, ...] = ()


@dataclass(frozen=True)
class PoolRejection:
    """Why one pool was skipped during selection."""

    pool: str
    reason: str


@dataclass(frozen=True)
class SelectedPool:
    """The winning pool and the evidence behind choosing it."""

    pool: str
    provider: str
    template: str
    account: str | None
    model: str | None
    family: str
    tier: Tier
    headroom_pct: float | None
    active_sessions: int
    max_concurrent: int | None
    usage_source: str
    observed_at: str | None
    reason: str
    rejected: tuple[PoolRejection, ...]


@dataclass(frozen=True)
class PoolRefusal:
    """Refusal when no pool has headroom."""

    reason: str
    rejected: tuple[PoolRejection, ...]


def template_tag(template: str) -> str:
    """Canonical template tag matching a template string to a pool provider."""
    folded = template.strip().lower()
    for agent in ("claude", "codex", "opencode", "agy"):
        if folded == agent or folded.endswith(f"({agent})"):
            return agent
    if folded.startswith("claude code"):
        return "claude"
    if folded.startswith("antigravity"):
        return "agy"
    return folded


def effective_routing_purpose(purpose: str | None, role: str) -> str | None:
    if purpose is not None:
        return purpose
    if role == "oversight":
        return "oversight"
    return None


def tier_for_purpose(purpose: str | None, role: str) -> Tier:
    routing = effective_routing_purpose(purpose, role)
    if routing == "mechanical":
        return "small"
    if routing in ("implement", "investigate", "oversight"):
        return "mid"
    if routing in ("implement-careful", "review", "design"):
        return "high"
    return "mid"


def model_family(
    provider: str | None = None,
    model: str | None = None,
    explicit_family: str | None = None,
) -> str:
    """Derive the provider/model family for cross-family review routing."""
    if explicit_family and explicit_family.strip():
        return explicit_family.strip().lower()
    if model and model.strip():
        lower = model.strip().lower()
        if (
            lower in ("opus", "sonnet", "haiku", "fable")
            or lower.startswith("claude-")
            or lower.startswith("anthropic/")
            or "/claude-" in lower
        ):
            return "anthropic"
        if (
            lower.startswith("gpt-")
            or lower.startswith("openai/")
            or "/gpt-" in lower
            or lower.startswith(("o1", "o3", "o4", "codex"))
        ):
            return "openai"
        if (
            lower.startswith("gemini-")
            or lower.startswith("google/")
            or "/gemini-" in lower
        ):
            return "google"
        if lower.startswith("grok-") or lower.startswith("xai/") or "/grok-" in lower:
            return "xai"
        if lower.startswith("deepseek-") or "/deepseek-" in lower:
            return "deepseek"
    if provider and provider.strip():
        tag = template_tag(provider)
        if tag == "claude":
            return "anthropic"
        if tag == "codex":
            return "openai"
        if tag == "agy":
            return "google"
        return tag
    return "unknown"


def _model_tokens(model: str) -> set[str]:
    tokens: set[str] = set()
    cur: list[str] = []
    for ch in model.lower():
        if ch.isalnum():
            cur.append(ch)
        elif cur:
            tokens.add("".join(cur))
            cur.clear()
    if cur:
        tokens.add("".join(cur))
    return tokens


def _is_small(model: str) -> bool:
    return bool(_model_tokens(model) & set(_SMALL_KEYWORDS))


def _is_high(model: str) -> bool:
    return bool(_model_tokens(model) & set(_HIGH_KEYWORDS))


def _is_mid(model: str) -> bool:
    return bool(_model_tokens(model) & set(_MID_KEYWORDS))


def select_model_for_tier(
    pool: PoolSpec, tier: Tier, explicit_model: str | None = None
) -> str | None:
    """Pick the model id on `pool` for `tier`, or `None` for the CLI default."""
    if explicit_model is not None:
        return explicit_model
    if tier in pool.tiers:
        return pool.tiers[tier]
    if not pool.models:
        return None
    if tier == "small":
        for model in pool.models:
            if _is_small(model):
                return model
        return pool.models[0]
    if tier == "mid":
        for model in pool.models:
            if _is_mid(model):
                return model
        for model in pool.models:
            if not _is_small(model) and not _is_high(model):
                return model
        for model in pool.models:
            if not _is_small(model):
                return model
        return pool.models[0]
    for model in pool.models:
        if _is_high(model):
            return model
    return pool.models[-1]


def select_pool(
    pools: Sequence[PoolSpec],
    telemetry: Sequence[PoolTelemetry],
    request: PoolRequest,
) -> SelectedPool | PoolRefusal:
    """Pick the best eligible pool with headroom, or refuse with a clear reason."""
    routing_purpose = effective_routing_purpose(request.purpose, request.role)
    tier = tier_for_purpose(request.purpose, request.role)
    by_name = {row.pool_name: row for row in telemetry}

    if not pools:
        return PoolRefusal(reason="no provider_pools are configured", rejected=())

    wanted_tag = (
        template_tag(request.explicit_template)
        if request.explicit_template is not None
        else None
    )
    rejected: list[PoolRejection] = []
    candidates: list[
        tuple[
            tuple[int, int, int, str],
            PoolSpec,
            PoolTelemetry,
            str | None,
            str,
            float | None,
        ]
    ] = []

    for pool in pools:
        obs = by_name.get(pool.name, PoolTelemetry(pool_name=pool.name))

        if pool.name in request.exclude_pools:
            rejected.append(
                PoolRejection(pool=pool.name, reason="excluded (failover source)")
            )
            continue

        if request.explicit_template is not None and wanted_tag is not None:
            pool_tag = template_tag(pool.effective_template)
            if (
                pool.effective_template != request.explicit_template
                and pool.provider != wanted_tag
                and pool_tag != wanted_tag
            ):
                rejected.append(
                    PoolRejection(
                        pool=pool.name,
                        reason=(
                            "template mismatch (pool runs "
                            f"{pool.effective_template!r}, "
                            f"requested {request.explicit_template!r})"
                        ),
                    )
                )
                continue

        if (
            request.explicit_account is not None
            and pool.account != request.explicit_account
        ):
            rejected.append(
                PoolRejection(
                    pool=pool.name,
                    reason=(
                        f"account mismatch (pool account {pool.account or 'none'!r}, "
                        f"requested {request.explicit_account!r})"
                    ),
                )
            )
            continue

        if request.explicit_model is not None and not pool.serves_model(
            request.explicit_model
        ):
            rejected.append(
                PoolRejection(
                    pool=pool.name,
                    reason=f"model {request.explicit_model!r} is not served by pool",
                )
            )
            continue

        if (
            routing_purpose is not None
            and pool.purposes
            and routing_purpose not in pool.purposes
        ):
            rejected.append(
                PoolRejection(
                    pool=pool.name,
                    reason=f"purpose {routing_purpose!r} not allowed on pool",
                )
            )
            continue

        selected_model = select_model_for_tier(pool, tier, request.explicit_model)
        family = model_family(pool.provider, selected_model, pool.family)

        if (
            routing_purpose == "review"
            and request.author_family
            and request.author_family != "unknown"
            and family.lower() == request.author_family.lower()
        ):
            rejected.append(
                PoolRejection(
                    pool=pool.name,
                    reason=(
                        f"same family {request.author_family!r} as author "
                        "(review requires a different family)"
                    ),
                )
            )
            continue

        if obs.quota_paused_until is not None and obs.quota_paused_until > request.now:
            detail = f": {obs.quota_paused_message}" if obs.quota_paused_message else ""
            until_iso = obs.quota_paused_until.isoformat()
            rejected.append(
                PoolRejection(
                    pool=pool.name,
                    reason=f"quota_paused until {until_iso}{detail}",
                )
            )
            continue

        if obs.account_limited:
            rejected.append(
                PoolRejection(
                    pool=pool.name,
                    reason="provider limit reached (usage telemetry)",
                )
            )
            continue

        if (
            pool.max_concurrent is not None
            and obs.active_sessions >= pool.max_concurrent
        ):
            cap = pool.max_concurrent
            rejected.append(
                PoolRejection(
                    pool=pool.name,
                    reason=f"at max_concurrent ({obs.active_sessions}/{cap})",
                )
            )
            continue

        remaining_ratios: list[float] = []
        limit_rejection: str | None = None

        if obs.used_percent_5h is not None:
            if obs.used_percent_5h >= 100.0:
                limit_rejection = f"5h limit reached ({obs.used_percent_5h:.0f}%)"
            else:
                remaining_ratios.append(
                    max(0.0, min(1.0, (100.0 - obs.used_percent_5h) / 100.0))
                )
        elif pool.limit_5h_tokens is not None and obs.tokens_5h is not None:
            if obs.tokens_5h >= pool.limit_5h_tokens:
                limit_rejection = (
                    f"5h token limit reached ({obs.tokens_5h}/{pool.limit_5h_tokens})"
                )
            else:
                remaining_ratios.append(
                    max(
                        0.0,
                        min(
                            1.0,
                            (pool.limit_5h_tokens - obs.tokens_5h)
                            / pool.limit_5h_tokens,
                        ),
                    )
                )

        if limit_rejection is None:
            if obs.used_percent_7d is not None:
                if obs.used_percent_7d >= 100.0:
                    limit_rejection = f"7d limit reached ({obs.used_percent_7d:.0f}%)"
                else:
                    remaining_ratios.append(
                        max(0.0, min(1.0, (100.0 - obs.used_percent_7d) / 100.0))
                    )
            elif pool.limit_7d_tokens is not None and obs.tokens_7d is not None:
                if obs.tokens_7d >= pool.limit_7d_tokens:
                    limit_rejection = (
                        "7d token limit reached "
                        f"({obs.tokens_7d}/{pool.limit_7d_tokens})"
                    )
                else:
                    remaining_ratios.append(
                        max(
                            0.0,
                            min(
                                1.0,
                                (pool.limit_7d_tokens - obs.tokens_7d)
                                / pool.limit_7d_tokens,
                            ),
                        )
                    )

        if limit_rejection is not None:
            rejected.append(PoolRejection(pool=pool.name, reason=limit_rejection))
            continue

        headroom_pct = (
            round(min(remaining_ratios) * 100.0, 1) if remaining_ratios else None
        )
        headroom_bps = round(headroom_pct * 100) if headroom_pct is not None else 10_000
        sort_key = (pool.priority, -headroom_bps, obs.active_sessions, pool.name)
        candidates.append((sort_key, pool, obs, selected_model, family, headroom_pct))

    if not candidates:
        label = routing_purpose or "default"
        detail = "; ".join(f"{item.pool} ({item.reason})" for item in rejected)
        return PoolRefusal(
            reason=f"no provider pool has headroom for purpose {label!r}: {detail}",
            rejected=tuple(rejected),
        )

    candidates.sort(key=lambda entry: entry[0])
    _, winner, obs, selected_model, family, headroom_pct = candidates[0]
    headroom_text = (
        f"{headroom_pct:.1f}% headroom ({obs.usage_source})"
        if headroom_pct is not None
        else f"headroom unknown ({obs.usage_source})"
    )
    wip_text = (
        f"{obs.active_sessions}/{winner.max_concurrent} active"
        if winner.max_concurrent is not None
        else f"{obs.active_sessions} active"
    )
    purpose_text = routing_purpose or "default"
    reason = (
        f"selected pool {winner.name!r} for purpose {purpose_text!r} "
        f"(tier {tier}, family {family}, {headroom_text}, {wip_text})"
    )
    return SelectedPool(
        pool=winner.name,
        provider=winner.provider,
        template=winner.effective_template,
        account=winner.account,
        model=selected_model,
        family=family,
        tier=tier,
        headroom_pct=headroom_pct,
        active_sessions=obs.active_sessions,
        max_concurrent=winner.max_concurrent,
        usage_source=obs.usage_source,
        observed_at=obs.observed_at.isoformat()
        if obs.observed_at is not None
        else None,
        reason=reason,
        rejected=tuple(rejected),
    )


__all__ = [
    "PoolRefusal",
    "PoolRejection",
    "PoolRequest",
    "PoolSpec",
    "PoolTelemetry",
    "SelectedPool",
    "Tier",
    "effective_routing_purpose",
    "model_family",
    "select_model_for_tier",
    "select_pool",
    "template_tag",
    "tier_for_purpose",
]
