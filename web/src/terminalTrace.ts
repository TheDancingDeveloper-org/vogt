// On-demand terminal trace (WI-4950).
//
// `?perf=1` (remembered in localStorage) or `vogt.perf=1` turns on a 60 s ring
// buffer of timestamped events per terminal: WebSocket frame sizes and arrival,
// xterm write queued and parsed, key and echo, long tasks, resize, wake and
// replay. "Send diagnostics" uploads it with the session id and a note to
// `POST /api/client-diag`.
//
// Events hold numbers and a short label only. Never terminal text: a frame is
// recorded by its byte length, a key by its time.

import { diagEnabled } from "./diag";

export const TRACE_WINDOW_MS = 60_000;
/** Hard cap so a flood cannot grow the buffer or the upload without bound. */
export const TRACE_MAX_EVENTS = 4000;
const FLAG = "vogt.perf";
const MAX_LABEL = 24;

/** One trace event: client epoch ms, a kind, up to two numbers, a short label. */
export interface TraceEvent {
  t: number;
  k: string;
  v?: number;
  w?: number;
  s?: string;
}

export interface TraceUpload {
  session: string;
  note: string;
  started: number;
  sent: number;
  events: TraceEvent[];
  facts: Record<string, unknown>;
}

/** Whether tracing is on: a URL flag (remembered), else the stored flag. */
export function traceEnabled(): boolean {
  if (!diagEnabled()) return false;
  try {
    const q = new URLSearchParams(globalThis.location?.search ?? "").get("perf");
    if (q === "1") localStorage.setItem(FLAG, "1");
    else if (q === "0") localStorage.removeItem(FLAG);
    return localStorage.getItem(FLAG) === "1";
  } catch {
    return false;
  }
}

export class TraceBuffer {
  private events: TraceEvent[] = [];
  readonly started: number;

  constructor(
    readonly sessionId: string,
    private readonly clock: () => number = Date.now,
  ) {
    this.started = clock();
  }

  record(k: string, v?: number, w?: number, s?: string): void {
    const t = this.clock();
    const ev: TraceEvent = { t, k };
    if (v !== undefined && Number.isFinite(v)) ev.v = Math.round(v * 10) / 10;
    if (w !== undefined && Number.isFinite(w)) ev.w = Math.round(w * 10) / 10;
    if (s) ev.s = s.slice(0, MAX_LABEL);
    this.events.push(ev);
    // Trim lazily: drop what fell out of the window, then enforce the cap.
    if (this.events.length > TRACE_MAX_EVENTS) this.events.splice(0, this.events.length - TRACE_MAX_EVENTS);
    const cutoff = t - TRACE_WINDOW_MS;
    if (this.events[0] && this.events[0].t < cutoff) {
      let i = 0;
      while (i < this.events.length && (this.events[i]?.t ?? t) < cutoff) i += 1;
      this.events.splice(0, i);
    }
  }

  snapshot(): TraceEvent[] {
    return this.events.slice();
  }

  upload(note: string, facts: Record<string, unknown>): TraceUpload {
    return {
      session: this.sessionId,
      note: note.slice(0, 500),
      started: this.started,
      sent: this.clock(),
      events: this.snapshot(),
      facts,
    };
  }
}

const buffers = new Map<string, TraceBuffer>();

/** The live trace for a session, created on first use. */
export function traceFor(sessionId: string): TraceBuffer {
  let b = buffers.get(sessionId);
  if (!b) {
    b = new TraceBuffer(sessionId);
    buffers.set(sessionId, b);
  }
  return b;
}

export function dropTrace(sessionId: string): void {
  buffers.delete(sessionId);
}

export function resetTracesForTests(): void {
  buffers.clear();
}
