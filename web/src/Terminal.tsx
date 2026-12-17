import { Component, Show, createEffect, createSignal, onCleanup, onMount } from "solid-js";
import { listSessions } from "./vogtApi";

import { Terminal as XTerm } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import { WebLinksAddon } from "@xterm/addon-web-links";
import { SearchAddon, type ISearchResultChangeEvent } from "@xterm/addon-search";
import { SerializeAddon } from "@xterm/addon-serialize";
import "@xterm/xterm/css/xterm.css";
import { attachWebglRenderer } from "./terminalRenderer";
import { dropTrace, traceEnabled, traceFor, type TraceBuffer } from "./terminalTrace";
import {
  createTerminalPerf,
  noteComponentUpdate,
  noteWebglCreated,
  noteWebglDisposed,
  noteXtermCreated,
  noteXtermDisposed,
  type TerminalPerf,
} from "./terminalPerf";
import { createTerminalWriteCoalescer, type TerminalWriteCoalescer } from "./terminalWriteCoalesce";
import { api, openAttach, reportAuthResponse } from "./api";
import { recheckAuth } from "./authRecheck";
import type { RuntimeSocket } from "./runtimeTransport";
import { readClipboardText, writeClipboardText } from "./clipboard";
import { decodeOsc52 } from "./terminalClipboard";
import { terminalContextMenuAction, terminalWordAt } from "./terminalContextMenu";
import { type CompositionInput, wireCompositionInput } from "./terminalComposition";
import { sessionsStore } from "./store";
import { wakeSession } from "./sessionHibernation";
import { getTheme, TERMINAL_THEME_EVENT } from "./terminalThemes";
import {
  formatTerminalInputLimit,
  MAX_TERMINAL_INPUT_BYTES,
  terminalInputTooLarge,
} from "./terminalInput";
import {
  loadTerminalCache,
  MAX_TERMINAL_CACHE_BYTES,
  type TerminalCacheEntry,
} from "./terminalCache";
import { createReplayReplyGuard } from "./terminalReplyGuard";
import { postTerminalCacheWrite } from "./terminalCacheOffthread";
import {
  CACHE_PERSIST_IDLE_TIMEOUT_MS,
  CACHE_PERSIST_INTERVAL_MS,
  cacheNeedsPersist,
  installCacheFlushOnPageHide,
  scheduleOnIdle,
  shouldScheduleCachePersist,
  type IdleHandle,
} from "./terminalCacheSchedule";
import {
  createReplayQueue,
  prepareReplayTail,
  recordReplayMeasure,
  replayClock,
  scheduleReplay,
  shouldDeferCacheReplay,
  snapshotStartPosition,
  type ReplayHandle,
  type ReplayTail,
} from "./terminalReplay";
import { planDormantResume } from "./terminalDormancy";
import { acquireDormantSlot, releaseDormantSlot } from "./dormantSlots";
import { acquireInitialAttach } from "./initialAttachSlots";

/** How long one `session.list` answer serves every terminal that mounts. */
const WORK_ITEM_LINKS_TTL_MS = 5000;
type LinksRead = { at: number; answer: ReturnType<typeof listSessions> };
const workItemLinksRead: { live: LinksRead | null; stopped: LinksRead | null } = { live: null, stopped: null };

/** Drop the shared reads, so the next mount asks again (tests). */
export function forgetWorkItemLinks(): void {
  workItemLinksRead.live = null;
  workItemLinksRead.stopped = null;
}

/**
 * One shared read for every terminal mounting together. Each mount used to
 * read it for itself, so warming ~70 terminals fired ~70 full lists in under a
 * second (WI-1413). A failed read is not kept.
 */
function sharedLinksRead(which: "live" | "stopped"): ReturnType<typeof listSessions> {
  const now = Date.now();
  const held = workItemLinksRead[which];
  if (held && now - held.at < WORK_ITEM_LINKS_TTL_MS) return held.answer;
  // Two columns off the declared table (`starters_only`): no engine call and
  // no transcript read per row, unlike a whole `mode=full` list (WI-4543).
  const narrow = { mode: "full", starters_only: true, fields: ["engine_session_id", "work_item"], limit: 500 } as const;
  const answer = listSessions(which === "live" ? { ...narrow } : { ...narrow, include_stopped: true });
  const read = { at: now, answer };
  workItemLinksRead[which] = read;
  answer.catch(() => {
    if (workItemLinksRead[which] === read) workItemLinksRead[which] = null;
  });
  return answer;
}

/**
 * The Vogt session id (`ses_…`) a terminal's PTY belongs to, or null when
 * the PTY was opened without one (a GUI-opened terminal).
 */
export async function sessionLinkFor(sessionId: string): Promise<string | null> {
  const find = (answer: Awaited<ReturnType<typeof listSessions>>) =>
    (answer.sessions ?? []).find((row) => row.engine_session_id === sessionId);
  const row = find(await sharedLinksRead("live")) ?? find(await sharedLinksRead("stopped"));
  return row?.id ?? null;
}

/**
 * The work item a terminal's session was opened for, or null. The live
 * sessions are asked first: a terminal mostly shows a running PTY, and that
 * list is short. Only a PTY the live list does not hold (a finished run still
 * had a subject) asks again with the stopped ones (WI-4532).
 */
export async function workItemLinkFor(sessionId: string): Promise<string | null> {
  const find = (answer: Awaited<ReturnType<typeof listSessions>>) =>
    (answer.sessions ?? []).find((row) => row.engine_session_id === sessionId);
  const live = find(await sharedLinksRead("live"));
  if (live) return live.work_item ?? null;
  return find(await sharedLinksRead("stopped"))?.work_item ?? null;
}


// Cap on the scrollback the serialized cache persists. A 5000-line scrollback
// full of wide chars and colour serializes large; 2000 lines keeps the cache
// entry and the one-write restore bounded while still filling the viewport and
// a deep scroll on reload (WI-129).
const SERIALIZE_MAX_SCROLLBACK = 2000;

// Ids for restarted output streams, unique across panes and tabs, so a cache
// record can tell which stream wrote it.
let cacheStreamCounter = 0;
const newCacheStreamId = (): string =>
  `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}-${(cacheStreamCounter++).toString(36)}`;
import { beginForegroundReplay } from "./terminalPrewarm";
import {
  FOREIGN_SIZE_DEBOUNCE_MS,
  RESIZE_SEND_DEBOUNCE_MS,
  TerminalSizeTracker,
  claimsOnFit,
  type TermSize,
} from "./terminalSize";
import {
  clampTerminalFontSize,
  DEFAULT_TERMINAL_FONT_SIZE,
  readTerminalFontSize,
  TERMINAL_FONT_FAMILY,
  TERMINAL_FONT_SIZE_EVENT,
} from "./terminalFont";
import { installTerminalSymbolFonts } from "./terminalSymbolFonts";
import Dialog from "./Dialog";
import {
  classifyClose,
  formatQueuedBytes,
  formatReconnectStatus,
  RECONNECT_GAVE_UP,
  ReconnectTracker,
  RETURN_QUIET_MS,
} from "./terminalReconnect";
import { applyStickyMods } from "./terminalModifiers";
import { isBehindLiveTail } from "./terminalScrollState";
import {
  beginTerminalTouch,
  moveTerminalTouch,
  TERMINAL_LONG_PRESS_MS,
  terminalCellAt,
  startTerminalFling,
  stepTerminalFling,
  type TerminalFling,
  type TerminalTouchGesture,
} from "./terminalTouch";
import { onPageVisibility, onWake } from "./wakeCoordinator";
import { SocketWatchdog } from "./terminalWatchdog";

export interface TerminalActions {
  /** Copy the current xterm selection to the system clipboard. Returns true on success. */
  copy: () => Promise<boolean>;
  /** Read clipboard and inject as PTY stdin. */
  paste: () => Promise<void>;
  /** Tell xterm to select everything in the visible buffer. */
  selectAll: () => void;
  /** Optional higher-level action implemented by TerminalWorkspace. */
  focusComposer?: () => void;
  /** Jump to the next match of `query` in this pane's buffer (find bar). */
  findNext?: (query: string) => void;
  /** Jump to the previous match of `query` in this pane's buffer. */
  findPrevious?: (query: string) => void;
  /** Drop all search highlights in this pane. */
  clearSearch?: () => void;
}

// Search-match highlight colours. matchOverviewRuler and
// activeMatchColorOverviewRuler are required by the addon's typings; the ruler
// is off but the fields must be present for onDidChangeResults to fire.
const SEARCH_DECORATIONS = {
  matchBackground: "#5c4b00",
  matchOverviewRuler: "#d29922",
  activeMatchBackground: "#d29922",
  activeMatchColorOverviewRuler: "#f0f6fc",
} as const;

interface Props {
  sessionId: string;
  /** Keep xterm mounted while parking the live socket for an inactive pane. */
  parked?: boolean;
  /** A swipe preview (WI-2706): show the cached screen only, open no socket.
   *  Clearing it later resumes the pane like an unparked one. */
  preview?: boolean;
  /** This pane's workspace is the one on screen, even if another half of its
   *  split has the keyboard. A visible pane attaches on load; only a pane in a
   *  workspace the reader is not looking at is subject to the load cap. */
  workspaceActive?: boolean;
  /** Exposed so the parent can inject mobile-modkey input straight into the PTY. */
  registerSend?: (fn: ((data: string | ArrayBuffer) => void) | null) => void;
  /** Exposed so the parent (modkey row, etc.) can drive copy/paste. */
  registerActions?: (actions: TerminalActions | null) => void;
  /** Optional parent hook to reroute local keyboard/paste input before it hits this PTY. */
  interceptInput?: (data: string | ArrayBuffer) => boolean;
  /** Optional callback for user-facing notifications (copy success/failure). */
  onNotify?: (message: string, kind?: "info" | "error") => void;
  /** Asked to open the workspace find bar (Ctrl/Cmd+Shift+F inside this pane). */
  onRequestFind?: () => void;
  /** Reports search match position/count so the find bar can show "i of n". */
  onSearchResults?: (info: ISearchResultChangeEvent) => void;
  /** The PTY program set its window title (OSC 0/2) — drives the tab label. */
  onTitle?: (title: string) => void;
  /** The PTY rang the bell (BEL) — drives the tab's activity dot. */
  onBell?: () => void;
}

// Upper bound on input buffered while the WS is reconnecting. Generous enough
// for anything typed or pasted by hand; anything bigger belongs in a file.
const MAX_PENDING_INPUT_BYTES = 4 * MAX_TERMINAL_INPUT_BYTES;

function configureTerminalTextarea(textarea: HTMLTextAreaElement | undefined) {
  if (!textarea) return;
  // Touch devices only (desktop keeps xterm's defaults). Autocorrect rewrites
  // a word after it was typed, which a PTY cannot follow — the "corrected"
  // text arrives on top of the original — so every keyboard assist is off.
  // What is left of IME composition is handled by TerminalCompositionGuard.
  if (!(window.matchMedia?.("(pointer: coarse)").matches ?? false)) return;
  textarea.setAttribute("autocorrect", "off");
  textarea.setAttribute("autocapitalize", "off");
  textarea.setAttribute("autocomplete", "off");
  textarea.setAttribute("inputmode", "text");
  textarea.setAttribute("enterkeyhint", "enter");
  textarea.spellcheck = false;
  textarea.setAttribute("spellcheck", "false");
}

/**
 * One xterm.js Terminal attached to a single WS session.
 *
 * Reattach is cheap because the server replays the scrollback snapshot, but
 * remounting still creates a new WebSocket and replay. Sessions deliberately
 * retains terminal panes across route changes; other tool kinds unmount.
 */
const TerminalView: Component<Props> = (props) => {
  const [openedFor, setOpenedFor] = createSignal<string | null>(null);
  let hostRef: HTMLDivElement | undefined;
  let term: XTerm | null = null;
  let ws: RuntimeSocket | null = null;
  let fit: FitAddon | null = null;
  let search: SearchAddon | null = null;
  let serializeAddon: SerializeAddon | null = null;
  let resizeObserver: ResizeObserver | null = null;
  // The PTY's size versus this pane's, and whether this pane may set it
  // (WI-1089): every viewer draws at the PTY's size, and only the one the
  // person is using asks for its own.
  const size = new TerminalSizeTracker();
  const [foreignSize, setForeignSize] = createSignal<TermSize | null>(null);
  let resizeSendTimer: ReturnType<typeof setTimeout> | null = null;
  let foreignSizeTimer: ReturnType<typeof setTimeout> | null = null;
  // A `resize` frame that arrived while a snapshot was still parsing, and the
  // live output after it, in arrival order: that output is painted for the new
  // size, so it waits until the snapshot has drained and the size is applied.
  let heldForResize: (Uint8Array | TermSize)[] | null = null;
  let inSnapshot = true;
  let outputPosition: number | undefined;
  let snapshotEndPosition: number | undefined;
  let cacheChunks: Uint8Array[] = [];
  let cacheBytes = 0;
  // A parked pane's cache entry, loaded but not yet restored. Kept in memory on
  // reload and restored lazily on first activation (F3), so retained tabs do not
  // time-slice the shared replay parser with the active pane.
  let deferredCache: TerminalCacheEntry | null = null;
  let cacheTimer: ReturnType<typeof setTimeout> | null = null;
  let cacheIdle: IdleHandle | null = null;
  // The outputPosition at the last scheduled persist, so an unchanged ring is
  // not re-copied and re-written to IndexedDB.
  let lastPersistedPosition: number | undefined;
  // The cursor of a write posted but not yet acknowledged.
  let persistingPosition: number | undefined;
  // The stream restarted (wake, server restart): offsets begin again at 0, so
  // saves carry this stream's id until one is acknowledged, and replace a
  // record left by any other stream rather than lose to it.
  let replaceStoredCache: string | undefined;
  // The stream this pane's records belong to: adopted from a restored record
  // or minted on restart. Every save is stamped with it, so a writer that
  // never saw this stream cannot overwrite its record (#1246).
  let cacheStreamId: string | undefined;
  // Bumped on every restart. A write acknowledged under an older epoch belongs
  // to the old stream and must not move this stream's cursors.
  let cacheStreamEpoch = 0;
  // A resume replay of dormant bytes is still being parsed, so the xterm
  // screen lags the cursor.
  let pendingResumeReplay: ReplayHandle | null = null;
  // Set on dormancy entry so the next persist runs without the 5 s wait.
  let persistOnDormancy = false;
  let replay: ReplayHandle | null = null;
  const [readyToConnect, setReadyToConnect] = createSignal(false);
  let reconnectTimer: ReturnType<typeof setTimeout> | null = null;
  let countdownTimer: ReturnType<typeof setInterval> | null = null;
  let reconnectAt = 0;
  let fitFrame: number | null = null;
  // Live WebSocket frames, flushed once per animation frame (WI-2694).
  // Replay and dormancy catch-up do not use this: they stay on the replay
  // queue so a flush cannot overtake a snapshot still parsing.
  let liveWrites: TerminalWriteCoalescer | null = null;
  let disposeWebgl: (() => void) | null = null;
  // WI-4950: counters summarised through diag.ts every 30 s while mounted.
  let perf: TerminalPerf | null = null;
  let trace: TraceBuffer | null = null;
  const [traceOn, setTraceOn] = createSignal(false);
  // Replay, snapshot and dormancy writes go through here so the written and
  // parsed counters cover every byte xterm is given, not only live frames.
  const writeCounted = (d: Uint8Array | string, cb?: () => void): void => {
    const bytes = typeof d === "string" ? d.length : d.byteLength;
    perf?.written(bytes);
    term?.write(d, () => {
      perf?.parsed(bytes);
      cb?.();
    });
  };
  const [diagOpen, setDiagOpen] = createSignal(false);
  const [diagNote, setDiagNote] = createSignal("");
  const [diagState, setDiagState] = createSignal<"idle" | "sending" | "sent" | "failed">("idle");
  let webglCounted = false;
  const uncountWebgl = () => {
    if (!webglCounted) return;
    webglCounted = false;
    noteWebglDisposed();
  };
  let pageHideCleanup: (() => void) | null = null;
  const reconnect = new ReconnectTracker();
  const watchdog = new SocketWatchdog();
  let watchdogTimer: ReturnType<typeof setInterval> | null = null;
  let hiddenTimer: ReturnType<typeof setTimeout> | null = null;
  const [hiddenParked, setHiddenParked] = createSignal(false);
  let socketParked = false;
  // Dormant (WI-128): the pane is hidden but keeps its socket. Frames are
  // appended to the ring and counted here, and not written to xterm, so resume
  // replays only this delta (or a bounded tail when it outgrows the budget).
  let socketDormant = false;
  let dormantBytes = 0;
  let dormantSlotHeld = false;
  let pingId = 0;
  let destroyed = false;
  let sessionGone = false;
  /**
   * The engine said the session is hibernated: the snapshot was its kept
   * screen and the socket closes. Reconnecting would replay the same screen
   * forever, so the pane waits for the session to be woken instead.
   */
  let hibernated = false;
  /** What the hibernated overlay shows: `asleep` offers the wake button. */
  const [hibernatedView, setHibernatedView] = createSignal<
    null | { state: "asleep" } | { state: "waking" } | { state: "failed"; message: string }
  >(null);

  async function wakeFromPane() {
    setHibernatedView({ state: "waking" });
    try {
      await wakeSession(props.sessionId);
      // The store hears `session-woken`, the activity leaves `hibernated`,
      // and the effect below attaches again.
    } catch (error) {
      setHibernatedView({ state: "failed", message: (error as Error).message });
    }
  }
  // Render-then-park gate (WI-170). A pane parked before its first attach still
  // runs one attach+snapshot so its scrollback is rendered, then parks — set on
  // the first snapshot-done (or short-circuited for a deferred-cache pane, which
  // restores lazily on activation). connect()'s park guard and parkSocket() both
  // consult it, so a parked-on-mount pane is never left blank.
  let initialAttachDone = false;
  let wakeCleanup: (() => void) | null = null;
  let viewportHandler: (() => void) | null = null;
  let fontSizeHandler: ((event: Event) => void) | null = null;
  let themeHandler: (() => void) | null = null;
  let terminalDomCleanup: (() => void) | null = null;
  let pendingInput: Uint8Array<ArrayBuffer>[] = [];
  let pendingInputBytes = 0;
  let pasteTextareaRef: HTMLTextAreaElement | undefined;
  // Soft-keyboard IME guard; reset on re-attach so a lost compositionend
  // can't outlive the socket (WI-2707).
  let composition: CompositionInput | null = null;
  const [showPasteModal, setShowPasteModal] = createSignal(false);
  const [statusText, setStatusText] = createSignal<string | null>("Connecting...");
  // The interactive reconnect overlay. Non-null only while we are between a
  // dropped socket and the next successful attach.
  const [reconnectView, setReconnectView] = createSignal<
    { attempt: number; nextInSec: number; gaveUp?: boolean } | null
  >(null);
  // True while the document is hidden and for RETURN_QUIET_MS after it comes
  // back. A socket the phone killed in the background is reconnected on
  // return; flashing the outage overlay or writing [disconnected] for it only
  // told the reader about a drop they never saw.
  const [outageQuiet, setOutageQuiet] = createSignal(document.visibilityState === "hidden");
  let quietTimer: ReturnType<typeof setTimeout> | null = null;
  /**
   * The socket closed while the pane was hidden or dormant. Nothing retries
   * in the background; the next visible transition attaches again.
   */
  let socketDead = false;
  /** A 4401 was already re-checked in this outage: a second one stops. */
  let authRechecked = false;
  const [queuedBytes, setQueuedBytes] = createSignal(0);
  // Touch copy chip: on a coarse pointer there is no right-click and iOS
  // Safari fires no contextmenu on a long-press, so a live selection surfaces a
  // floating Copy chip instead. `runCopyChip` is wired to the real clipboard
  // path once xterm is mounted.
  const isCoarsePointer =
    window.matchMedia?.("(pointer: coarse)").matches ?? false;
  const [showCopyChip, setShowCopyChip] = createSignal(false);
  // A long-press over blank cells offers Paste; it never pastes by itself.
  const [showPasteChip, setShowPasteChip] = createSignal(false);
  // Jump-to-bottom affordance: a long-running session that scrolled far up its
  // scrollback (or has a program still writing while the reader is up there) is
  // hard to catch up to by dragging, especially on a phone. The chip appears
  // only while the viewport is behind the newest line and snaps back to the
  // live tail. `atBottom` is recomputed from xterm's own buffer position.
  const [showJumpToBottom, setShowJumpToBottom] = createSignal(false);
  const refreshJumpToBottom = () => {
    if (!term) return;
    setShowJumpToBottom(isBehindLiveTail(term.buffer.active));
  };
  /** Upload the trace with a note. Silent about failure beyond the chip label. */
  const sendDiagnostics = async () => {
    if (!trace || diagState() === "sending") return;
    setDiagState("sending");
    try {
      const facts = (perf?.summarise() ?? {}) as Record<string, unknown>;
      await api.clientDiag(trace.upload(diagNote(), facts));
      setDiagState("sent");
      setDiagOpen(false);
      setDiagNote("");
    } catch {
      setDiagState("failed");
    }
  };

  const jumpToBottom = () => {
    term?.scrollToBottom();
    setShowJumpToBottom(false);
    term?.focus();
  };
  let runCopyChip: () => void = () => {};
  // The range a touch long-press selected. xterm collapses a touch selection
  // when the finger lifts, which also hides the Copy chip; remembering the
  // range lets the selection-change handler put it back until the next gesture
  // or an explicit copy clears it.
  let stickyTouchSelection: {
    column: number;
    row: number;
    length: number;
    text: string;
  } | null = null;
  let restoringStickyTouchSelection = false;
  let runPasteChip: () => void = () => {};
  let pasteResolve: ((v: string | null) => void) | null = null;

  const isParked = () =>
    Boolean(props.parked) || Boolean(props.preview) || hiddenParked();

  // Foreground-replay gate for background pre-warm. While a live
  // (non-parked) pane is loading its cache / running its first cold attach up
  // to snapshot-done, background warm-up pauses so the pane the reader is
  // actually looking at is never delayed behind it. The token is idempotent, so
  // extra enter/exit calls (reconnects, resumes) cannot leak or double-count.
  let foregroundReplayEnd: (() => void) | null = null;
  const enterForegroundReplay = () => {
    if (foregroundReplayEnd || isParked()) return;
    foregroundReplayEnd = beginForegroundReplay();
  };
  const exitForegroundReplay = () => {
    foregroundReplayEnd?.();
    foregroundReplayEnd = null;
  };

  const syncQueuedBytes = () => setQueuedBytes(pendingInputBytes);

  const clearCountdown = () => {
    if (countdownTimer !== null) {
      clearInterval(countdownTimer);
      countdownTimer = null;
    }
  };

  const promptPaste = (): Promise<string | null> =>
    new Promise((resolve) => {
      pasteResolve = resolve;
      setShowPasteModal(true);
    });

  // Closing the paste modal leaves focus on the (now-gone) dialog; hand it back
  // to the PTY so the next keystroke lands in the terminal, not nowhere. Queued
  // so it runs after Dialog's own focus-restore teardown.
  const refocusTerminal = () => queueMicrotask(() => term?.focus());

  const confirmPasteModal = () => {
    const text = pasteTextareaRef?.value ?? "";
    const resolve = pasteResolve;
    pasteResolve = null;
    setShowPasteModal(false);
    resolve?.(text || null);
    refocusTerminal();
  };

  const cancelPasteModal = () => {
    const resolve = pasteResolve;
    pasteResolve = null;
    setShowPasteModal(false);
    resolve?.(null);
    refocusTerminal();
  };

  const replyGuard = createReplayReplyGuard();

  const sendToPty = (data: string | ArrayBuffer) => {
    if (terminalInputTooLarge(data)) {
      props.onNotify?.(
        `Paste not sent: terminal input is limited to ${formatTerminalInputLimit()}. Use a file upload or split it into smaller chunks.`,
        "error",
      );
      return;
    }
    const bytes: Uint8Array<ArrayBuffer> =
      typeof data === "string"
        ? new TextEncoder().encode(data)
        : new Uint8Array(data);
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(bytes);
      return;
    }
    // Reconnects are routine (mobile background/foreground, redeploys), so
    // input typed or pasted in that window must not vanish — queue it and
    // flush when the socket reopens.
    if (destroyed || sessionGone) return;
    if (pendingInputBytes + bytes.byteLength > MAX_PENDING_INPUT_BYTES) {
      props.onNotify?.("Terminal disconnected — input dropped", "error");
      return;
    }
    pendingInput.push(bytes);
    pendingInputBytes += bytes.byteLength;
    syncQueuedBytes();
  };

  const flushPendingInput = () => {
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    for (const chunk of pendingInput) ws.send(chunk);
    pendingInput = [];
    pendingInputBytes = 0;
    syncQueuedBytes();
  };

  const dropPendingInput = () => {
    if (pendingInputBytes > 0) {
      props.onNotify?.("Terminal reconnect failed — pending input dropped", "error");
    }
    pendingInput = [];
    pendingInputBytes = 0;
    syncQueuedBytes();
  };

  const appendToCache = (data: Uint8Array) => {
    if (data.byteLength === 0) return;
    cacheChunks.push(data.slice());
    cacheBytes += data.byteLength;
    while (cacheBytes > MAX_TERMINAL_CACHE_BYTES && cacheChunks.length > 0) {
      const first = cacheChunks[0];
      if (!first) break;
      const overflow = cacheBytes - MAX_TERMINAL_CACHE_BYTES;
      if (first.byteLength <= overflow) {
        cacheChunks.shift();
        cacheBytes -= first.byteLength;
      } else {
        cacheChunks[0] = first.slice(overflow);
        cacheBytes -= overflow;
      }
    }
  };

  const cachedBytes = (): Uint8Array => {
    const combined = new Uint8Array(cacheBytes);
    let offset = 0;
    for (const chunk of cacheChunks) {
      combined.set(chunk, offset);
      offset += chunk.byteLength;
    }
    cacheChunks = combined.byteLength > 0 ? [combined] : [];
    return combined;
  };

  // Serialize the live terminal's screen + a capped scrollback, so a reload
  // restores it in one write instead of re-parsing raw bytes (F5). Returns null
  // when serialization is unavailable or throws, so persistCache can fall back
  // to the raw ring.
  const trySerialize = (): string | null => {
    // Pending live frames are already counted in outputPosition. Flush them
    // first so the serialized screen matches that cursor.
    liveWrites?.flush();
    if (!serializeAddon) return null;
    try {
      return serializeAddon.serialize({ scrollback: SERIALIZE_MAX_SCROLLBACK });
    } catch {
      return null;
    }
  };

  const persistCache = (direct = false) => {
    // Compare against an in-flight write too, so the same cursor is not
    // posted twice while the first is still unacknowledged.
    // The pagehide flush ignores it: the page may die before that write lands.
    const floor = direct ? lastPersistedPosition : persistingPosition ?? lastPersistedPosition;
    if (!cacheNeedsPersist(outputPosition, floor)) return;
    const position = outputPosition;
    persistingPosition = position;
    persistOnDormancy = false;
    // While the xterm screen lags the cursor, store the raw ring, which holds
    // every byte up to `position`: a dormant pane parses nothing it receives,
    // and a snapshot or resume replay is still being parsed. A serialized
    // screen paired with that cursor would drop the unparsed output.
    const screenLags = (socketDormant && dormantBytes > 0) || inSnapshot || pendingResumeReplay !== null;
    const serialized = screenLags ? null : trySerialize();
    const payload = serialized !== null ? { serialized } : { data: cachedBytes() };
    const stream = replaceStoredCache;
    const epoch = cacheStreamEpoch;
    // Serialize needs the live xterm, so it stays on this thread. The IndexedDB
    // put (up to 4 MiB) runs in a worker. The offset counts as persisted only
    // once the write is acknowledged.
    void postTerminalCacheWrite(
      props.sessionId, position, payload, undefined, direct, stream,
      stream === undefined ? cacheStreamId : undefined,
    ).then((result) => {
      // The stream restarted while this write was in flight: its cursor is an
      // offset of the old stream, so it says nothing about the new one.
      if (epoch !== cacheStreamEpoch) {
        if (!destroyed && cacheNeedsPersist(outputPosition, lastPersistedPosition)) scheduleCachePersist();
        return;
      }
      if (persistingPosition === position) persistingPosition = undefined;
      // `stale` means the store already holds this stream at a later cursor,
      // whether or not this write carried a stream id.
      const saved = result === "written" || result === "stale";
      if (result === "stale") {
        console.debug("[vogt] terminal cache kept a newer record", { sessionId: props.sessionId, position });
      }
      if (saved) {
        if (stream !== undefined && replaceStoredCache === stream) replaceStoredCache = undefined;
        if (lastPersistedPosition === undefined || position > lastPersistedPosition) {
          lastPersistedPosition = position;
        }
      }
      // Output that arrived while this write was in flight still needs one.
      if (!destroyed && cacheNeedsPersist(outputPosition, lastPersistedPosition)) {
        scheduleCachePersist();
      }
    });
  };

  // The session's output stream restarted at 0: forget the persisted cursor
  // and make the next save replace the stored record.
  const restartCacheStream = () => {
    lastPersistedPosition = undefined;
    persistingPosition = undefined;
    cacheStreamEpoch += 1;
    replaceStoredCache = newCacheStreamId();
    cacheStreamId = replaceStoredCache;
  };

  // Page closing or backgrounded: drop the pending timer/idle slot and write
  // now, on this thread, so the pending scrollback is not lost.
  const flushCacheNow = () => {
    if (cacheTimer !== null) { clearTimeout(cacheTimer); cacheTimer = null; }
    cacheIdle?.cancel();
    cacheIdle = null;
    persistCache(true);
  };

  const flushCacheSoon = () => {
    if (cacheIdle) return;
    cacheIdle = scheduleOnIdle(() => {
      cacheIdle = null;
      persistCache();
    }, window, CACHE_PERSIST_IDLE_TIMEOUT_MS);
  };

  const scheduleCachePersist = () => {
    if (!shouldScheduleCachePersist({
      outputPosition,
      lastPersistedPosition: persistingPosition ?? lastPersistedPosition,
      alreadyScheduled: cacheTimer !== null || cacheIdle !== null,
    })) return;
    // Panes wait the 5 s cadence, then idle. A pane that just went dormant
    // persists on the next idle slice.
    const delay = persistOnDormancy ? 0 : CACHE_PERSIST_INTERVAL_MS;
    cacheTimer = setTimeout(() => {
      cacheTimer = null;
      flushCacheSoon();
    }, delay);
  };

  const dispatchInput = (data: string | ArrayBuffer) => {
    // WI-991: replies xterm generates for queries found in replayed bytes
    // must not reach the program as typed input.
    if (replyGuard.shouldDrop(data)) return;
    perf?.key();
    // Sticky Ctrl/Alt from the phone modkey row lands here for soft-keyboard
    // characters: `Ctrl` armed + `r` typed → `^R`.
    const next = applyStickyMods(data);
    if (props.interceptInput?.(next)) return;
    // Typing here is using this pane: it takes the PTY's size.
    claimSize();
    sendToPty(next);
  };

  const clearResizeSendTimer = () => {
    if (resizeSendTimer !== null) {
      clearTimeout(resizeSendTimer);
      resizeSendTimer = null;
    }
  };

  const clearForeignSizeTimer = () => {
    if (foreignSizeTimer !== null) {
      clearTimeout(foreignSizeTimer);
      foreignSizeTimer = null;
    }
  };

  /**
   * Update the "Fit to this screen" chip. Clearing is immediate; showing is
   * debounced so transient mismatches during a mobile keyboard animation or
   * in-flight resize never flash the chip or toggle foreign-size overflow
   * (WI-5066).
   */
  const syncForeignSize = () => {
    const next = size.foreign();
    if (next === null) {
      clearForeignSizeTimer();
      setForeignSize(null);
      return;
    }
    if (foreignSize() !== null) {
      clearForeignSizeTimer();
      setForeignSize(next);
      return;
    }
    if (foreignSizeTimer === null) {
      foreignSizeTimer = setTimeout(() => {
        foreignSizeTimer = null;
        setForeignSize(size.foreign());
      }, FOREIGN_SIZE_DEBOUNCE_MS);
    }
  };

  /** Ask the PTY for this pane's fitted size, when this pane owns the size. */
  const sendResize = () => {
    clearResizeSendTimer();
    if (!term || !ws || ws.readyState !== WebSocket.OPEN) return;
    // A pane nobody can see — parked, or in a hidden tab — never resizes the
    // PTY out from under the viewer someone is using.
    if (isParked() || document.visibilityState === "hidden") return;
    const want = size.request();
    if (!want) return;
    ws.send(JSON.stringify({ type: "resize", cols: want.cols, rows: want.rows }));
    perf?.mark("resize", want.cols, want.rows);
  };

  /** Debounced resize send for rapid viewport/soft-keyboard animations (WI-5066). */
  const scheduleSendResize = () => {
    clearResizeSendTimer();
    resizeSendTimer = setTimeout(() => {
      resizeSendTimer = null;
      sendResize();
    }, RESIZE_SEND_DEBOUNCE_MS);
  };

  /** Draw at the PTY's size (or the fitted one, before the engine names it). */
  const applyTargetSize = () => {
    syncForeignSize();
    const target = size.target();
    if (!term || !target) return;
    if (term.cols === target.cols && term.rows === target.rows) return;
    // Flush first so bytes painted for the old size are parsed before the
    // resize changes the grid they land on.
    liveWrites?.flush();
    try {
      term.resize(target.cols, target.rows);
    } catch {
      /* xterm can throw while its DOM is detaching or hidden */
    }
  };

  /** The engine announced the PTY's size: draw at it from here on. */
  const applyAnnouncedSize = (next: TermSize, fromSnapshot: boolean) => {
    if (!(next.cols > 0 && next.rows > 0)) return;
    size.announce(next, fromSnapshot);
    applyTargetSize();
  };

  /** The person acted in this pane: it takes the PTY's size. */
  const claimSize = () => {
    if (size.owner) return;
    size.claim();
    clearForeignSizeTimer();
    setForeignSize(null);
    sendResize();
  };

  const checkWatchdog = (forceProbe = false) => {
    if (isParked() || !ws || ws.readyState !== WebSocket.OPEN) return;
    const result = watchdog.check(Date.now(), forceProbe);
    if (result === "probe") {
      const id = ++pingId;
      watchdog.notePingSent(id, Date.now());
      ws.send(JSON.stringify({ type: "ping", id }));
    } else if (result === "recycle") {
      console.debug("[vogt] terminal socket recovery", {
        sessionId: props.sessionId,
        reason: "silent-or-behind",
      });
      watchdog.reset();
      ws.close();
      scheduleReconnect(100);
    }
  };

  const startWatchdog = () => {
    if (watchdogTimer === null) {
      watchdogTimer = setInterval(() => checkWatchdog(), 1_000);
    }
  };

  const stopWatchdog = () => {
    if (watchdogTimer !== null) {
      clearInterval(watchdogTimer);
      watchdogTimer = null;
    }
  };

  let refreshedCols = -1;
  let refreshedRows = -1;
  const fitAndResize = () => {
    if (
      !term ||
      !fit ||
      !hostRef ||
      hostRef.clientWidth <= 0 ||
      hostRef.clientHeight <= 0
    ) {
      return;
    }
    try {
      const proposed = fit.proposeDimensions();
      if (
        proposed &&
        Number.isFinite(proposed.cols) &&
        Number.isFinite(proposed.rows) &&
        proposed.cols > 0 &&
        proposed.rows > 0
      ) {
        // A pane resized while the person is typing in it (window, split,
        // soft keyboard) is a pane in use: it takes the size. Layout settling
        // around an unfocused pane, or a refit at the same size, takes nothing.
        const firstFit = size.fitted === null;
        const resized = size.fit({ cols: proposed.cols, rows: proposed.rows });
        if (
          claimsOnFit({
            resized,
            firstFit,
            focused: Boolean(term.textarea) && document.activeElement === term.textarea,
            parked: isParked(),
          })
        ) {
          size.claim();
        }
      }
      applyTargetSize();
      scheduleSendResize();
      // Repaint after a fit that changed the grid. A pane opened or resumed
      // while its host had no size buffers writes without painting; the fit
      // restores a valid cell size and the refresh flushes the buffered rows,
      // so an inactive split pane no longer looks frozen until it is clicked.
      // A refit at the same size (keyboard scroll, layout settle) repaints
      // nothing: a full refresh per viewport event is a long task on a phone
      // (WI-2706).
      if (term.cols !== refreshedCols || term.rows !== refreshedRows) {
        refreshedCols = term.cols;
        refreshedRows = term.rows;
        term.refresh(0, Math.max(0, term.rows - 1));
      }
    } catch {
      /* xterm can throw while its DOM is detaching or hidden */
    }
  };

  const scheduleFit = () => {
    if (fitFrame !== null) return;
    fitFrame = requestAnimationFrame(() => {
      fitFrame = null;
      fitAndResize();
    });
  };

  const applyFontSize = (fontSize: number) => {
    if (!term) return;
    term.options.fontSize = clampTerminalFontSize(fontSize);
    scheduleFit();
  };

  const estimateCellHeight = () => {
    if (!term) return DEFAULT_TERMINAL_FONT_SIZE * 1.2;
    const lineHeight =
      typeof term.options.lineHeight === "number" ? term.options.lineHeight : 1;
    return Math.max(
      8,
      (term.options.fontSize ?? DEFAULT_TERMINAL_FONT_SIZE) * lineHeight,
    );
  };

  // Select the word under a touch point and remember it as the sticky range.
  // Returns false over blank cells, where there is nothing to select.
  const selectWordAt = (x: number, y: number): boolean => {
    if (!term) return false;
    const container = term.element;
    const screen = container?.querySelector(".xterm-screen");
    const rows = container?.querySelector(".xterm-rows");
    // With the WebGL/canvas renderer there is no rows layer and the screen
    // layer's computed height is 0 (the site zeroes it); the canvas is sized
    // to the whole grid, so it is the exact cell height source.
    const canvas = container?.querySelector("canvas");
    const outer = container?.getBoundingClientRect();
    const inner = screen?.getBoundingClientRect();
    const gridRows = rows?.getBoundingClientRect();
    const gridCanvas = canvas?.getBoundingClientRect();
    if (!outer) return false;
    const cell = terminalCellAt(
      {
        container: outer,
        screen: inner,
        rows: gridRows && gridRows.height > 0 ? gridRows : gridCanvas,
      },
      term.cols,
      term.rows,
      x,
      y,
    );
    if (!cell) return false;
    const bufferRow = term.buffer.active.viewportY + cell.row;
    const line = term.buffer.active.getLine(bufferRow)?.translateToString(false) ?? "";
    const word = terminalWordAt(line, cell.column);
    if (!word) return false;
    term.select(word[0], bufferRow, word[1] - word[0]);
    stickyTouchSelection = {
      column: word[0],
      row: bufferRow,
      length: word[1] - word[0],
      text: line.slice(word[0], word[1]),
    };
    return true;
  };

  const installTouchGestures = () => {
    if (!hostRef) return () => {};

    // Own vertical touch on every platform. Suppress xterm's synthetic gesture
    // changes (including release inertia) before they reach its scrollbar;
    // raw touches still bubble to the session pager and taps still reach xterm.
    const suppressXtermScroll = (event: Event) => event.stopImmediatePropagation();
    hostRef.addEventListener("-xterm-gesturechange", suppressXtermScroll, true);
    let gesture: TerminalTouchGesture | null = null;
    let longPressTimer: number | null = null;
    let longPressSelected = false;
    const cancelLongPress = () => {
      if (longPressTimer !== null) window.clearTimeout(longPressTimer);
      longPressTimer = null;
    };
    const clearLongPressSelection = () => {
      longPressSelected = false;
      stickyTouchSelection = null;
      if (term?.hasSelection()) term.clearSelection();
      setShowCopyChip(false);
    };

    let flingFrame: number | null = null;
    const stopFling = () => {
      if (flingFrame !== null) cancelAnimationFrame(flingFrame);
      flingFrame = null;
    };
    const runFling = (start: TerminalFling) => {
      stopFling();
      let fling: TerminalFling | null = start;
      let last = performance.now();
      const tick = (now: number) => {
        flingFrame = null;
        if (!term || !fling || term.buffer.active.type !== "normal") return;
        const step = stepTerminalFling(fling, Math.max(0, now - last), estimateCellHeight());
        last = now;
        fling = step.fling;
        if (step.lines !== 0) term.scrollLines(step.lines);
        if (fling) flingFrame = requestAnimationFrame(tick);
      };
      flingFrame = requestAnimationFrame(tick);
    };

    const onTouchStart = (event: TouchEvent) => {
      cancelLongPress();
      longPressSelected = false;
      stickyTouchSelection = null;
      setShowCopyChip(false);
      stopFling();
      setShowPasteChip(false);
      const touch = event.touches.length === 1 ? event.touches[0] : undefined;
      gesture = touch ? beginTerminalTouch(touch.clientX, touch.clientY) : null;
      // xterm.js does not synthesise a selection for touch. Without this a
      // long-press on a phone sends nothing (no mouse report, no selection),
      // so Codex and Vogt's Copy chip both see an empty terminal. Select the
      // word under the finger once the press has stayed still past the intent
      // threshold; a swipe that starts afterwards clears it and scrolls.
      if (touch && isCoarsePointer) {
        const x = touch.clientX;
        const y = touch.clientY;
        longPressTimer = window.setTimeout(() => {
          longPressTimer = null;
          if (!term || !gesture || gesture.axis !== "pending") return;
          const ok = selectWordAt(x, y);
          if (ok) {
            longPressSelected = true;
            setShowCopyChip(true);
          }
        }, TERMINAL_LONG_PRESS_MS);
      }
    };

    const onTouchMove = (event: TouchEvent) => {
      if (!term || !gesture) return;
      if (event.touches.length !== 1) {
        gesture = null;
        return;
      }
      const touch = event.touches[0];
      if (!touch) return;

      const move = moveTerminalTouch(
        gesture,
        touch.clientX,
        touch.clientY,
        estimateCellHeight(),
        term.buffer.active.type === "alternate" ? "alternate" : "normal",
        term.modes.mouseTrackingMode !== "none",
        event.timeStamp || performance.now(),
      );
      // The swipe claimed its axis: it is a scroll, not a press, so it drops
      // any held word.
      if (move.gesture.axis !== "pending") {
        cancelLongPress();
        if (longPressSelected) clearLongPressSelection();
      }
      gesture = move.gesture;
      if (move.claim && event.cancelable) event.preventDefault();
      if (move.scrollLines !== 0) term.scrollLines(move.scrollLines);
      if (move.wheelLines !== 0) {
        // Dispatched at the screen so it bubbles through xterm's own wheel
        // listener on `.xterm`, which reports it to a mouse-tracking TUI or,
        // in alternate-scroll mode, sends the arrow keys — exactly what a
        // wheel over that TUI does on a desktop.
        const target = term.element?.querySelector(".xterm-screen") ?? term.element ?? hostRef;
        target?.dispatchEvent(
          new WheelEvent("wheel", {
            deltaY: move.wheelLines,
            deltaMode: WheelEvent.DOM_DELTA_LINE,
            clientX: touch.clientX,
            clientY: touch.clientY,
            bubbles: true,
            cancelable: true,
          }),
        );
      }
    };

    const onTouchEnd = (event: TouchEvent) => {
      cancelLongPress();
      if (term && gesture && event.touches.length === 0) {
        const fling = startTerminalFling(
          gesture,
          event.timeStamp || performance.now(),
          estimateCellHeight(),
          term.buffer.active.type === "alternate" ? "alternate" : "normal",
          term.modes.mouseTrackingMode !== "none",
        );
        if (fling) runFling(fling);
      }
      const touch = event.touches.length === 1 ? event.touches[0] : undefined;
      gesture = touch ? beginTerminalTouch(touch.clientX, touch.clientY) : null;
      longPressSelected = false;
    };

    const onTouchCancel = () => {
      cancelLongPress();
      if (longPressSelected) clearLongPressSelection();
      gesture = null;
    };

    // Only touchmove ever prevents a default; the rest stay passive so the
    // browser need not wait on them (and a long-press can start).
    hostRef.addEventListener("touchstart", onTouchStart, { passive: true });
    hostRef.addEventListener("touchmove", onTouchMove, { passive: false });
    hostRef.addEventListener("touchend", onTouchEnd, { passive: true });
    hostRef.addEventListener("touchcancel", onTouchCancel, { passive: true });

    return () => {
      cancelLongPress();
      stopFling();
      hostRef?.removeEventListener("-xterm-gesturechange", suppressXtermScroll, true);
      hostRef?.removeEventListener("touchstart", onTouchStart);
      hostRef?.removeEventListener("touchmove", onTouchMove);
      hostRef?.removeEventListener("touchend", onTouchEnd);
      hostRef?.removeEventListener("touchcancel", onTouchCancel);
    };
  };

  onMount(() => {
    // Ask Vogt whether this PTY belongs to a work item. One read, at mount,
    // and silence on any failure: the badge is worth having and worth
    // nothing at all if it costs the terminal.
    void workItemLinkFor(props.sessionId)
      .then((ref) => setOpenedFor(ref))
      .catch(() => setOpenedFor(null));

    if (!hostRef) return;
    const cleanupTouchGestures = installTouchGestures();

    // The symbol fallback must be registered before xterm measures and draws.
    installTerminalSymbolFonts();
    term = new XTerm({
      fontFamily: TERMINAL_FONT_FAMILY,
      fontSize: readTerminalFontSize(),
      lineHeight: 1.2,
      cursorBlink: true,
      scrollback: 5000,
      allowProposedApi: true,
      scrollSensitivity: 2,
      smoothScrollDuration: 0,
      theme: getTheme(),
    });
    fit = new FitAddon();
    term.loadAddon(fit);
    term.loadAddon(new WebLinksAddon());
    serializeAddon = new SerializeAddon();
    term.loadAddon(serializeAddon);
    search = new SearchAddon();
    term.loadAddon(search);
    search.onDidChangeResults((info) => props.onSearchResults?.(info));
    perf?.dispose();
    trace = traceEnabled() ? traceFor(props.sessionId) : null;
    setTraceOn(trace !== null);
    perf = createTerminalPerf({ sessionId: props.sessionId, trace });
    noteXtermCreated();
    liveWrites = createTerminalWriteCoalescer((chunk) => {
      perf?.written(chunk.byteLength);
      term?.write(chunk, () => perf?.parsed(chunk.byteLength));
    });
    pageHideCleanup?.();
    pageHideCleanup = installCacheFlushOnPageHide(flushCacheNow, window, document);
    const opened = term;
    void attachWebglRenderer(opened, {
      onFallback: (reason) => {
        disposeWebgl = null;
        uncountWebgl();
        if (reason === "context-loss") perf?.contextLost();
        perf?.setRenderer("dom");
      },
    }).then((dispose) => {
      if (!dispose) return;
      if (destroyed || term !== opened) {
        dispose();
        return;
      }
      webglCounted = true;
      noteWebglCreated();
      perf?.setRenderer("webgl");
      disposeWebgl = () => {
        dispose();
        uncountWebgl();
      };
      // The renderer attaches after the first fit: refit and repaint so its
      // canvas matches the host instead of the pre-fit 80×24 box.
      scheduleFit();
      opened.refresh(0, Math.max(0, opened.rows - 1));
    });
    // A PTY program's window title (OSC 0/2) names the tab, and its bell (BEL)
    // lights the tab's activity dot — neither reached the tabs before.
    term.onTitleChange((title) => {
      const trimmed = title.trim();
      if (trimmed) props.onTitle?.(trimmed);
    });
    term.onBell(() => props.onBell?.());
    // OSC 52 clipboard writes: a program (Claude Code, tmux, vim's +clipboard)
    // copies by emitting `ESC ]52;c;<base64>`. xterm parses but ignores it
    // unless a handler is registered, so without this the program's copy is
    // silently dropped. Route the decoded text through the same clipboard path
    // as the manual copy shortcuts (`writeClipboardText` owns the non-secure
    // origin execCommand fallback and the Android bridge). Write only — an OSC
    // 52 *read* would let a program read the user's clipboard (see decodeOsc52).
    term.parser.registerOscHandler(52, (data) => {
      const text = decodeOsc52(data);
      if (text !== null) void writeClipboardText(text);
      return true;
    });
    term.open(hostRef);
    configureTerminalTextarea(term.textarea);
    // Focusing the terminal (a click, a tap that raises the keyboard, the
    // window coming back to front) is using it: it takes the PTY's size.
    term.textarea?.addEventListener("focus", () => claimSize());
    fitAndResize();

    // Track whether the viewport is behind the live tail, so the jump-to-bottom
    // chip appears exactly when it is useful. `onScroll` covers the reader
    // dragging up; `onRender` covers new output arriving while they are up there
    // (which grows `baseY` without moving the viewport, so `onScroll` alone
    // would miss it). Both handlers are disposed with the terminal.
    term.onScroll(() => refreshJumpToBottom());
    term.onRender(() => {
      noteComponentUpdate("terminalRender");
      refreshJumpToBottom();
    });

    // Wire input: user keystrokes → PTY stdin.
    // On a soft keyboard, IME composition commits are the one source of
    // typed text (see TerminalCompositionGuard).
    const textarea = term.textarea;
    const input = isCoarsePointer && textarea
      ? wireCompositionInput(textarea, (data) => dispatchInput(data))
      : null;
    composition = input;
    if (input) onCleanup(() => input.dispose());
    term.onData((data) => {
      if (input) input.onData(data);
      else dispatchInput(data);
    });

    // Paste MUST go through term.paste(): it emits the bracketed-paste markers
    // (\x1b[200~...\x1b[201~) only when the foreground program enabled DECSET
    // 2004, and normalizes newlines to \r. Injecting clipboard text straight
    // into the PTY breaks every bracketed-paste-aware program — multi-line
    // pastes execute line-by-line in shells and submit early in TUIs (Claude
    // Code, opencode), and vim mangles indentation. A program that reads stdin
    // while a stale 2004 mode is left enabled (an old token bug)
    // is a terminal-state leak recoverable with `reset`; don't fix it here by
    // stripping bracketing for everyone.

    // Clipboard plumbing. `writeClipboardText` owns the whole browser fallback
    // chain (async Clipboard API → hidden-textarea execCommand) and the native
    // Android bridge, so this only records the last failure reason for the
    // toast — the generic "check clipboard permissions" hid the real cause
    // (non-secure LAN origin, denied permission) from the reporter.
    let lastCopyError: string | null = null;
    const copySelection = async (): Promise<boolean> => {
      const sel = term?.getSelection() ?? "";
      if (!sel) {
        lastCopyError = null;
        return false;
      }
      try {
        await writeClipboardText(sel);
        lastCopyError = null;
        return true;
      } catch (err) {
        lastCopyError = err instanceof Error ? err.message : String(err);
        console.error("Copy failed:", err);
        return false;
      }
    };
    const notifyCopy = (success: boolean) => {
      if (success) {
        props.onNotify?.("Copied to clipboard", "info");
      } else {
        props.onNotify?.(
          lastCopyError ? `Copy failed: ${lastCopyError}` : "Copy failed",
          "error",
        );
      }
    };
    const pasteFromClipboard = async () => {
      let text = "";
      try {
        text = await readClipboardText();
      } catch {
        // Fall back to a textarea modal if the browser/native bridge refused
        // the clipboard read.
        const v = await promptPaste();
        if (v == null) return;
        text = v;
      }
      if (composition) composition.paste(text, (t) => term?.paste(t));
      else if (text) term?.paste(text);
    };

    // Custom key handler for Ctrl+Shift+C/V and Cmd+C/V semantics.
    // Returning false stops xterm from forwarding the keystroke to the PTY —
    // but it does NOT cancel the browser default. Every combo handled here
    // must also preventDefault(), or the browser's own copy/paste fires on
    // top of ours (Ctrl+Shift+V pasted twice before this was added).
    term.attachCustomKeyEventHandler((e) => {
      if (e.type !== "keydown") return true;
      const meta = e.ctrlKey && e.shiftKey;
      const mac = navigator.platform.toLowerCase().includes("mac") && e.metaKey;
      // Ctrl/Cmd+Shift+F opens the workspace find bar. Handled here so it works
      // even when xterm holds keyboard focus.
      if ((e.ctrlKey || e.metaKey) && e.shiftKey && (e.key === "f" || e.key === "F")) {
        e.preventDefault();
        props.onRequestFind?.();
        return false;
      }
      if ((meta || mac) && (e.key === "c" || e.key === "C")) {
        if (term?.hasSelection()) {
          e.preventDefault();
          copySelection().then(notifyCopy);
          return false;
        }
        // No selection: fall through so Ctrl+C still sends SIGINT.
        return true;
      }
      // Plain Ctrl+C: copy when there's a selection (Windows Terminal / VS Code
      // convention), otherwise let it through as SIGINT. Skip on Mac, where
      // Ctrl+C is always SIGINT and Cmd+C (handled above) is copy.
      if (
        e.ctrlKey &&
        !e.shiftKey &&
        !e.altKey &&
        !e.metaKey &&
        (e.key === "c" || e.key === "C") &&
        term?.hasSelection()
      ) {
        e.preventDefault();
        copySelection().then((success) => {
          if (success) {
            props.onNotify?.("Copied to clipboard", "info");
          }
        });
        term.clearSelection();
        return false;
      }
      if ((meta || mac) && (e.key === "v" || e.key === "V")) {
        e.preventDefault();
        void pasteFromClipboard();
        return false;
      }
      if ((meta || mac) && (e.key === "a" || e.key === "A")) {
        e.preventDefault();
        term?.selectAll();
        return false;
      }
      return true;
    });

    // Middle-click paste (matches xterm-on-Linux convention).
    const onAuxClick = (e: MouseEvent) => {
      if (e.button === 1) {
        e.preventDefault();
        void pasteFromClipboard();
      }
    };
    hostRef.addEventListener("auxclick", onAuxClick);

    // Right-click: if there's a selection, copy it; otherwise paste. Bypasses
    // the browser context menu — most users on mobile/desktop just want one
    // of those two actions on a terminal.
    const onContextMenu = (e: MouseEvent) => {
      const action = terminalContextMenuAction(
        e.shiftKey,
        term?.hasSelection() ?? false,
        isCoarsePointer,
      );
      // Shift+right-click is the escape hatch to the browser's own menu — do
      // NOT preventDefault, and run none of the custom copy/paste path.
      if (action === "native") return;
      e.preventDefault();
      if (action === "copy") {
        // Android Chrome fires contextmenu for the same long-press our timer
        // already used to select a word. Copying here would write the
        // clipboard with no explicit tap; the Copy chip is the action.
        if (isCoarsePointer && stickyTouchSelection) return;
        copySelection().then(notifyCopy);
      } else if (action === "select") {
        // A long-press: select the word under the finger, or over blank
        // cells offer Paste as a chip — never paste without that tap.
        if (!selectWordAt(e.clientX, e.clientY)) setShowPasteChip(true);
      } else {
        void pasteFromClipboard();
      }
    };
    hostRef.addEventListener("contextmenu", onContextMenu);
    terminalDomCleanup = () => {
      hostRef?.removeEventListener("auxclick", onAuxClick);
      hostRef?.removeEventListener("contextmenu", onContextMenu);
      terminalDomCleanup = null;
    };

    // Auto-copy on selection-end is nice on desktop but surprising on mobile
    // (long-press to select → release accidentally clobbers the clipboard).
    // We hold this back and rely on the explicit shortcuts / context menu.
    //
    // But a coarse pointer has neither: no right-click, and iOS Safari fires no
    // contextmenu on a long-press. So on touch we surface an explicit Copy chip
    // whenever there is a live selection — a tap copies, it does not auto-fire.
    runPasteChip = () => void pasteFromClipboard();
    runCopyChip = () => {
      stickyTouchSelection = null;
      setShowCopyChip(false);
      void copySelection().then(notifyCopy);
      term?.clearSelection();
    };
    if (isCoarsePointer) {
      term.onSelectionChange(() => {
        const selection = term?.getSelection() ?? "";
        if (selection.length === 0 && stickyTouchSelection && !restoringStickyTouchSelection) {
          const target = stickyTouchSelection;
          if (!term?.buffer.active.getLine(target.row)) {
            stickyTouchSelection = null;
            setShowCopyChip(false);
            return;
          }
          // xterm releases a touch selection when the finger lifts, and that
          // empty selection would take the Copy chip with it. Restore the
          // range once; the next touchstart or an explicit copy clears it.
          restoringStickyTouchSelection = true;
          try {
            term.select(target.column, target.row, target.length);
          } finally {
            restoringStickyTouchSelection = false;
          }
          // Inline output streams into scrollback, so the same absolute row
          // can later hold different text. If the restored range no longer
          // matches, drop it rather than copying the wrong line.
          if (term.getSelection() !== target.text) {
            stickyTouchSelection = null;
            term.clearSelection();
            setShowCopyChip(false);
            return;
          }
          setShowCopyChip(true);
          return;
        }
        setShowCopyChip(selection.length > 0);
      });
    }

    const runSearch = (dir: "next" | "prev", query: string) => {
      if (!search) return;
      if (!query) {
        search.clearDecorations();
        return;
      }
      if (dir === "next") search.findNext(query, { decorations: SEARCH_DECORATIONS });
      else search.findPrevious(query, { decorations: SEARCH_DECORATIONS });
    };

    props.registerActions?.({
      copy: copySelection,
      paste: pasteFromClipboard,
      selectAll: () => term?.selectAll(),
      findNext: (query) => runSearch("next", query),
      findPrevious: (query) => runSearch("prev", query),
      clearSearch: () => search?.clearDecorations(),
    });

    // Resize plumbing
    // Observing delivers an initial callback with the host's current size and
    // fires again on any 0→N transition. Either way `fitAndResize` runs a fit —
    // which restores a valid cell size — and then repaints, so a pane whose
    // renderer paused because it was opened at 0×0 (mounted mid-layout) recovers
    // without a click, live output included.
    resizeObserver = new ResizeObserver(() => {
      scheduleFit();
    });
    resizeObserver.observe(hostRef);

    viewportHandler = () => scheduleFit();
    window.addEventListener("resize", viewportHandler);
    window.addEventListener("orientationchange", viewportHandler);
    window.addEventListener("vogt:viewport-resize", viewportHandler);

    fontSizeHandler = (event: Event) => {
      const fontSize = (event as CustomEvent<{ fontSize?: number }>).detail
        ?.fontSize;
      if (typeof fontSize === "number") applyFontSize(fontSize);
    };
    window.addEventListener(TERMINAL_FONT_SIZE_EVENT, fontSizeHandler);

    themeHandler = () => {
      if (term) term.options.theme = getTheme();
    };
    window.addEventListener(TERMINAL_THEME_EVENT, themeHandler);

    props.registerSend?.(sendToPty);

    // On mobile the OS kills the WebSocket when the app is backgrounded. The
    // shared wake gives every retained pane one debounced return-to-front.
    //
    // The wake does not move the viewport. A reader at the live tail stays
    // there by xterm's own follow; one who scrolled up keeps their place and
    // has the jump-to-bottom chip. Snapping to the tail here threw a phone
    // reader back down on every WebView focus and every event-stream loss —
    // which read as the terminal ignoring swipes.
    wakeCleanup = onWake((wake) => {
      perf?.mark("wake", undefined, undefined, wake.reason);
      scheduleFit();
      // The event stream's reopen says it was down; a pane whose own socket
      // is open has nothing to recover, and reconnecting it here is what
      // made every pane flap during an outage.
      if (wake.reason === "sse-reconnect" && ws?.readyState === WebSocket.OPEN) return;
      if (!readyToConnect()) return;
      if (isParked()) return;
      if (!ws || ws.readyState === WebSocket.CLOSED || ws.readyState === WebSocket.CLOSING) {
        if (reconnectTimer !== null) { clearTimeout(reconnectTimer); reconnectTimer = null; }
        clearCountdown();
        connect();
      } else {
        checkWatchdog(true);
      }
    });

    const visibilityCleanup = onPageVisibility((visible) => {
      if (quietTimer !== null) clearTimeout(quietTimer);
      quietTimer = null;
      if (visible) {
        if (hiddenTimer !== null) clearTimeout(hiddenTimer);
        hiddenTimer = null;
        setHiddenParked(false);
        if (outageQuiet()) {
          quietTimer = setTimeout(() => {
            quietTimer = null;
            setOutageQuiet(false);
          }, RETURN_QUIET_MS);
        }
        // Not left to the debounced wake: that one can be folded, and the
        // reader is looking at a dead pane until it runs.
        reviveDeadSocket();
        return;
      }
      setOutageQuiet(true);
      if (hiddenTimer === null) {
        hiddenTimer = setTimeout(() => {
          hiddenTimer = null;
          setHiddenParked(true);
        }, 30_000);
      }
    });

    void loadTerminalCache(props.sessionId).then((cached) => {
      if (destroyed) return;
      if (cached?.stream !== undefined && cacheStreamId === undefined) cacheStreamId = cached.stream;
      // A live pane's initial load holds the pre-warm gate until snapshot-done.
      enterForegroundReplay();
      if (props.preview) {
        // A swipe preview shows what is cached and attaches nothing; it counts
        // as parked after its initial attach, so clearing `preview` resumes it.
        initialAttachDone = true;
        socketParked = true;
        if (!cached) {
          setReadyToConnect(true);
          return;
        }
        outputPosition = cached.outputPosition;
        lastPersistedPosition = cached.outputPosition;
        restoreCache(cached, () => {
          if (!destroyed) setReadyToConnect(true);
        });
        return;
      }
      if (!cached) {
        setReadyToConnect(true);
        // A parked pane with nothing cached only attaches on load if a slot is
        // left (WI-1413). Slots go to the first parked panes to mount; the rest
        // stay dark until viewed. Attaching every retained tab opened one
        // socket per live session.
        if (isParked() && props.workspaceActive !== true) {
          const slot = acquireInitialAttach(props.sessionId);
          if (slot === null) {
            // Past the budget: no socket until this pane is viewed. Mark the
            // attach done and park so the resume path attaches on activation.
            initialAttachDone = true;
            parkSocket();
            return;
          }
          // The panes that do attach must not all open in the same tick. Opening
          // the pane during the wait must not lose the attach: the timer
          // connects unless the pane has been destroyed, and connect() drops
          // any socket it already opened, so this cannot double-connect.
          if (slot > 0) {
            setTimeout(() => {
              if (destroyed) return;
              connect();
            }, slot * 250);
            return;
          }
        }
        // Render the initial snapshot even when parked-on-mount, then park
        // (WI-170 render-then-park): connect()'s initial-attach guard lets this
        // first attach through regardless of parked, and parkSocket() defers the
        // actual park until snapshot-done. Without this a parked-on-mount pane
        // (e.g. an inactive split) never attaches and renders blank.
        connect();
        return;
      }
      // Adopt the cache's position now so a warm reattach resumes from it even
      // if the visible restore is deferred (or later cancelled by a re-park).
      outputPosition = cached.outputPosition;
      if (shouldDeferCacheReplay(isParked(), true)) {
        // Parked on reload: keep the entry in memory and restore it on the first
        // activation, not into the shared FIFO with the active pane (F3). There
        // is no initial server attach to await, so mark it done (WI-170) — the
        // cache is this pane's rendered content, and parkSocket() should park
        // immediately rather than wait for a snapshot-done that never comes until
        // activation.
        deferredCache = cached;
        initialAttachDone = true;
        setReadyToConnect(true);
        return;
      }
      restoreCache(cached, () => {
        if (destroyed) return;
        setReadyToConnect(true);
        if (!isParked()) connect();
      });
    });

    onCleanup(() => {
      cleanupTouchGestures();
      visibilityCleanup();
    });
  });

  function markSessionGone() {
    if (!sessionGone) {
      sessionGone = true;
      // This pane will never reach snapshot-done; do not hold pre-warm paused.
      exitForegroundReplay();
      dropPendingInput();
      clearCountdown();
      setReconnectView(null);
      setStatusText("Session unavailable");
      liveWrites?.flush();
      term?.write("\r\n\x1b[31m[session not found — server may have restarted]\x1b[0m\r\n");
    }
  }

  function isSessionGone(): boolean {
    return sessionsStore.ready && !sessionsStore.sessions[props.sessionId];
  }

  function scheduleReconnect(overrideDelayMs?: number) {
    if (destroyed || reconnectTimer !== null) return;
    if (isSessionGone()) { markSessionGone(); return; }
    const snap = reconnect.scheduleAttempt();
    if (snap.exhausted) { giveUp(); return; }
    const delay = overrideDelayMs ?? snap.delayMs;
    reconnectAt = Date.now() + delay;
    // The interactive overlay owns this window; hand it the attempt count and a
    // live countdown, and drop the plain status text so the two don't overlap.
    setStatusText(null);
    setReconnectView({ attempt: snap.attempt, nextInSec: Math.max(0, Math.ceil(delay / 1000)) });
    clearCountdown();
    countdownTimer = setInterval(() => {
      const remain = Math.max(0, Math.ceil((reconnectAt - Date.now()) / 1000));
      setReconnectView((cur) => (cur ? { ...cur, nextInSec: remain } : cur));
    }, 250);
    reconnectTimer = setTimeout(() => {
      reconnectTimer = null;
      clearCountdown();
      if (!destroyed && !isParked()) connect();
    }, delay);
  }

  /** Stop retrying on our own; the overlay offers an explicit Retry. */
  function giveUp() {
    if (reconnectTimer !== null) { clearTimeout(reconnectTimer); reconnectTimer = null; }
    clearCountdown();
    setStatusText(null);
    setReconnectView({ attempt: reconnect.attempts, nextInSec: 0, gaveUp: true });
  }

  /**
   * 4401: the engine refused the credential. Look once with the shared
   * re-check; a confirmed refusal goes to the sign-in gate, a kept one gets a
   * single retry. A second refusal in the same outage stops instead of
   * looping attach, refuse, re-check.
   */
  function handleAuthClose() {
    if (authRechecked) { giveUp(); return; }
    authRechecked = true;
    setReconnectView(null);
    setStatusText("Checking sign-in...");
    void recheckAuth().then((outcome) => {
      if (destroyed || ws !== null) return;
      if (outcome === "confirmed") {
        setStatusText("Signed out");
        reportAuthResponse(401, "terminal attach refused", true);
        return;
      }
      scheduleReconnect();
    });
  }

  /** Attach again after a socket that died while hidden or dormant. */
  function reviveDeadSocket() {
    if (!socketDead || destroyed || !readyToConnect() || isParked()) return;
    if (socketParked || hibernated || sessionGone) { socketDead = false; return; }
    socketDead = false;
    if (reconnectTimer !== null) { clearTimeout(reconnectTimer); reconnectTimer = null; }
    clearCountdown();
    if (socketDormant) {
      // Draw what the socket delivered before it died, then attach from the
      // position after it, so the delta is neither lost nor drawn twice.
      resumeDormant();
      const pending = replay;
      if (pending) {
        void pending.done.then(() => {
          if (!destroyed && !isParked() && ws === null) connect();
        });
        return;
      }
    }
    connect();
  }

  function retryNow() {
    if (destroyed) return;
    if (isSessionGone()) { markSessionGone(); return; }
    if (reconnectView()?.gaveUp) {
      reconnect.restartAttempts();
      authRechecked = false;
    }
    if (reconnectTimer !== null) { clearTimeout(reconnectTimer); reconnectTimer = null; }
    clearCountdown();
    connect();
  }

  /** Replay a prepared cache tail into xterm through the shared replay queue. */
  function replayCacheTail(prepared: ReplayTail): ReplayHandle {
    return scheduleReplay(
      props.sessionId,
      [prepared.data],
      (chunk, done) => {
        if (!term) {
          done();
          return;
        }
        replyGuard.write(writeCounted, chunk, done);
      },
      {
        kind: "cache",
        droppedBytes: prepared.droppedBytes,
        droppedLines: prepared.droppedLines,
      },
    );
  }

  /**
   * Restore a cached terminal, then run `onDone`. A serialized entry (F5) is a
   * single `term.write` of the screen + capped scrollback — no raw re-parse. A
   * raw entry (pre-warm, fallback, or a pre-F5 cache) re-parses a ground-state
   * tail through the shared replay queue, exactly as before F5.
   */
  function restoreCache(cached: TerminalCacheEntry, onDone: () => void): void {
    setStatusText("Restoring terminal...");
    if (typeof cached.serialized === "string") {
      // A queued live frame belongs to the screen being replaced.
      liveWrites?.cancel();
      term?.reset();
      cacheChunks = [];
      cacheBytes = 0;
      outputPosition = cached.outputPosition;
      const restored = cached.serialized;
      if (!term) {
        onDone();
        return;
      }
      // One write, no replay queue, but still a replay: record it under the
      // same measure the queued paths do, or a reload that restores F5 state
      // reports no replay at all.
      const startedAt = replayClock();
      // WI-991: the restored bytes can carry query replies too; see replyGuard.
      replyGuard.write(writeCounted, restored, () => {
        recordReplayMeasure("cache", startedAt);
        if (destroyed) return;
        term?.scrollToBottom();
        onDone();
      });
      return;
    }
    if (cached.data) {
      const bytes = new Uint8Array(cached.data);
      const prepared = prepareReplayTail(bytes, cached.outputPosition);
      cacheChunks = [bytes];
      cacheBytes = bytes.byteLength;
      outputPosition = prepared.outputPosition;
      replay = replayCacheTail(prepared);
      void replay.done.then(() => {
        if (destroyed) return;
        outputPosition = prepared.outputPosition;
        term?.scrollToBottom();
        onDone();
      });
      return;
    }
    onDone();
  }

  function connect() {
    // Allow the very first attach even while parked so the snapshot renders
    // (WI-170 render-then-park); block re-attaches once that initial attach is
    // done and the pane is parked, exactly as before.
    if (isParked() && initialAttachDone) return;
    if (isSessionGone()) { markSessionGone(); return; }
    replay?.cancel();
    composition?.reset();
    inSnapshot = true;
    // We are actively attaching now, not waiting to retry — retire the overlay.
    clearCountdown();
    setReconnectView(null);
    setStatusText("Loading terminal...");
    // Never leave a second socket attached to this terminal. Several paths can
    // reach connect() while a socket is still open or connecting (pane resume,
    // wake, watchdog recycle, a delayed close that reschedules). A leftover
    // socket keeps delivering the same PTY output, so its bytes get written on
    // top of the live socket's and every line doubles or triples. Drop
    // any existing socket first; the `socket`-identity guards on the handlers
    // below turn its late events into no-ops.
    if (ws) {
      const stale = ws;
      ws = null;
      try {
        stale.close();
      } catch {
        /* already closing */
      }
    }
    socketDead = false;
    const socket = openAttach(props.sessionId, outputPosition);
    ws = socket;
    socket.addEventListener("open", () => {
      if (ws !== socket) return;
      reconnect.recover();
      authRechecked = false;
      watchdog.reset();
      startWatchdog();
      size.clearPending();
      sendResize();
      flushPendingInput();
      checkWatchdog(true);
    });
    socket.addEventListener("message", (ev) => {
      if (ws !== socket) return;
      if (typeof ev.data === "string") {
        try {
          const ctrl = JSON.parse(ev.data) as
            | {
                type: "snapshot-start";
                scrollback_bytes?: number;
                scrollback_pos?: number;
                reset?: boolean;
                cols?: number;
                rows?: number;
              }
            | { type: "snapshot-done" }
            | { type: "stamp"; at: number }
            | { type: "resize"; cols: number; rows: number }
            | { type: "pong"; id: number; pos: number }
            | { type: "lag"; note?: string }
            | { type: "hibernated" }
            | { type: "input-refused"; reason?: string };
          if (ctrl.type === "stamp") {
            // Engine send time for the next output frame (WI-4950).
            perf?.mark("srv", Number(ctrl.at));
          } else if (ctrl.type === "snapshot-start") {
            perf?.mark("snap-start");
            replay?.cancel();
            // A new snapshot supersedes output held behind a resize; keep only
            // the size it carried.
            const held = heldForResize;
            heldForResize = null;
            for (const item of held ?? []) {
              if (!(item instanceof Uint8Array)) applyAnnouncedSize(item, false);
            }
            // The payload is drawn at the PTY's size: size the terminal to it
            // before a byte of it is parsed.
            if (typeof ctrl.cols === "number" && typeof ctrl.rows === "number") {
              applyAnnouncedSize({ cols: ctrl.cols, rows: ctrl.rows }, true);
            }
            replay = createReplayQueue(
              props.sessionId,
              (chunk, done) => {
                if (!term) {
                  done();
                  return;
                }
                replyGuard.write(writeCounted, chunk, done);
              },
              { kind: "snapshot" },
            );
            if (ctrl.reset !== false) {
              // Drop frames queued before this snapshot so they cannot land
              // ahead of the replay (a later rAF would otherwise write them).
              liveWrites?.cancel();
              term?.reset();
              cacheChunks = [];
              cacheBytes = 0;
            }
            if (typeof ctrl.scrollback_pos === "number") {
              // A snapshot ending before the cursor we already saved is a new
              // stream (server restart), not an older view of this one.
              // Compare against an in-flight write too: the first save after
              // attach may not be acknowledged yet.
              const savedThrough = Math.max(lastPersistedPosition ?? -1, persistingPosition ?? -1);
              if (savedThrough >= 0 && ctrl.scrollback_pos < savedThrough) {
                restartCacheStream();
              }
              snapshotEndPosition = ctrl.scrollback_pos;
              // Re-anchor to the start of the payload we are about to replay.
              // On a reset:true that followed a resume_from (F1's aged-out or
              // over-budget path) this discards the now-stale cursor; the live
              // stream after snapshot-done resumes at scrollback_pos with no gap.
              outputPosition = snapshotStartPosition(
                ctrl.scrollback_pos,
                ctrl.scrollback_bytes ?? 0,
              );
            }
            inSnapshot = true;
            setStatusText("Loading terminal...");
          } else if (ctrl.type === "snapshot-done") {
            perf?.mark("snap-done");
            outputPosition = snapshotEndPosition ?? outputPosition;
            snapshotEndPosition = undefined;
            sendResize();
            const snapshotReplay = replay;
            snapshotReplay?.finish();
            void (snapshotReplay?.done ?? Promise.resolve()).then(() => {
              if (destroyed || replay !== snapshotReplay) return;
              inSnapshot = false;
              // The active pane has finished its own replay; let pre-warm run.
              exitForegroundReplay();
              setStatusText(null);
              term?.scrollToBottom();
              // Repaint in case this pane was paused (never focused) while its
              // snapshot replayed, so the restored scrollback shows without a
              // click.
              scheduleFit();
              persistCache();
              // Render-then-park (WI-170): the first attach has now rendered its
              // snapshot. Mark it done, and if this pane is parked — it attached
              // only to render (e.g. an inactive split parked-on-mount) — park
              // the socket now. parkSocket keeps the rendered buffer, so the
              // retained scrollback stays on screen under the "Suspended"
              // overlay, matching main.
              initialAttachDone = true;
              if (isParked()) parkSocket();
            });
          } else if (ctrl.type === "resize") {
            // Some viewer — this one or another — resized the PTY. Output
            // after this frame is painted for the new size; queued after any
            // snapshot still parsing, so the snapshot keeps its own size.
            const next = { cols: ctrl.cols, rows: ctrl.rows };
            if (heldForResize) {
              heldForResize.push(next);
            } else if (replay && inSnapshot) {
              const held: (Uint8Array | TermSize)[] = [next];
              heldForResize = held;
              void replay.done.then(() => {
                if (heldForResize !== held) return;
                heldForResize = null;
                for (const item of held) {
                  if (item instanceof Uint8Array) {
                    liveWrites?.flush();
                    writeCounted(item);
                  }
                  else applyAnnouncedSize(item, false);
                }
              });
            } else {
              applyAnnouncedSize(next, false);
            }
          } else if (ctrl.type === "hibernated") {
            hibernated = true;
            setReconnectView(null);
            setStatusText(null);
            setHibernatedView({ state: "asleep" });
          } else if (ctrl.type === "input-refused") {
            // A permission prompt is showing and this login is not a
            // person's (WI-983): the keystroke was dropped, not typed.
            const notice = "Only a person can answer this permission prompt";
            setStatusText(notice);
            setTimeout(() => {
              if (!destroyed && statusText() === notice) setStatusText(null);
            }, 4000);
          } else if (ctrl.type === "lag") {
            liveWrites?.flush();
            term?.write("\r\n\x1b[31m[lag — reattaching]\x1b[0m\r\n");
            setStatusText("Reattaching terminal...");
            // Cancel any timer so the close event below doesn't double-schedule.
            if (reconnectTimer !== null) { clearTimeout(reconnectTimer); reconnectTimer = null; }
            ws?.close();
            scheduleReconnect(100);
          } else if (ctrl.type === "pong") {
            if (
              watchdog.notePong(
                ctrl.id,
                ctrl.pos,
                outputPosition ?? 0,
                Date.now(),
              ) === "recycle"
            ) {
              recycleSocket("server output is ahead of the rendered cursor");
            }
          }
        } catch {
          /* ignore non-JSON text frames */
        }
        return;
      }
      const buf = new Uint8Array(ev.data as ArrayBuffer);
      perf?.wsFrame(buf.byteLength);
      watchdog.noteOutput(Date.now());
      outputPosition = (outputPosition ?? 0) + buf.byteLength;
      appendToCache(buf);
      // Dormant (WI-128): hidden, so keep the bytes but do not render them.
      // Resume writes this delta, or a bounded tail if it outgrows the budget.
      if (socketDormant) {
        dormantBytes += buf.byteLength;
        // Hidden panes keep persisting on the same cadence: their cache is
        // what a reload restores.
        scheduleCachePersist();
        return;
      }
      if (heldForResize) {
        // Painted for a size not applied yet: waits behind the snapshot.
        heldForResize.push(buf);
      } else if (inSnapshot) {
        // Snapshot and immediately-following live frames share one ordered
        // queue until the snapshot parser has drained.
        if (!replay?.enqueue(buf)) {
          liveWrites?.flush();
          writeCounted(buf);
        }
      } else {
        scheduleCachePersist();
        liveWrites?.push(buf);
        perf?.queueDepth(liveWrites?.pendingBytes() ?? 0);
      }
    });
    socket.addEventListener("close", (ev: Event) => {
      if (ws !== socket) return;
      stopWatchdog();
      if (socketParked) return;
      if (hibernated) {
        ws = null;
        return;
      }
      const { code = 1006, reason = "" } = ev as Partial<CloseEvent>;
      const action = classifyClose(code, reason);
      if (action === "gone") {
        ws = null;
        markSessionGone();
        return;
      }
      if (action === "auth") {
        ws = null;
        handleAuthClose();
        return;
      }
      // Hidden or dormant: the phone killed the socket in the background.
      // Retrying now is throttled and invisible; mark it dead and attach on
      // the next visible transition instead.
      if (isParked() || document.visibilityState === "hidden") {
        ws = null;
        socketDead = true;
        return;
      }
      if (action === "immediate") {
        scheduleReconnect(0);
        return;
      }
      // Write the [disconnected] marker once at the start of the outage, not on
      // every retry, and never through appendToCache — it is a live hint, not
      // part of the replayable scrollback. A drop inside the quiet window just
      // after a return is reconnected without one.
      if (!inSnapshot && !outageQuiet()) {
        const { writeMarker } = reconnect.beginOutage();
        if (writeMarker) {
          liveWrites?.flush();
          term?.write("\r\n\x1b[33m[disconnected]\x1b[0m\r\n");
        }
      }
      scheduleReconnect();
    });
    socket.addEventListener("error", () => {
      if (ws !== socket) return;
      // Browser fires both error + close; close handler is enough.
    });
  }

  function recycleSocket(reason: string) {
    if (!ws || ws.readyState !== WebSocket.OPEN) return;
    console.debug("[vogt] terminal socket recovery", {
      sessionId: props.sessionId,
      reason,
    });
    watchdog.reset();
    ws.close();
    scheduleReconnect(100);
  }

  function holdDormantSlot(): boolean {
    if (dormantSlotHeld) return true;
    if (!acquireDormantSlot(props.sessionId)) return false;
    dormantSlotHeld = true;
    return true;
  }

  function dropDormantSlot() {
    if (!dormantSlotHeld) return;
    releaseDormantSlot(props.sessionId);
    dormantSlotHeld = false;
  }

  // Hidden but within the socket budget (WI-128): keep the socket, stop
  // rendering. A visible pane never takes this path, so an unfocused split
  // half keeps drawing and never shows "Suspended".
  function goDormant() {
    if (socketParked || socketDormant) return;
    if (!initialAttachDone) return;
    if (!holdDormantSlot()) {
      parkSocket();
      return;
    }
    socketDormant = true;
    dormantBytes = 0;
    persistOnDormancy = true;
    setStatusText(null);
    scheduleCachePersist();
  }

  // Back to visible. A small buffer is written as-is; past the budget the
  // screen resets to a ground-state tail. Neither opens a new socket.
  function resumeDormant() {
    if (!socketDormant) return;
    socketDormant = false;
    dropDormantSlot();
    const buffered = dormantBytes;
    dormantBytes = 0;
    if (buffered === 0 || !term) return;
    const ring = cachedBytes();
    const plan = planDormantResume(ring.subarray(ring.byteLength - buffered), ring, outputPosition ?? 0);
    replay?.cancel();
    if (plan.kind === "reset") term.reset();
    replay = createReplayQueue(
      props.sessionId,
      (chunk, done) => {
        if (!term) { done(); return; }
        replyGuard.write(writeCounted, chunk, done);
      },
      { kind: "cache" },
    );
    replay.enqueue(plan.data);
    replay.finish();
    const resumeReplay = replay;
    pendingResumeReplay = resumeReplay;
    void resumeReplay.done.then(() => {
      if (pendingResumeReplay === resumeReplay) pendingResumeReplay = null;
    });
  }

  function parkSocket() {
    if (socketParked) return;
    // Leaving dormancy for a real park: the socket closes below.
    if (socketDormant) {
      socketDormant = false;
      dormantBytes = 0;
      dropDormantSlot();
    }
    // Render-then-park (WI-170): a pane parked before its first attach has
    // finished must still render its initial snapshot once, so its retained
    // scrollback is on screen under the "Suspended" overlay (matching main's
    // favorable race). Defer the park until the initial attach reports
    // snapshot-done, which sets initialAttachDone and re-invokes parkSocket. The
    // initial connect is kicked by the cache-load path, so nothing needs to
    // start it here.
    if (!initialAttachDone) return;
    socketParked = true;
    // A parked pane is no longer foreground; release the pre-warm gate.
    exitForegroundReplay();
    persistCache();
    replay?.cancel();
    if (reconnectTimer !== null) {
      clearTimeout(reconnectTimer);
      reconnectTimer = null;
    }
    clearCountdown();
    stopWatchdog();
    setReconnectView(null);
    setStatusText("Suspended");
    ws?.close(1000, "inactive pane");
    ws = null;
  }

  function resumeSocket() {
    if (socketDormant) {
      resumeDormant();
      return;
    }
    if (!socketParked) return;
    socketParked = false;
    if (destroyed || !readyToConnect() || isParked()) return;
    // Resuming to the foreground: hold the pre-warm gate through this attach.
    enterForegroundReplay();
    // A tab parked on reload deferred its cache restore (F3); run it now, before
    // attaching, so the restored screen is up when the delta arrives.
    const pending = deferredCache;
    if (pending) {
      deferredCache = null;
      replay?.cancel();
      restoreCache(pending, () => {
        if (destroyed || isParked()) return;
        connect();
      });
      return;
    }
    setStatusText("Loading terminal...");
    connect();
  }

  createEffect(() => {
    if (!readyToConnect()) return;
    // A visible pane is never dormant (WI-128): an unfocused split half stays
    // rendered. Only a truly hidden pane — another tab, or the document hidden
    // past its timer — buffers without rendering, and only while a dormant
    // slot is free. Past the budget it parks exactly as before.
    if (!isParked()) {
      if (socketDead) reviveDeadSocket();
      else {
        if (socketDormant) resumeDormant();
        resumeSocket();
      }
    } else if (hiddenParked() || props.parked) {
      goDormant();
    }
  });

  // A woken session starts a new process whose output begins at 0: attach
  // again cold once the store says it is no longer hibernated.
  createEffect(() => {
    const activity = sessionsStore.sessions[props.sessionId]?.activity;
    if (!hibernated || !activity || activity === "hibernated") return;
    hibernated = false;
    setHibernatedView(null);
    outputPosition = undefined;
    restartCacheStream();
    setStatusText("Loading terminal...");
    if (!destroyed && !isParked()) connect();
  });

  onCleanup(() => {
    destroyed = true;
    if (quietTimer !== null) clearTimeout(quietTimer);
    exitForegroundReplay();
    replay?.cancel();
    pendingInput = [];
    pendingInputBytes = 0;
    if (reconnectTimer !== null) { clearTimeout(reconnectTimer); reconnectTimer = null; }
    clearCountdown();
    stopWatchdog();
    if (hiddenTimer !== null) clearTimeout(hiddenTimer);
    if (cacheTimer !== null) { clearTimeout(cacheTimer); cacheTimer = null; }
    cacheIdle?.cancel();
    cacheIdle = null;
    persistCache();
    dropDormantSlot();
    if (fitFrame !== null) {
      cancelAnimationFrame(fitFrame);
      fitFrame = null;
    }
    liveWrites?.cancel();
    liveWrites = null;
    disposeWebgl?.();
    disposeWebgl = null;
    uncountWebgl();
    perf?.dispose();
    perf = null;
    if (trace) dropTrace(props.sessionId);
    trace = null;
    if (term) noteXtermDisposed();
    pageHideCleanup?.();
    pageHideCleanup = null;
    wakeCleanup?.();
    wakeCleanup = null;
    if (viewportHandler) {
      window.removeEventListener("resize", viewportHandler);
      window.removeEventListener("orientationchange", viewportHandler);
      window.removeEventListener("vogt:viewport-resize", viewportHandler);
      viewportHandler = null;
    }
    if (fontSizeHandler) {
      window.removeEventListener(TERMINAL_FONT_SIZE_EVENT, fontSizeHandler);
      fontSizeHandler = null;
    }
    if (themeHandler) {
      window.removeEventListener(TERMINAL_THEME_EVENT, themeHandler);
      themeHandler = null;
    }
    terminalDomCleanup?.();
    if (pasteResolve) {
      pasteResolve(null);
      pasteResolve = null;
    }
    props.registerSend?.(null);
    props.registerActions?.(null);
    clearResizeSendTimer();
    clearForeignSizeTimer();
    resizeObserver?.disconnect();
    try {
      ws?.close();
    } catch {
      /* ignore */
    }
    term?.dispose();
    term = null;
    ws = null;
    fit = null;
    search = null;
  });

  return (
    <>
      <div class="terminal-shell">
        {/*
          The work-item link's return leg. A terminal opened for a work item links back to
          it — the forward link (item → terminal) shipped with the work item
          surface, and a link that only goes one way leaves whoever is looking
          at the terminal to work out what it was for.

          Vogt is asked, not the engine: the engine knows this PTY and nothing
          about why it exists. An unreachable Vogt, or a session Vogt did not
          start, contributes nothing and says nothing — this is a badge, not a
          surface, and a terminal must keep working whatever Vogt is doing
         .
        */}
        <Show when={openedFor()}>
          {(ref) => (
            <a
              class="terminal-work-link"
              href={`#/w/${encodeURIComponent(ref())}`}
              title="The work item this session was opened for"
            >
              ✦ {ref()}
            </a>
          )}
        </Show>
        <div
          class="terminal-host"
          classList={{ "terminal-host--foreign-size": foreignSize() !== null }}
          ref={hostRef}
        />
        <Show when={foreignSize()}>
          {(pty) => (
            <button
              type="button"
              class="terminal-size-chip"
              data-testid="terminal-size-chip"
              title="Another screen set this terminal's size. Resize it to fit this one."
              onPointerDown={(event) => {
                // Take the tap before xterm's pointer handling, as the other
                // chips do.
                event.preventDefault();
                claimSize();
              }}
            >
              {pty().cols}×{pty().rows} · Fit to this screen
            </button>
          )}
        </Show>
        <Show when={!outageQuiet() || reconnectView()?.gaveUp ? reconnectView() : null}>
          {(info) => (
            <div class="terminal-status-overlay terminal-reconnect-overlay" role="status">
              <span class="terminal-reconnect-line">
                {info().gaveUp
                  ? RECONNECT_GAVE_UP
                  : formatReconnectStatus(info().attempt, info().nextInSec)}
              </span>
              <Show when={queuedBytes() > 0}>
                <span class="terminal-reconnect-queued">
                  {formatQueuedBytes(queuedBytes())}
                </span>
              </Show>
              <button
                type="button"
                class="terminal-reconnect-retry"
                onClick={() => retryNow()}
              >
                {info().gaveUp ? "Retry" : "Retry now"}
              </button>
            </div>
          )}
        </Show>
        <Show when={hibernatedView()}>
          {(view) => (
            <div class="terminal-status-overlay terminal-hibernated-overlay" role="status">
              <span class="terminal-hibernated-line">
                {view().state === "waking"
                  ? "Waking: resuming the conversation…"
                  : "Hibernated: its processes were stopped to free memory. The conversation is kept."}
              </span>
              <Show when={view().state === "failed" ? (view() as { message: string }).message : null}>
                {(message) => <span class="terminal-hibernated-error">Wake failed: {message()}</span>}
              </Show>
              <button
                type="button"
                class="terminal-reconnect-retry terminal-wake"
                disabled={view().state === "waking"}
                onClick={() => void wakeFromPane()}
              >
                Wake session
              </button>
            </div>
          )}
        </Show>
        <Show when={!reconnectView() && !hibernatedView() && statusText()}>
          {(text) => <div class="terminal-status-overlay">{text()}</div>}
        </Show>
        <Show when={showCopyChip()}>
          <button
            type="button"
            class="terminal-copy-chip"
            onPointerDown={(event) => {
              // Grab the tap before the terminal's own pointer handling can
              // collapse the selection out from under us.
              event.preventDefault();
              runCopyChip();
            }}
          >
            Copy
          </button>
        </Show>
        <Show when={showPasteChip()}>
          <button
            type="button"
            class="terminal-copy-chip"
            onPointerDown={(event) => {
              event.preventDefault();
              setShowPasteChip(false);
              runPasteChip();
            }}
          >
            Paste
          </button>
        </Show>
        <Show when={traceOn()}>
          <div class="terminal-diag" onPointerDown={(e) => e.stopPropagation()}>
            <Show
              when={diagOpen()}
              fallback={
                <button
                  type="button"
                  class="terminal-diag-button"
                  onClick={() => {
                    setDiagState("idle");
                    setDiagOpen(true);
                  }}
                >
                  {diagState() === "sent" ? "Diagnostics sent" : "Send diagnostics"}
                </button>
              }
            >
              <input
                type="text"
                class="terminal-diag-note"
                placeholder="What lagged? (optional)"
                maxLength={500}
                value={diagNote()}
                onInput={(e) => setDiagNote(e.currentTarget.value)}
                onKeyDown={(e) => {
                  e.stopPropagation();
                  if (e.key === "Enter") void sendDiagnostics();
                  if (e.key === "Escape") setDiagOpen(false);
                }}
              />
              <button type="button" class="terminal-diag-button" onClick={() => void sendDiagnostics()}>
                {diagState() === "sending" ? "Sending…" : diagState() === "failed" ? "Retry" : "Send"}
              </button>
              <button type="button" class="terminal-diag-button" onClick={() => setDiagOpen(false)}>
                Cancel
              </button>
            </Show>
          </div>
        </Show>
        <Show when={showJumpToBottom()}>
          <button
            type="button"
            class="terminal-jump-to-bottom"
            aria-label="Jump to latest output"
            title="Jump to latest output"
            onPointerDown={(event) => {
              // Take the tap before xterm's pointer handling; a plain onClick
              // can be eaten by an in-progress selection/scroll gesture.
              event.preventDefault();
              jumpToBottom();
            }}
          >
            <span aria-hidden="true">↓</span>
          </button>
        </Show>
      </div>
      <Show when={showPasteModal()}>
        <Dialog
          labelledBy="paste-dialog-title"
          onClose={cancelPasteModal}
          backdropClass="paste-modal-backdrop"
          dialogClass="paste-modal"
        >
            <div id="paste-dialog-title" class="paste-modal-title">Paste text</div>
            <textarea
              ref={(el) => { pasteTextareaRef = el; }}
              data-dialog-initial-focus
              class="paste-modal-textarea"
              rows={5}
              placeholder="Long-press here to paste from clipboard…"
              onKeyDown={(e) => {
                if (e.key === "Enter" && (e.ctrlKey || e.metaKey)) confirmPasteModal();
                if (e.key === "Escape") cancelPasteModal();
              }}
            />
            <div class="paste-modal-actions">
              <button class="paste-modal-btn" onClick={cancelPasteModal}>Cancel</button>
              <button class="paste-modal-btn primary" onClick={confirmPasteModal}>Paste</button>
            </div>
        </Dialog>
      </Show>
    </>
  );
};

export default TerminalView;
