// WI-4950: the terminal perf recorder — counters, percentiles, no text.
import { afterEach, describe, expect, it } from "vitest";

import {
  createTerminalPerf,
  noteComponentUpdate,
  noteWebglCreated,
  noteXtermCreated,
  percentile,
  resetPerfCountsForTests,
  type PerfEnv,
} from "../terminalPerf";

function fakeEnv() {
  let t = 1000;
  let tick: (() => void) | null = null;
  let onLong: ((d: number) => void) | null = null;
  let onFrame: ((t: number) => void) | null = null;
  const env: PerfEnv = {
    now: () => t,
    every: (_ms, fn) => {
      tick = fn;
      return () => {
        tick = null;
      };
    },
    observeLongTasks: (cb) => {
      onLong = cb;
      return () => {
        onLong = null;
      };
    },
    frames: (cb) => {
      onFrame = cb;
      return () => {
        onFrame = null;
      };
    },
    heapBytes: () => 5 * 1048576,
    facts: () => ({ ua: "test", dpr: 2 }),
  };
  return {
    env,
    advance: (ms: number) => {
      t += ms;
    },
    fire: () => tick?.(),
    long: (d: number) => onLong?.(d),
    frame: (at: number) => onFrame?.(at),
    stopped: () => tick === null && onLong === null && onFrame === null,
  };
}

describe("terminal perf recorder", () => {
  afterEach(() => resetPerfCountsForTests());

  it("computes percentiles", () => {
    expect(percentile([], 0.5)).toBe(0);
    expect(percentile([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 0.5)).toBe(5);
    expect(percentile([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], 0.95)).toBe(10);
  });

  it("measures keypress-to-echo and emits one summary per interval", () => {
    const f = fakeEnv();
    const events: Array<[string, Record<string, unknown>]> = [];
    const perf = createTerminalPerf({ sessionId: "s1", env: f.env, emit: (e, x) => events.push([e, x]) });
    perf.key();
    f.advance(40);
    perf.wsFrame(100);
    perf.key();
    f.advance(120);
    perf.wsFrame(50);
    f.long(80);
    f.long(60);
    perf.written(150);
    perf.parsed(150);
    perf.queueDepth(900);
    perf.setRenderer("webgl");
    perf.contextLost();
    noteXtermCreated();
    noteWebglCreated();
    noteComponentUpdate("sessionPanel");
    f.frame(100);
    f.frame(116);
    f.frame(200); // a gap of 84 ms: dropped frames
    f.fire();
    expect(events).toHaveLength(1);
    const [name, fields] = events[0]!;
    expect(name).toBe("term.perf");
    expect(fields).toMatchObject({
      session: "s1",
      longTasks: 2,
      longTaskWorstMs: 80,
      echoN: 2,
      echoP50Ms: 40,
      echoMaxMs: 120,
      wsFrames: 2,
      wsBytes: 150,
      writtenBytes: 150,
      parsedBytes: 150,
      queueMaxBytes: 900,
      renderer: "webgl",
      contextLosses: 1,
      liveXterm: 1,
      liveWebgl: 1,
      heapMb: 5,
      dpr: 2,
      updates: { sessionPanel: 1 },
    });
    expect(Number(fields.droppedFrames)).toBeGreaterThanOrEqual(3);
    // The window resets.
    const again = perf.summarise();
    expect(again).toMatchObject({ longTasks: 0, wsBytes: 0, echoN: 0 });
    expect(again).not.toHaveProperty("updates");
    perf.dispose();
    expect(f.stopped()).toBe(true);
  });

  it("ignores output that arrives long after a keypress", () => {
    const f = fakeEnv();
    const perf = createTerminalPerf({ sessionId: "s", env: f.env, emit: () => {} });
    perf.key();
    f.advance(5000);
    perf.wsFrame(10);
    expect(perf.summarise()).toMatchObject({ echoN: 0 });
  });

  it("carries only numbers, flags and short identifiers, never terminal text", () => {
    const f = fakeEnv();
    const perf = createTerminalPerf({ sessionId: "s", env: f.env, emit: () => {} });
    perf.wsFrame(10);
    for (const [k, v] of Object.entries(perf.summarise())) {
      if (typeof v === "string") expect(v.length, k).toBeLessThan(300);
    }
  });
});
