"""Summarise a PWA terminal performance trace (WI-4950).

A trace is the ring buffer "Send diagnostics" uploads: events of
``{t, k, v?, w?, s?}`` with client epoch milliseconds in ``t`` and one of these
kinds in ``k``:

``ws``     WebSocket output frame arrived, ``v`` bytes
``srv``    engine send time (epoch ms in ``v``) of the frame that follows
``wq``     bytes handed to xterm.write, ``v`` bytes
``wd``     xterm parsed those bytes (write callback), ``v`` bytes
``key``    a keystroke was sent
``echo``   first output after a key, ``v`` ms later
``long``   a main-thread long task, ``v`` ms
``resize`` ``v`` cols, ``w`` rows
``wake``   the app woke, ``s`` reason
``snap-start`` / ``snap-done``  a replay began / ended

Pure: no I/O, no clock. The events carry sizes and timings only, never
terminal text, so a summary is safe to print.
"""

from __future__ import annotations

import itertools
import math
from collections.abc import Mapping, Sequence
from typing import Any

#: A gap between consecutive output frames longer than this is "worst gap" material.
GAP_FLOOR_MS = 100


def _pct(values: list[float], p: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    idx = min(len(ordered) - 1, max(0, math.ceil(p * len(ordered)) - 1))
    return ordered[idx]


def summarise_trace(trace: Mapping[str, Any]) -> dict[str, Any]:
    """Name the stage the time goes to, with the numbers behind the verdict."""
    events: Sequence[Mapping[str, Any]] = sorted(
        (e for e in trace.get("events", []) if isinstance(e, Mapping)),
        key=lambda e: e.get("t", 0),
    )
    echoes = [float(e["v"]) for e in events if e.get("k") == "echo" and "v" in e]
    longs = [float(e["v"]) for e in events if e.get("k") == "long" and "v" in e]

    # Network: engine send time -> client arrival, for each stamped frame. The
    # stamp is a separate frame immediately ahead of its output, so it pairs
    # with the next `ws`. Clock skew shifts every sample equally, so report the
    # spread above the minimum, not the raw difference.
    raw_net: list[float] = []
    pending: float | None = None
    # Client queue: arrival -> xterm write handed over (coalescer wait), and
    # render: write handed over -> parsed. Pair FIFO by order.
    arrivals: list[float] = []
    writes: list[tuple[float, float]] = []
    parsed: list[float] = []
    for e in events:
        k = e.get("k")
        if k == "srv" and "v" in e:
            pending = float(e["v"])
        elif k == "ws":
            arrivals.append(float(e["t"]))
            if pending is not None:
                raw_net.append(float(e["t"]) - pending)
                pending = None
        elif k == "wq":
            writes.append((float(e["t"]), float(e.get("v", 0))))
        elif k == "wd":
            parsed.append(float(e["t"]))
    base = min(raw_net) if raw_net else 0.0
    network = [x - base for x in raw_net]
    queue = [w[0] - a for a, w in zip(arrivals, writes, strict=False) if w[0] >= a]
    render = [p - w[0] for w, p in zip(writes, parsed, strict=False) if p >= w[0]]

    ws_times = [float(e["t"]) for e in events if e.get("k") == "ws"]
    gaps = sorted(
        ((b - a, a) for a, b in itertools.pairwise(ws_times) if b - a >= GAP_FLOOR_MS),
        reverse=True,
    )[:5]

    stages = {
        "network": _pct(network, 0.95),
        "client-queue": _pct(queue, 0.95),
        "xterm-render": _pct(render, 0.95),
        "main-thread-blocked": max(longs, default=0.0),
    }
    slowest = max(stages, key=lambda s: stages[s])
    verdict = slowest if stages[slowest] >= 16 else "none-evident"
    first = events[0]["t"] if events else 0
    last = events[-1]["t"] if events else 0
    return {
        "session": trace.get("session"),
        "note": trace.get("note", ""),
        "span_ms": last - first,
        "events": len(events),
        "echo_ms": {
            "n": len(echoes),
            "p50": _pct(echoes, 0.5),
            "p95": _pct(echoes, 0.95),
            "max": max(echoes, default=0.0),
        },
        "stage_p95_ms": {k: round(v, 1) for k, v in stages.items()},
        "stamped_frames": len(network),
        "long_tasks": {"n": len(longs), "worst_ms": max(longs, default=0.0)},
        "worst_gaps": [{"gap_ms": g, "at": at} for g, at in gaps],
        "verdict": verdict,
        "facts": trace.get("facts", {}),
    }


def timeline(trace: Mapping[str, Any], limit: int = 80) -> list[str]:
    """One line per event, relative to the first, for the worst moments first read."""
    events = sorted(
        (e for e in trace.get("events", []) if isinstance(e, Mapping)),
        key=lambda e: e.get("t", 0),
    )
    if not events:
        return []
    t0 = events[0]["t"]
    lines = []
    for e in events[:limit]:
        extra = " ".join(f"{name}={e[name]}" for name in ("v", "w", "s") if name in e)
        lines.append(f"+{e['t'] - t0:>7}ms  {e.get('k', '?'):<10} {extra}".rstrip())
    return lines
