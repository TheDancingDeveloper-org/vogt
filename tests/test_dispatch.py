"""Dispatch profiles as data (WI-1323): the pure table and its validation."""

from __future__ import annotations

import pytest

from vogt.core import dispatch


def test_the_code_defaults_are_the_design_table() -> None:
    table = dispatch.resolve({})
    implement = table.profiles["implement"]
    assert (implement.template, implement.model) == ("claude", "sonnet")
    assert (implement.budget_turns, implement.budget_wall_clock_minutes) == (120, 90)
    assert implement.worktree and implement.repo_map and implement.autopilot
    careful = table.profiles["implement-careful"]
    assert (careful.template, careful.model, careful.effort) == (
        "claude",
        "opus",
        "low",
    )
    assert careful.budget_turns == 150
    review = table.profiles["review"]
    assert (review.model, review.effort, review.budget_turns) == ("opus", "low", 40)
    assert not review.autopilot and review.read_only
    assert table.profiles["mechanical"].model == "haiku"
    assert table.profiles["mechanical"].budget_turns == 60
    for name in ("investigate", "design"):
        profile = table.profiles[name]
        assert (profile.template, profile.model, profile.effort) == (
            "claude",
            "opus",
            "low",
        )
        assert profile.budget_turns == 60
    assert set(table.profiles) == set(dispatch.PURPOSES)
    assert table.max_workers_per_overseer == 5
    assert table.escalate_after_failed_reviews == 2
    assert table.review_by_oversight_only is True


def test_an_override_changes_only_the_field_it_names() -> None:
    table = dispatch.resolve({dispatch.PROFILES_KEY: {"implement": {"model": "x"}}})
    implement = table.profiles["implement"]
    assert implement.model == "x"
    assert implement.template == "claude"
    assert implement.budget_turns == 120
    assert table.profiles["review"] == dispatch.DEFAULT_PROFILES["review"]


def test_the_scalar_settings_resolve_from_their_value() -> None:
    table = dispatch.resolve(
        {
            dispatch.MAX_WORKERS_KEY: {"value": 3},
            dispatch.ESCALATE_KEY: {"value": 4},
            dispatch.REVIEW_BY_OVERSIGHT_KEY: {"value": False},
        }
    )
    assert table.max_workers_per_overseer == 3
    assert table.escalate_after_failed_reviews == 4
    assert table.review_by_oversight_only is False


def test_a_stale_stored_value_falls_back_to_the_default() -> None:
    table = dispatch.resolve(
        {
            dispatch.PROFILES_KEY: {"implement": {"model": 7}, "gone": {}},
            dispatch.MAX_WORKERS_KEY: {"value": "many"},
        }
    )
    assert table.profiles["implement"].model == "sonnet"
    assert table.max_workers_per_overseer == 5


@pytest.mark.parametrize(
    ("key", "value", "said"),
    [
        ("dispatch.profiles", {"deploy": {"model": "x"}}, "unknown purpose"),
        ("dispatch.profiles", {"implement": {"role": "oversight"}}, "role"),
        ("dispatch.profiles", {"review": {"permission_mode": "bypass"}}, "permission"),
        ("dispatch.profiles", {"review": {"budget_turns": 0}}, "budget_turns"),
        ("dispatch.max_workers_per_overseer", {"value": 0}, "value"),
        ("dispatch.max_workers_per_overseer", {"value": "five"}, "value"),
        ("dispatch.review_by_oversight_only", {"value": "maybe"}, "value"),
        ("dispatch.implement", {"model": "x"}, "unknown dispatch setting"),
    ],
)
def test_a_malformed_value_is_refused(
    key: str, value: dict[str, object], said: str
) -> None:
    with pytest.raises(dispatch.DispatchError, match=said):
        dispatch.validate(key, value)


def test_each_key_is_validated_by_its_own_shape() -> None:
    assert dispatch.validate("dispatch.max_workers_per_overseer", {"value": 5}) == {
        "value": 5
    }
    assert dispatch.validate("dispatch.escalate_after_failed_reviews", {"value": 2})
    assert dispatch.validate("dispatch.review_by_oversight_only", {"value": True})
    assert dispatch.validate(
        "dispatch.profiles", {"implement": {"model": "grok-4.8"}}
    ) == {"implement": {"model": "grok-4.8"}}
    assert dispatch.validate("dispatch.profiles", {}) == {}


def test_the_turn_budget_is_sized_by_the_model_it_runs() -> None:
    implement = dispatch.resolve({}).profiles["implement"]
    assert implement.turns_for("haiku") == 200
    assert implement.turns_for("claude-haiku-4-5-20251001") == 200
    assert implement.turns_for("sonnet-haikuish") == 120
    assert implement.turns_for("sonnet") == 120
    assert implement.turns_for(None) == 120


def test_a_model_turn_override_merges_and_is_validated() -> None:
    table = dispatch.resolve(
        {dispatch.PROFILES_KEY: {"review": {"budget_turns_by_model": {"haiku": 30}}}}
    )
    assert table.profiles["review"].turns_for("haiku") == 30
    assert table.profiles["review"].turns_for("opus") == 40
    with pytest.raises(dispatch.DispatchError):
        dispatch.validate(
            dispatch.PROFILES_KEY, {"review": {"budget_turns_by_model": {"haiku": 0}}}
        )


def test_the_budget_restart_cap_defaults_to_one_and_can_be_off() -> None:
    assert dispatch.resolve({}).budget_restarts_per_item == 1
    off = dispatch.resolve({dispatch.BUDGET_RESTARTS_KEY: {"value": 0}})
    assert off.budget_restarts_per_item == 0
    assert dispatch.validate(dispatch.BUDGET_RESTARTS_KEY, {"value": 0}) == {"value": 0}


def test_models_by_template_validates_and_merges() -> None:
    table = dispatch.resolve(
        {
            dispatch.PROFILES_KEY: {
                "implement": {"models_by_template": {"agy": "gemini-2.5-pro"}}
            }
        }
    )
    assert table.profiles["implement"].models_by_template == {"agy": "gemini-2.5-pro"}
    with pytest.raises(dispatch.DispatchError):
        dispatch.validate(
            dispatch.PROFILES_KEY,
            {"implement": {"models_by_template": {"agy": ""}}},
        )


def test_pool_dispatch_routes_by_purpose_headroom_wip_and_quota_pause() -> None:
    """WI-5061: pure pool routing across purposes, WIP, 5h/7d headroom, failover."""
    from datetime import UTC, datetime, timedelta

    from vogt.core import pool_dispatch

    now = datetime(2026, 12, 1, 12, 0, tzinfo=UTC)
    claude = pool_dispatch.PoolSpec(
        name="claude-main",
        provider="claude",
        account="acct1",
        models=("haiku", "sonnet", "opus"),
        limit_5h_tokens=1_000_000,
        limit_7d_tokens=10_000_000,
        max_concurrent=2,
        purposes=("mechanical", "implement", "review"),
    )
    agy1 = pool_dispatch.PoolSpec(
        name="agy-1",
        provider="agy",
        account="agy1",
        models=("gemini-2.5-flash", "gemini-2.5-pro"),
        limit_5h_tokens=1_000_000,
        max_concurrent=1,
        purposes=("mechanical", "implement", "review", "oversight"),
    )
    agy2 = pool_dispatch.PoolSpec(
        name="agy-2",
        provider="agy",
        account="agy2",
        models=("gemini-2.5-flash", "gemini-2.5-pro"),
        limit_5h_tokens=1_000_000,
        max_concurrent=1,
        purposes=("mechanical", "implement", "review", "oversight"),
    )
    pools = (claude, agy1, agy2)

    # mechanical -> small model
    picked = pool_dispatch.select_pool(
        pools,
        (),
        pool_dispatch.PoolRequest(
            now=now, purpose="mechanical", explicit_template="claude"
        ),
    )
    assert isinstance(picked, pool_dispatch.SelectedPool)
    assert picked.tier == "small"
    assert picked.model == "haiku"

    # implement -> mid tier, picks highest headroom pool from telemetry
    picked = pool_dispatch.select_pool(
        pools,
        (
            pool_dispatch.PoolTelemetry(
                pool_name="claude-main", tokens_5h=900_000, usage_source="transcript"
            ),
            pool_dispatch.PoolTelemetry(
                pool_name="agy-1", tokens_5h=600_000, usage_source="transcript"
            ),
            pool_dispatch.PoolTelemetry(
                pool_name="agy-2", tokens_5h=100_000, usage_source="transcript"
            ),
        ),
        pool_dispatch.PoolRequest(now=now, purpose="implement"),
    )
    assert isinstance(picked, pool_dispatch.SelectedPool)
    assert picked.pool == "agy-2"
    assert picked.tier == "mid"
    assert picked.model == "gemini-2.5-pro"
    assert picked.headroom_pct == 90.0

    # review -> different family from author (author was google -> picks anthropic)
    picked = pool_dispatch.select_pool(
        pools,
        (),
        pool_dispatch.PoolRequest(now=now, purpose="review", author_family="google"),
    )
    assert isinstance(picked, pool_dispatch.SelectedPool)
    assert picked.pool == "claude-main"
    assert picked.family == "anthropic"
    assert picked.model == "opus"

    # oversight -> configured oversight pool with headroom (never claude-main)
    picked = pool_dispatch.select_pool(
        pools,
        (
            pool_dispatch.PoolTelemetry(
                pool_name="agy-1",
                quota_paused_until=now + timedelta(minutes=45),
                quota_paused_message="Individual quota reached",
            ),
        ),
        pool_dispatch.PoolRequest(now=now, role="oversight"),
    )
    assert isinstance(picked, pool_dispatch.SelectedPool)
    assert picked.pool == "agy-2"
    assert any("quota_paused" in rej.reason for rej in picked.rejected)

    # All pools exhausted (WIP + quota_paused + 7d limit) -> refuses clearly
    refused = pool_dispatch.select_pool(
        pools,
        (
            pool_dispatch.PoolTelemetry(
                pool_name="claude-main",
                tokens_7d=10_000_000,
                usage_source="transcript",
            ),
            pool_dispatch.PoolTelemetry(
                pool_name="agy-1",
                quota_paused_until=now + timedelta(minutes=30),
            ),
            pool_dispatch.PoolTelemetry(pool_name="agy-2", active_sessions=1),
        ),
        pool_dispatch.PoolRequest(now=now, purpose="implement"),
    )
    assert isinstance(refused, pool_dispatch.PoolRefusal)
    assert "claude-main" in refused.reason and "7d token limit" in refused.reason
    assert "agy-1" in refused.reason and "quota_paused" in refused.reason
    assert "agy-2" in refused.reason and "max_concurrent" in refused.reason
