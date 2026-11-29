// Terminal performance counters (WI-4950).
//
// While a terminal is mounted this keeps cheap counters and, every 30 s, emits
// one `term.perf` summary through diag.ts so it lands on the engine's log
// stream. The recorder holds sizes and timings only — never terminal text.
//
// Overhead budget: each hook is a few integer operations. Frame counting is a
// single rAF callback that does arithmetic; long tasks come from a
// PerformanceObserver. Nothing here may throw into the terminal, and every
// entry point is a no-op when `vogt.diag=0`.

import { diag, diagEnabled } from "./diag";
import type { TraceBuffer } from "./terminalTrace";

export const PERF_SUMMARY_MS = 30_000;
/** A keypress with no echo inside this window is not counted as a latency. */
const ECHO_WINDOW_MS = 2000;
const MAX_PENDING_KEYS = 16;
/** Latency samples kept per window (reservoir by overwrite). */
const MAX_LATENCY_SAMPLES = 512;
/** A frame gap above this is a dropped frame; 2 x 16.7 ms rounded up. */
const DROPPED_FRAME_MS = 34;

// --- process-wide counts (WI-3129: live xterm and WebGL instances) ---------

let liveXterms = 0;
let liveWebgl = 0;
const updateCounts = new Map<string, number>();

export function noteXtermCreated(): void {
  liveXterms += 1;
}
export function noteXtermDisposed(): void {
  liveXterms = Math.max(0, liveXterms - 1);
}
export function noteWebglCreated(): void {
  liveWebgl += 1;
}
export function noteWebglDisposed(): void {
  liveWebgl = Math.max(0, liveWebgl - 1);
}
export function liveInstanceCounts(): { xterm: number; webgl: number } {
  return { xterm: liveXterms, webgl: liveWebgl };
}

/**
 * Count one reactive update of a named component (WI-2328). Solid does not
 * re-render, so callers count the effect that re-runs the component's view.
 */
export function noteComponentUpdate(name: string): void {
  updateCounts.set(name, (updateCounts.get(name) ?? 0) + 1);
}

// --- percentile helper ------------------------------------------------------

export function percentile(sorted: number[], p: number): number {
  if (sorted.length === 0) return 0;
  const idx = Math.min(sorted.length - 1, Math.max(0, Math.ceil(p * sorted.length) - 1));
  return sorted[idx] ?? 0;
}

// --- the recorder -----------------------------------------------------------

export type Renderer = "webgl" | "dom";

export interface PerfEnv {
  now(): number;
  /** Install a repeating timer; returns a cancel function. */
  every(ms: number, fn: () => void): () => void;
  /** Observe long tasks; returns a stop function. Absent host → no-op. */
  observeLongTasks(onTask: (durationMs: number) => void): () => void;
  /** Drive a per-frame callback; returns a stop function. */
  frames(onFrame: (t: number) => void): () => void;
  heapBytes(): number | null;
  facts(): Record<string, unknown>;
}

function browserEnv(): PerfEnv {
  return {
    now: () => performance.now(),
    every: (ms, fn) => {
      const h = setInterval(fn, ms);
      return () => clearInterval(h);
    },
    observeLongTasks: (onTask) => {
      try {
        if (typeof PerformanceObserver === "undefined") return () => {};
        const supported = PerformanceObserver.supportedEntryTypes ?? [];
        if (!supported.includes("longtask")) return () => {};
        const obs = new PerformanceObserver((list) => {
          for (const e of list.getEntries()) onTask(e.duration);
        });
        obs.observe({ entryTypes: ["longtask"] });
        return () => obs.disconnect();
      } catch {
        return () => {};
      }
    },
    frames: (onFrame) => {
      if (typeof requestAnimationFrame !== "function") return () => {};
      let handle = 0;
      let live = true;
      const tick = (t: number) => {
        if (!live) return;
        onFrame(t);
        handle = requestAnimationFrame(tick);
      };
      handle = requestAnimationFrame(tick);
      return () => {
        live = false;
        cancelAnimationFrame(handle);
      };
    },
    heapBytes: () => {
      const mem = (performance as Performance & { memory?: { usedJSHeapSize: number } }).memory;
      return mem ? mem.usedJSHeapSize : null;
    },
    facts: () => {
      let standalone = false;
      try {
        standalone =
          Boolean(window.matchMedia?.("(display-mode: standalone)")?.matches) ||
          Boolean((navigator as Navigator & { standalone?: boolean }).standalone);
      } catch {
        /* keep false */
      }
      return {
        ua: navigator.userAgent,
        screen: `${screen.width}x${screen.height}`,
        dpr: window.devicePixelRatio,
        standalone,
        appVersion: (import.meta.env?.VITE_APP_VERSION as string | undefined) ?? null,
      };
    },
  };
}

export interface TerminalPerf {
  /** A WebSocket output frame arrived (live, not replay). */
  wsFrame(bytes: number): void;
  /** Bytes handed to xterm.write. */
  written(bytes: number): void;
  /** xterm's write callback fired for those bytes. */
  parsed(bytes: number): void;
  /** Bytes sitting in the coalescer / replay queue right now. */
  queueDepth(bytes: number): void;
  key(): void;
  setRenderer(r: Renderer): void;
  contextLost(): void;
  /** A timeline-only event for the trace (no-op when tracing is off). */
  mark(kind: string, v?: number, w?: number, label?: string): void;
  /** Emit a summary now and reset the window. */
  summarise(): Record<string, unknown>;
  dispose(): void;
}

export interface TerminalPerfOptions {
  sessionId: string;
  env?: PerfEnv;
  /** When set, every hook also lands in this ring buffer. */
  trace?: TraceBuffer | null;
  /** Sink for the summary; defaults to diag(). */
  emit?: (event: string, fields: Record<string, unknown>) => void;
}

export function createTerminalPerf(opts: TerminalPerfOptions): TerminalPerf {
  const env = opts.env ?? browserEnv();
  const emit = opts.emit ?? diag;
  const enabled = opts.env !== undefined || diagEnabled();
  if (!enabled) return NOOP;

  let windowStart = env.now();
  let longTasks = 0;
  let longTaskWorst = 0;
  let latencies: number[] = [];
  let latencyN = 0;
  let wsBytes = 0;
  let wsFrames = 0;
  let writtenBytes = 0;
  let parsedBytes = 0;
  let queueMax = 0;
  let frames = 0;
  let dropped = 0;
  let lastFrame = 0;
  let renderer: Renderer = "dom";
  let contextLosses = 0;
  const pendingKeys: number[] = [];
  const updatesAtStart = new Map(updateCounts);
  let facts: Record<string, unknown> | null = null;

  const trace = opts.trace ?? null;
  const stopLong = env.observeLongTasks((d) => {
    trace?.record("long", d);
    longTasks += 1;
    if (d > longTaskWorst) longTaskWorst = d;
  });
  const stopFrames = env.frames((t) => {
    if (lastFrame !== 0 && t - lastFrame > DROPPED_FRAME_MS) {
      dropped += Math.max(1, Math.round((t - lastFrame) / 16.7) - 1);
    }
    lastFrame = t;
    frames += 1;
  });

  const summarise = (): Record<string, unknown> => {
    const now = env.now();
    const secs = Math.max(0.001, (now - windowStart) / 1000);
    const sorted = latencies.slice().sort((a, b) => a - b);
    const updates: Record<string, number> = {};
    for (const [name, n] of updateCounts) {
      const delta = n - (updatesAtStart.get(name) ?? 0);
      if (delta > 0) updates[name] = delta;
    }
    facts ??= env.facts();
    const heap = env.heapBytes();
    const live = liveInstanceCounts();
    const out: Record<string, unknown> = {
      session: opts.sessionId,
      windowMs: Math.round(now - windowStart),
      longTasks,
      longTaskWorstMs: Math.round(longTaskWorst),
      echoN: latencyN,
      echoP50Ms: Math.round(percentile(sorted, 0.5)),
      echoP95Ms: Math.round(percentile(sorted, 0.95)),
      echoMaxMs: Math.round(sorted.at(-1) ?? 0),
      wsFrames,
      wsBytes,
      writtenBytes,
      parsedBytes,
      queueMaxBytes: queueMax,
      fps: Math.round((frames / secs) * 10) / 10,
      droppedFrames: dropped,
      renderer,
      contextLosses,
      liveXterm: live.xterm,
      liveWebgl: live.webgl,
      heapMb: heap === null ? null : Math.round(heap / 1048576),
      visible: typeof document === "undefined" ? true : document.visibilityState === "visible",
      ...facts,
    };
    if (Object.keys(updates).length > 0) out.updates = updates;
    // Reset the window.
    windowStart = now;
    longTasks = 0;
    longTaskWorst = 0;
    latencies = [];
    latencyN = 0;
    wsBytes = 0;
    wsFrames = 0;
    writtenBytes = 0;
    parsedBytes = 0;
    queueMax = 0;
    frames = 0;
    dropped = 0;
    contextLosses = 0;
    updatesAtStart.clear();
    for (const [k, v] of updateCounts) updatesAtStart.set(k, v);
    return out;
  };

  const stopTimer = env.every(PERF_SUMMARY_MS, () => {
    try {
      emit("term.perf", summarise());
    } catch {
      /* never break the terminal */
    }
  });

  return {
    wsFrame(bytes) {
      wsFrames += 1;
      wsBytes += bytes;
      trace?.record("ws", bytes);
      // The first output after a keypress is taken as its echo.
      const now = env.now();
      while (pendingKeys.length > 0 && now - (pendingKeys[0] ?? now) > ECHO_WINDOW_MS) {
        pendingKeys.shift();
      }
      const at = pendingKeys.shift();
      if (at !== undefined) {
        latencyN += 1;
        const ms = now - at;
        trace?.record("echo", ms);
        if (latencies.length < MAX_LATENCY_SAMPLES) latencies.push(ms);
        else latencies[latencyN % MAX_LATENCY_SAMPLES] = ms;
      }
    },
    written(bytes) {
      writtenBytes += bytes;
      trace?.record("wq", bytes);
    },
    parsed(bytes) {
      parsedBytes += bytes;
      trace?.record("wd", bytes);
    },
    queueDepth(bytes) {
      if (bytes > queueMax) queueMax = bytes;
    },
    key() {
      trace?.record("key");
      if (pendingKeys.length >= MAX_PENDING_KEYS) pendingKeys.shift();
      pendingKeys.push(env.now());
    },
    setRenderer(r) {
      renderer = r;
    },
    contextLost() {
      contextLosses += 1;
    },
    mark(kind, v, w, label) {
      trace?.record(kind, v, w, label);
    },
    summarise,
    dispose() {
      stopTimer();
      stopLong();
      stopFrames();
    },
  };
}

const NOOP: TerminalPerf = {
  wsFrame() {},
  written() {},
  parsed() {},
  queueDepth() {},
  key() {},
  setRenderer() {},
  contextLost() {},
  mark() {},
  summarise: () => ({}),
  dispose() {},
};

/** Test seam. */
export function resetPerfCountsForTests(): void {
  liveXterms = 0;
  liveWebgl = 0;
  updateCounts.clear();
}
