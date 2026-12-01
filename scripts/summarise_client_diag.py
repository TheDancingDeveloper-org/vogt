#!/usr/bin/env python3
"""Summarise a stored terminal trace: timeline, worst gaps, slowest stage (WI-4950).

Reads the JSON of `GET /api/sessions/{id}/client-diag` (or one stored trace, or
a bare upload) from a file or stdin:

    curl -s -H "Authorization: Bearer $TOKEN" \\
      "$ENGINE/api/sessions/$ID/client-diag" | scripts/summarise_client_diag.py
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "src"))

from vogt.core.client_diag import summarise_trace, timeline


def traces_in(doc: object) -> list[dict[str, Any]]:
    if isinstance(doc, dict) and isinstance(doc.get("traces"), list):
        return [t.get("trace", t) for t in doc["traces"] if isinstance(t, dict)]
    if isinstance(doc, dict) and "trace" in doc:
        return [doc["trace"]]
    if isinstance(doc, dict):
        return [doc]
    return []


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("file", nargs="?", help="JSON file (default: stdin)")
    ap.add_argument(
        "--timeline", type=int, default=0, metavar="N", help="also print N event lines"
    )
    args = ap.parse_args()
    raw = Path(args.file).read_text() if args.file else sys.stdin.read()
    found = traces_in(json.loads(raw))
    if not found:
        print("no traces", file=sys.stderr)
        return 1
    for trace in found:
        s = summarise_trace(trace)
        print(f"session {s['session']}  span {s['span_ms']} ms  events {s['events']}")
        if s["note"]:
            print(f"note: {s['note']}")
        e = s["echo_ms"]
        print(
            f"key->echo ms: n={e['n']} p50={e['p50']:.0f} "
            f"p95={e['p95']:.0f} max={e['max']:.0f}"
        )
        for stage, ms in s["stage_p95_ms"].items():
            print(f"  {stage:<20} {ms:>8.1f} ms (p95; main-thread: worst)")
        print(
            f"long tasks: {s['long_tasks']['n']} "
            f"worst {s['long_tasks']['worst_ms']:.0f} ms"
        )
        for g in s["worst_gaps"]:
            print(f"  gap {g['gap_ms']:.0f} ms between output frames at {g['at']:.0f}")
        print(f"slowest stage: {s['verdict']}")
        if args.timeline:
            print("\n".join(timeline(trace, args.timeline)))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
