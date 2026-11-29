// WI-4950: the 60 s trace ring buffer and its upload shape.
import { afterEach, describe, expect, it, vi } from "vitest";

import { TRACE_MAX_EVENTS, TRACE_WINDOW_MS, TraceBuffer, traceEnabled } from "../terminalTrace";
import { createTerminalPerf, type PerfEnv } from "../terminalPerf";

describe("terminal trace", () => {
  afterEach(() => {
    localStorage.clear();
    window.history.replaceState({}, "", "/");
  });

  it("drops events older than the window", () => {
    let now = 1_000_000;
    const b = new TraceBuffer("s1", () => now);
    b.record("ws", 10);
    now += TRACE_WINDOW_MS + 1;
    b.record("ws", 20);
    expect(b.snapshot().map((e) => e.v)).toEqual([20]);
  });

  it("caps the event count", () => {
    const now = 5;
    const b = new TraceBuffer("s1", () => now);
    for (let i = 0; i < TRACE_MAX_EVENTS + 50; i += 1) b.record("ws", i);
    expect(b.snapshot()).toHaveLength(TRACE_MAX_EVENTS);
    expect(b.snapshot()[0]?.v).toBe(50);
  });

  it("clips labels and builds an upload without text fields", () => {
    const b = new TraceBuffer("s1", () => 9);
    b.record("wake", undefined, undefined, "x".repeat(100));
    const up = b.upload("n".repeat(900), { dpr: 2 });
    expect(up.session).toBe("s1");
    expect(up.note).toHaveLength(500);
    expect(up.events[0]?.s).toHaveLength(24);
    expect(Object.keys(up.events[0] ?? {}).sort()).toEqual(["k", "s", "t"]);
  });

  it("is on only for ?perf=1 or the stored flag, and honours vogt.diag=0", () => {
    expect(traceEnabled()).toBe(false);
    window.history.replaceState({}, "", "/?perf=1");
    expect(traceEnabled()).toBe(true);
    window.history.replaceState({}, "", "/");
    expect(traceEnabled()).toBe(true); // remembered
    localStorage.setItem("vogt.diag", "0");
    expect(traceEnabled()).toBe(false);
    localStorage.removeItem("vogt.diag");
    window.history.replaceState({}, "", "/?perf=0");
    expect(traceEnabled()).toBe(false);
  });

  it("receives every recorder hook", () => {
    let t = 100;
    const env: PerfEnv = {
      now: () => t,
      every: () => () => {},
      observeLongTasks: (cb) => {
        cb(70);
        return () => {};
      },
      frames: () => () => {},
      heapBytes: () => null,
      facts: () => ({}),
    };
    const trace = new TraceBuffer("s", () => t);
    const perf = createTerminalPerf({ sessionId: "s", env, emit: vi.fn(), trace });
    perf.key();
    t += 30;
    perf.wsFrame(64);
    perf.written(64);
    perf.parsed(64);
    perf.mark("resize", 80, 24);
    expect(trace.snapshot().map((e) => e.k)).toEqual(["long", "key", "ws", "echo", "wq", "wd", "resize"]);
  });
});
