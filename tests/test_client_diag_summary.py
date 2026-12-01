"""WI-4950: the trace summariser names the slow stage."""

from __future__ import annotations

from typing import Any

from vogt.core.client_diag import summarise_trace, timeline


def _trace(events: list[dict[str, Any]]) -> dict[str, Any]:
    return {"session": "s", "note": "lag", "events": events, "facts": {}}


def test_network_delay_is_named_when_stamps_dominate() -> None:
    ev = []
    t = 1000
    for i in range(10):
        sent = t
        arrive = t + (5 if i % 2 == 0 else 400)  # spread above min is network
        ev += [{"t": arrive, "k": "srv", "v": sent}, {"t": arrive, "k": "ws", "v": 100}]
        ev += [
            {"t": arrive + 1, "k": "wq", "v": 100},
            {"t": arrive + 3, "k": "wd", "v": 100},
        ]
        t += 1000
    s = summarise_trace(_trace(ev))
    assert s["verdict"] == "network"
    assert s["stamped_frames"] == 10


def test_render_delay_is_named() -> None:
    ev = []
    for i in range(5):
        t = 1000 * i
        ev += [
            {"t": t, "k": "ws", "v": 10},
            {"t": t + 1, "k": "wq", "v": 10},
            {"t": t + 300, "k": "wd", "v": 10},
        ]
    assert summarise_trace(_trace(ev))["verdict"] == "xterm-render"


def test_main_thread_block_and_echo_percentiles() -> None:
    ev = [{"t": 10, "k": "long", "v": 400}] + [
        {"t": 20 + i, "k": "echo", "v": float(i + 1)} for i in range(10)
    ]
    s = summarise_trace(_trace(ev))
    assert s["verdict"] == "main-thread-blocked"
    assert s["echo_ms"]["p50"] == 5
    assert s["echo_ms"]["max"] == 10


def test_quiet_trace_and_empty_trace_are_safe() -> None:
    assert summarise_trace(_trace([]))["verdict"] == "none-evident"
    assert timeline(_trace([])) == []
    ev = [{"t": 0, "k": "ws", "v": 1}, {"t": 500, "k": "ws", "v": 1}]
    assert summarise_trace(_trace(ev))["worst_gaps"][0]["gap_ms"] == 500
