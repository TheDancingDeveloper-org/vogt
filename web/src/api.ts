// Thin typed wrapper over the Vogt HTTP+SSE+WS API.

import { fetchWithRetry } from "./transport";
import { DEADLINE_MS, type OpClass } from "./deadlines";
import {
  isDemoMode,
  runtimeTransport,
  type RuntimeSocket,
} from "./runtimeTransport";
import { REPLAY_TAIL_MAX_BYTES } from "./terminalReplay";
import { traceEnabled } from "./terminalTrace";
import {
  cacheIdentity,
  cacheKey,
  cachedRead,
  invalidate,
  PUBLIC_CONFIG_POLICY,
} from "./swr";

export type ActivityState =
  | "idle"
  | "running"
  | "waiting-for-input"
  /** An agent CLI is showing a permission dialog; see `approval`. */
  | "awaiting-approval"
  | "errored"
  | "exited"
  /**
   * Stopped to free memory; kept to be woken by resuming its conversation
   * under the same id. Not alive, not finished. See `hibernation`.
   */
  | "hibernated"
  /** Exited because someone asked it to stop (WI-913); see `stop`. Not a
   *  crash: `errored` is kept for exits nobody asked for. */
  | "stopped";

/** A permission dialog an agent CLI is showing (engine `ApprovalPrompt`). */
export interface ApprovalPrompt {
  question: string;
  /** What it asks about, as shown. Terminal output: untrusted text. */
  command_excerpt: string;
  /** Seconds before the CLI denies by itself, when it shows a countdown. */
  deadline_seconds?: number | null;
  deadline_at?: string | null;
  detected_at: string;
  /** What kind of wait it is (WI-1736): a permission `approval` (the
   *  default when absent) or a `picker`, an option list the agent is waiting
   *  on a person to choose from. The engine side follows in a later phase. */
  kind?: "approval" | "picker";
}

/** The archive the engine made of a pod's uncommitted work before deleting
 *  the pod (engine `SalvageReport`, WI-4132). */
export interface SalvageReport {
  state: "saved" | "salvage_failed";
  /** The archive directory on the engine's state volume, when saved. */
  path?: string | null;
  files: number;
  bytes: number;
  repos?: string[];
  /** Why it failed, or what it left out. */
  reason?: string | null;
  at: string;
}

/** The answer to a stop: whether it happened, and what was salvaged first. */
export interface StopResponse {
  ok: boolean;
  salvage?: SalvageReport | null;
}

/** What a session is for (engine `SessionRole`, WI-957). */
export type SessionRole = "worker" | "oversight";

export interface SessionSummary {
  id: string;
  name: string;
  activity: ActivityState;
  exit_code: number | null;
  scrollback_bytes: number;
  cwd: string;
  /** Explicit command the session was created with (absent for default-shell sessions). */
  command?: string | null;
  created_at: string;
  /** Wall-clock instant when the current activity state began. */
  activity_changed_at?: string;
  /** When the current (or last) turn began; absent from older engines. */
  turn_started_at?: string | null;
  /** When the PTY last produced output; absent from older engines. */
  last_output_at?: string | null;
  /** Present while `activity` is `awaiting-approval`. */
  approval?: ApprovalPrompt | null;
  /** The agent's own report that it is blocked on a person. */
  blocked?: BlockedReport | null;
  /** The agent conversation this session runs, when the engine knows its id. */
  conversation?: AgentConversation | null;
  /** Set while `activity` is `hibernated`. */
  hibernation?: Hibernation | null;
  /** What the engine kept of the pod's uncommitted work before deleting it
   *  (WI-4132). Absent on a host session or when there was nothing to save. */
  salvage?: SalvageReport | null;
  /** Pinned awake: never hibernated by policy. */
  keep_awake?: boolean;
  /** What the session is for (WI-957): `oversight` for one nominated to
   *  supervise the others, listed first in the rail. Absent means a worker. */
  role?: SessionRole;
  /** The work item it serves (WI-998), as the engine's label; absent when
   *  bound to none. For a session the core started the core's row is the
   *  truth — the rail joins it (`sessionWorkItems.ts`). */
  work_item?: string | null;
  /** On autopilot (WI-949): re-prompted by the engine until it is done. */
  autopilot?: boolean;
  /** How many times the engine has told it to carry on. */
  autopilot_nudges?: number;
  /** The process tree's last resource sample (engine `SessionResources`). */
  resources?: SessionResources | null;
  /** The template it was started from, when one was named. */
  template?: string | null;
  /** Who asked it to stop, and why, when it was stopped on request. */
  stop?: { by?: string | null; reason?: string | null; at: string } | null;
  /** The permission posture when not the default: `accept-edits` or
   *  `bypass` (no permission checks) (WI-926). */
  permission_mode?: string | null;
  /** The non-default pod placement it was started with (WI-5002). */
  pod_placement?: {
    node?: string;
    profile?: string;
    cpu?: string;
    memory?: string;
    tmp?: string;
    capabilities?: string[];
    host_paths?: string[];
  } | null;
  /** Latest of the session's activity, output, person input and
   *  exit/hibernation clocks (WI-1289). The engine sorts the list by it. */
  last_event_at?: string | null;
  /** Last keystroke a person sent. Agent input does not stamp it. */
  last_person_input_at?: string | null;
}

/** `GET /api/sessions` (WI-1289). Older engines answered a bare array and
 *  said nothing about what they hid, which this reader treats as a count of 0. */
export interface SessionList {
  sessions: SessionSummary[];
  hidden_count: number;
}

/** What a session's process tree holds, sampled every ~10 s by the engine. */
export interface SessionResources {
  rss_bytes: number;
  /** Percent of one core over the last interval; above 100 on several cores. */
  cpu_pct: number;
  processes: number;
  sampled_at: string;
  /** At or over the deployment's ENGINE_SESSION_RSS_WARN. */
  over_threshold?: boolean;
  /** Pod cgroup memory from the pod agent's heartbeat (WI-4752); absent for host sessions. */
  memory_current?: number;
  /** The pod's limit; absent when unlimited or unknown. */
  memory_max?: number;
  memory_peak?: number;
  /** Processes the OOM killer has killed in the pod. */
  oom_kill?: number;
  /** When the engine received the memory reading (RFC 3339); it can be older than `sampled_at`. */
  observed_at?: string;
  /** Pod memory reached 80% of its limit and has not dropped below 70%. */
  memory_warning?: boolean;
}

/** An agent CLI and its own id for a conversation (engine `AgentConversation`). */
export interface AgentConversation {
  agent: string;
  id: string;
}

/** When and why a session was hibernated (engine `Hibernation`). */
export interface Hibernation {
  at: string;
  trigger:
    "manual" | "idle" | "memory" | "shutdown" | "recovered" | "budget" | "done";
  reason?: string | null;
  /** False for a shell, which wakes as a fresh process. */
  resumable: boolean;
}

/** An agent's report that it cannot go on without a person (engine `BlockedReport`). */
export interface BlockedReport {
  /** Why, in the agent's words. Untrusted text. */
  reason: string;
  items?: string[];
  since: string;
}

export interface CreateSessionRequest {
  name: string;
  command?: string[];
  /** A template name (or tag) the engine expands, when `command` is absent. */
  template?: string;
  /** Continue this conversation of the template's agent CLI. */
  resume?: string;
  role?: SessionRole;
  /** The work item the session serves (WI-998): a label the engine keeps.
   *  A resume from History carries the one the session last had. */
  work_item?: string;
  cwd?: string;
  env?: [string, string][];
  cols?: number;
  rows?: number;
  scrollback_bytes?: number;
}

export interface SessionDetail {
  summary: SessionSummary;
  scrollback_pos: number;
  scrollback_base64: string;
}

export interface OkResponse {
  ok: boolean;
}

export interface WriteFileResponse extends OkResponse {
  bytes: number;
  /** SHA-256 hex of the bytes just written — the client's new save baseline. */
  hash?: string;
  /** On-disk mtime after the write, milliseconds since the Unix epoch. */
  mtime?: number;
}

export interface FileOpResponse extends OkResponse {
  path?: string;
}

export type GitOpRequest =
  | { op: "stage"; repo?: string; path: string }
  | { op: "unstage"; repo?: string; path: string }
  | { op: "discard"; repo?: string; path: string }
  | { op: "commit"; repo?: string; message: string }
  | { op: "checkout"; repo?: string; branch: string; create?: boolean };

export interface GitOpResponse extends OkResponse {
  branch?: string;
  commit?: string;
}

export type ServerEvent =
  | { type: "session-created"; id: string; name: string }
  | { type: "session-renamed"; id: string; name: string }
  | { type: "session-killed"; id: string; exit_code: number | null }
  | {
      type: "activity";
      id: string;
      state: ActivityState;
      activity_changed_at?: string;
    }
  | { type: "session-blocked"; id: string; blocked?: BlockedReport | null }
  | { type: "session-hibernated"; id: string; trigger: Hibernation["trigger"] }
  | { type: "session-woken"; id: string }
  /** Not a bus event: this connection fell behind and missed `skipped`
   *  events. Whatever was built from the stream may be out of date. */
  | { type: "lagged"; skipped: number }
  | {
      type: "session-resources";
      samples: { id: string; resources: SessionResources }[];
    }
  /**
   * Something changed in vogt-core, republished by the front door.
   *
   * Deliberately thin: it says there is something to read, not what. A
   * surface that wants the change reads it from Vogt — this is what lets a
   * board stop polling and still be honest about being current.
   */
  /** A quick chat changed; a client showing it re-reads or follows its own stream. */
  | { type: "chat-changed"; id: string }
  | {
      type: "vogt-changed";
      kind: string;
      entity_kind: string;
      entity_id: string;
      seq: number;
      /** The core event's own per-kind payload, verbatim — `{ref, ...}` on a
       *  `work.updated` or `work.transitioned`. Absent when it carried none. */
      summary?: unknown;
    };

// The bearer token is persisted in localStorage on purpose. This is a PWA that
// authenticates every API call with a bearer token and must survive reloads and
// relaunches; the API is not on a cookie-bearing origin, so an httpOnly cookie
// is not an option, and holding the token only in memory would sign the operator
// out on every refresh. The token is deployment-scoped and reachable only from
// the app's own origin. CodeQL flags this as clear-text storage of a secret
// (js/clear-text-storage-of-sensitive-data); that alert is knowingly accepted —
// the trade-off is deliberate, not an oversight.
const TOKEN_KEY = "vogt.token";
const BASE_KEY = "vogt.base";
const AUTH_CHANNEL_NAME = "vogt.auth";
const AUTH_SOURCE_ID = `auth-${Math.random().toString(36).slice(2)}`;

interface AuthStateMessage {
  type: "auth-state";
  source: string;
  revision: number;
}

/**
 * Why a session ended: a credential the server refused, or one the reader
 * handed back. `status` is the rejecting HTTP status — 401, and only 401 —
 * or 0 for a deliberate sign-out, and `detail` carries the server's own words
 * when it gave any.
 *
 * Nothing else is published on this channel, and the omissions are the point
 * A 403 says the credential is good and the capability is missing; a
 * 502, a 503 or a dead socket says the engine is away. Both are the caller's
 * to render where it happened, and collapsing either into "signed out" is the
 * conflation of "offline" with "unauthorized" that this path exists to
 * keep apart.
 */
export interface AuthRejection {
  status: number;
  detail: string;
  /**
   * Set when this fact already survived `/api/auth/check`. The shell must
   * not probe again. Absent on a raw 401 from a read.
   */
  confirmed?: boolean;
}

interface AuthRejectedMessage extends AuthRejection {
  type: "auth-rejected";
  source: string;
}

type AuthMessage = AuthStateMessage | AuthRejectedMessage;

function postAuthMessage(message: AuthMessage) {
  try {
    if (typeof BroadcastChannel !== "undefined") {
      const channel = new BroadcastChannel(AUTH_CHANNEL_NAME);
      channel.postMessage(message);
      channel.close();
    }
  } catch {
    /* BroadcastChannel unavailable */
  }
}

function broadcastAuthState() {
  postAuthMessage({
    type: "auth-state",
    source: AUTH_SOURCE_ID,
    revision: Date.now(),
  });
}

const authRejectedListeners = new Set<(rejection: AuthRejection) => void>();

function publishAuthRejection(rejection: AuthRejection) {
  // The tab that *got* the 401 has to sign out too, and a broadcast is
  // filtered by `source` precisely so a tab never hears its own — so this
  // tab's listeners are called here, in-process, and the channel carries the
  // same fact to the others.
  //
  // A raw 401 is still provisional (WI-2708). Dropping the whole read cache
  // on every blip makes every panel refetch, in every tab, for a refusal
  // that the re-check may then reject. Only a confirmed refusal, or a
  // deliberate sign-out, throws the cache away.
  if (rejection.status !== 401 || rejection.confirmed === true) invalidate();
  for (const listener of [...authRejectedListeners]) listener(rejection);
  postAuthMessage({
    type: "auth-rejected",
    source: AUTH_SOURCE_ID,
    ...rejection,
  });
}

/**
 * Report the status of an authenticated response, so one rejected credential
 * ends the session once instead of leaving N panels each holding their own
 * dead error and a shell that still believes it is signed in.
 *
 * Anything that is not a 401 returns without a word — see `AuthRejection` for
 * why that silence is deliberate rather than an omission.
 */
export function reportAuthResponse(
  status: number,
  detail = "",
  confirmed = false,
): void {
  if (status !== 401) return;
  publishAuthRejection({
    status,
    detail,
    ...(confirmed ? { confirmed: true } : {}),
  });
}

/**
 * Hand the credential back deliberately: the sign-out control. Same
 * session-level fact as a refusal, so it travels the same way and every
 * surface that listens for one reacts to both.
 */
export function signOut(detail = ""): void {
  clearStoredAuth();
  publishAuthRejection({ status: 0, detail });
}

export function getToken(): string {
  return localStorage.getItem(TOKEN_KEY) ?? "";
}

export function setToken(token: string) {
  if (token) localStorage.setItem(TOKEN_KEY, token);
  else localStorage.removeItem(TOKEN_KEY);
  invalidate();
  broadcastAuthState();
}

/**
 * HTTP base. Empty string in dev → same-origin (Vite proxies /api to backend).
 * Override via the settings modal when the PWA is served from a different
 * origin to the API (e.g. running the built bundle against a remote box).
 */
/**
 * Reduce a candidate base to a bare http(s) origin, or `null` if it is not one
 * The base is prefixed onto every request URL with the bearer token
 * attached, so a localStorage value that carries a non-http scheme, embedded
 * credentials, or a path/query/fragment must never be honoured — only an
 * origin an operator would legitimately point the PWA at.
 */
export function sanitizeBase(raw: string): string | null {
  let u: URL;
  try {
    u = new URL(raw);
  } catch {
    return null;
  }
  if (u.protocol !== "http:" && u.protocol !== "https:") return null;
  if (u.username || u.password) return null;
  if (u.search || u.hash) return null;
  if (u.pathname !== "/" && u.pathname !== "") return null;
  return u.origin;
}

export function getBase(): string {
  const raw = localStorage.getItem(BASE_KEY);
  if (!raw) return "";
  // A stored base that is not a plain http(s) origin is treated as absent
  // (same-origin), so a poisoned localStorage value cannot silently repoint
  // API calls — and the bearer token they carry — at an attacker origin.
  return sanitizeBase(raw) ?? "";
}

export function setBase(base: string) {
  const clean = base ? sanitizeBase(base) : null;
  if (clean) localStorage.setItem(BASE_KEY, clean);
  else localStorage.removeItem(BASE_KEY);
  invalidate();
  broadcastAuthState();
}

export function clearStoredAuth() {
  let hadCredential = false;
  try {
    hadCredential =
      localStorage.getItem(TOKEN_KEY) !== null ||
      localStorage.getItem(BASE_KEY) !== null;
    localStorage.removeItem(TOKEN_KEY);
    localStorage.removeItem(BASE_KEY);
  } catch {
    /* localStorage unavailable */
  }
  invalidate();
  // Announcing a clear that cleared nothing makes every other tab reload for
  // a change that did not happen — which is what two tabs handling the same
  // 401 do, each clearing after the other, reloading the tab that is already
  // showing the reader why they were signed out.
  if (hadCredential) broadcastAuthState();
}

export function subscribeAuthState(onChange: () => void): () => void {
  const onStorage = (event: StorageEvent) => {
    if (
      event.key === null ||
      event.key === TOKEN_KEY ||
      event.key === BASE_KEY
    ) {
      invalidate();
      onChange();
    }
  };
  window.addEventListener("storage", onStorage);

  let channel: BroadcastChannel | null = null;
  try {
    if (typeof BroadcastChannel !== "undefined") {
      channel = new BroadcastChannel(AUTH_CHANNEL_NAME);
      channel.addEventListener(
        "message",
        (event: MessageEvent<AuthStateMessage>) => {
          const data = event.data;
          if (data?.type === "auth-state" && data.source !== AUTH_SOURCE_ID) {
            invalidate();
            onChange();
          }
        },
      );
    }
  } catch {
    channel = null;
  }

  return () => {
    window.removeEventListener("storage", onStorage);
    channel?.close();
  };
}

/**
 * Subscribe to credentials being refused or handed back.
 *
 * Separate from `subscribeAuthState` above because the two are different
 * facts with different answers: that one says the stored credential changed
 * (reload and use it), this one says there is no usable credential any more
 * (return to the login screen and say so). Riding the same channel means one
 * tab's 401 signs the others out for free.
 */
export function subscribeAuthRejected(
  onRejected: (rejection: AuthRejection) => void,
): () => void {
  authRejectedListeners.add(onRejected);

  let channel: BroadcastChannel | null = null;
  try {
    if (typeof BroadcastChannel !== "undefined") {
      channel = new BroadcastChannel(AUTH_CHANNEL_NAME);
      channel.addEventListener(
        "message",
        (event: MessageEvent<AuthMessage>) => {
          const data = event.data;
          if (
            data?.type === "auth-rejected" &&
            data.source !== AUTH_SOURCE_ID
          ) {
            // Same rule as the local publish: an unconfirmed 401 is not yet
            // a sign-out, so it must not empty this tab's read cache either.
            if (data.status !== 401 || data.confirmed === true) invalidate();
            onRejected({
              status: data.status,
              detail: data.detail,
              ...(data.confirmed ? { confirmed: true } : {}),
            });
          }
        },
      );
    }
  } catch {
    channel = null;
  }

  return () => {
    authRejectedListeners.delete(onRejected);
    channel?.close();
  };
}

function authHeaders(
  extra: Record<string, string> = {},
): Record<string, string> {
  const tok = getToken();
  return tok ? { Authorization: `Bearer ${tok}`, ...extra } : extra;
}

/** The route prefix for workspace file calls: the session's own tree when a
 *  session id is given (WI-4868), the engine's global `/api` view otherwise. */
export function fileBase(sessionId?: string | null): string {
  return sessionId ? `/api/sessions/${encodeURIComponent(sessionId)}` : "/api";
}

export class ApiError extends Error {
  constructor(
    public status: number,
    public body: string,
  ) {
    super(`HTTP ${status}: ${body}`);
  }
}

/** Why the server refused a presented token, as one sentence, or `null` when
 *  it did not say (WI-5135). The engine's `/api/auth/check` 401 carries
 *  `reason_code` and `diagnosis` beside `error` — "Token revoked at …",
 *  "Token expired at …" or "Unknown token" — and a core 401 nests the same
 *  fields under `error`. Anything else, an older server included, is `null`
 *  and the caller keeps its generic message. */
export function authRejectionDiagnosis(error: unknown): string | null {
  if (!(error instanceof ApiError) || error.status !== 401) return null;
  let body: unknown;
  try {
    body = JSON.parse(error.body);
  } catch {
    return null;
  }
  if (!body || typeof body !== "object") return null;
  const record = body as Record<string, unknown>;
  const nested =
    record.error && typeof record.error === "object"
      ? (record.error as Record<string, unknown>)
      : null;
  const source = typeof record.reason_code === "string" ? record : nested;
  if (!source || typeof source.reason_code !== "string") return null;
  if (typeof source.diagnosis === "string" && source.diagnosis) return source.diagnosis;
  switch (source.reason_code) {
    case "revoked":
      return typeof source.revoked_at === "string"
        ? `Token revoked at ${source.revoked_at}`
        : "Token revoked";
    case "expired":
      return typeof source.expires_at === "string"
        ? `Token expired at ${source.expires_at}`
        : "Token expired";
    case "unknown_token":
      return "Unknown token";
    default:
      return null;
  }
}

/** Whether `error` is the engine's `409 session_hibernated`: the session's
 *  files cannot be read until it is woken. */
export function isSessionHibernatedError(error: unknown): boolean {
  if (!(error instanceof ApiError) || error.status !== 409) return false;
  try {
    return (
      (JSON.parse(error.body) as { code?: unknown }).code ===
      "session_hibernated"
    );
  } catch {
    return false;
  }
}

/** What a reader sees when the engine refuses a workspace read: the files,
 *  file viewer, search and Git reads need the `sessions` capability
 *  (WI-1020), which a read-only device token does not hold. */
export const WORKSPACE_READ_FORBIDDEN =
  "This token cannot read files. Use a token that can open sessions.";

/** The message for a failed workspace read (file, folder, search or Git
 *  read): a 403 is the credential lacking the capability, said plainly rather
 *  than as an HTTP error; anything else keeps its own message. */
export function workspaceReadError(error: unknown): string {
  if (error instanceof ApiError && error.status === 403)
    return WORKSPACE_READ_FORBIDDEN;
  return error instanceof Error ? error.message : String(error);
}

/**
 * The error for a refused response, reporting a rejected credential on the
 * way out. Every authenticated call in this module raises its failure through
 * here, so the session-level fact is noticed once, centrally, rather than by
 * whichever caller happened to be first.
 */
function refused(status: number, body: string): ApiError {
  reportAuthResponse(status, body);
  return new ApiError(status, body);
}

async function req<T>(
  method: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal,
  opClass: OpClass = method === "GET" ? "list" : "detail",
): Promise<T> {
  const res = await fetchWithRetry(
    `${getBase()}${path}`,
    {
      method,
      headers: authHeaders(
        body !== undefined ? { "Content-Type": "application/json" } : {},
      ),
      body: body !== undefined ? JSON.stringify(body) : undefined,
      signal,
    },
    { deadlineMs: DEADLINE_MS[opClass] },
  );
  const text = await res.text();
  if (!res.ok) throw refused(res.status, text);
  if (method !== "GET") invalidate();
  return text ? (JSON.parse(text) as T) : (undefined as T);
}

/**
 * Test credentials without changing the active browser session. This is used
 * by Settings so a bad token or backend URL is never persisted optimistically.
 */
export async function validateCredentials(
  token: string,
  base: string,
): Promise<AuthCheck> {
  if (isDemoMode()) return api.authCheck();
  const candidateToken = token.trim();
  const candidateBase = base.trim().replace(/\/+$/, "");
  if (!candidateToken) throw new ApiError(401, "Bearer token is required");

  const candidateInit: RequestInit = {
    method: "GET",
    headers: {
      Authorization: `Bearer ${candidateToken}`,
      Accept: "application/json",
    },
  };
  const res = await fetchWithRetry(
    `${candidateBase}/api/auth/check`,
    candidateInit,
    {
      deadlineMs: DEADLINE_MS.auth,
      retries: 1,
    },
  );
  const text = await res.text();
  // Deliberately not `refused()`: this asks about a *candidate* credential
  // the reader has just typed, so a 401 here is that form's answer and not a
  // statement about the session. Reporting it would sign the reader out of a
  // working session for mistyping a token into Settings.
  if (res.status === 404) {
    const fallback = await fetchWithRetry(
      `${candidateBase}/api/status`,
      candidateInit,
      {
        deadlineMs: DEADLINE_MS.auth,
        retries: 1,
      },
    );
    const fallbackText = await fallback.text();
    if (!fallback.ok) throw new ApiError(fallback.status, fallbackText);
    const status = JSON.parse(fallbackText) as OperationalStatus;
    return {
      ok: true,
      version: status.version,
      product_version: status.product_version,
      storage: status.storage,
    };
  }
  if (!res.ok) throw new ApiError(res.status, text);
  return JSON.parse(text) as AuthCheck;
}

export interface FileEntry {
  name: string;
  path: string;
  is_dir: boolean;
  size: number;
}

export interface TreeNode {
  name: string;
  path: string;
  is_dir: boolean;
  children?: TreeNode[] | null;
}

export interface FileRead {
  path: string;
  size: number;
  content: string | null;
  content_base64: string | null;
  is_binary: boolean;
  /** On-disk mtime, ms since the Unix epoch. 0 from a server too old to send it. */
  mtime?: number;
  /** SHA-256 hex of the file's bytes; the editor's optimistic-concurrency token. */
  hash?: string;
}

export type FileOpRequest =
  | { op: "move"; from: string; to: string; create_parents?: boolean }
  | { op: "delete"; path: string; recursive?: boolean }
  | { op: "mkdir"; path: string; parents?: boolean }
  | { op: "duplicate"; from: string; to: string; create_parents?: boolean };

export interface SearchHit {
  path: string;
  line: number;
  text: string;
}

export interface FileSearchResult {
  path: string;
  name: string;
}

export interface HistorySessionMetadata {
  id: string;
  name: string;
  created_at: string;
  ended_at: string | null;
  exit_code: number | null;
  /** Why it ended (`exited`, `stopped`, `hibernated`, `engine-restart`, ...);
   *  null while live and on older rows. */
  end_reason?: string | null;
  cwd: string | null;
  command: string | null;
  scrollback_bytes: number;
  /** The template it was started from, when one was named (WI-962). */
  template?: string | null;
  /** `worker` or `oversight`, as last set; absent on older rows. */
  role?: SessionRole | null;
  /** The last agent conversation it ran: one the engine launched, or one typed
   *  into its shell that reported itself. Kept after it ends. */
  conversation_agent?: string | null;
  conversation_id?: string | null;
  /** The template that resumes `conversation_id` here, or absent when nothing
   *  can. Worked out by the engine against its templates when listed. */
  resume_template?: string | null;
  /** The work item it served when it ended (WI-998); a resume binds it again. */
  work_item?: string | null;
}

export interface HistorySearchResult {
  session_id: string;
  session_name: string;
  created_at: string;
  match_snippet: string;
  rank: number;
  // True when the hit came from a running session's live output rather than
  // the archived index. Older engines omit it; treated as false.
  live?: boolean;
}

export interface HistoryLogPreview {
  session_id: string;
  text: string;
  bytes: number;
  total_bytes: number;
  truncated: boolean;
}

export interface PushQuietHours {
  enabled: boolean;
  start_minute: number;
  end_minute: number;
  utc_offset_minutes: number;
  digest: boolean;
}

export interface PushPreferences {
  waiting_for_input: boolean;
  errored: boolean;
  idle_stall: boolean;
  agent_task_started: boolean;
  agent_task_notify: boolean;
  // New drift raised in vogt-core. Absent from any subscription
  // stored before the engine grew the kind; the server defaults it on.
  drift: boolean;
  quiet_hours: PushQuietHours;
}

export interface PushSubscriptionEntry {
  id: string;
  label: string | null;
  created_at: string;
  kind: {
    kind: "web-push" | "fcm";
    endpoint_host?: string;
  };
  prefs: PushPreferences;
  pending_digest_count: number;
  pending_digest_since?: string | null;
}

export type AgentTaskStatus = "active" | "paused";
export type AgentTaskRunTrigger = "manual" | "scheduled" | "event" | "api";

export type AgentTaskSchedule =
  | { kind: "manual" }
  | { kind: "interval"; minutes: number }
  | { kind: "daily"; times: string[] };

/** The kebab-case kinds an event trigger can be (engine `TriggerSpec`). */
export type TriggerKind =
  | "work-transition"
  | "observation-new"
  | "drift-proposed"
  | "forge-pr-checks"
  | "api";

/** A PR check status a `forge-pr-checks` trigger fires on (engine `ForgeCheckStatus`). */
export type ForgeCheckStatus = "any" | "green" | "red";

/**
 * One event trigger a task listens on (engine `AgentTaskTrigger` + `TriggerSpec`).
 * Tagged by `kind`; the per-kind filter fields sit alongside it, and
 * `enabled` arms or disarms it without losing the filter.
 */
export type AgentTaskTrigger = { enabled: boolean } & (
  | {
      kind: "work-transition";
      to_state: string;
      project?: string | null;
      item_kind?: string | null;
      label?: string | null;
      work_item?: string | null;
    }
  | {
      kind: "observation-new";
      observation_kind: string;
      project?: string | null;
    }
  | { kind: "drift-proposed"; project?: string | null }
  | {
      kind: "forge-pr-checks";
      status?: ForgeCheckStatus;
      work_item?: string | null;
    }
  | { kind: "api" }
);

/** Why a run started, when a trigger fired it (engine `RunTriggerDetail`). */
export interface RunTriggerDetail {
  trigger_kind: string;
  event_kind?: string;
  event_id?: string;
  event_seq?: number;
  description: string;
}

/** One thing a run reported about itself (engine `AgentTaskFinding`). */
export interface AgentTaskFinding {
  at: string;
  text: string;
  source: string;
}

/** One choice a gate offers (engine `gates::GateOption`). */
export interface AgentTaskGateOption {
  label: string;
  input?: string;
  approve?: boolean;
}

/** A declared approval point on a task (engine `gates::GateSpec`). */
export interface AgentTaskGateSpec {
  id?: string;
  question: string;
  options: AgentTaskGateOption[];
  timeout_ms?: number | null;
}

/**
 * A gate instance on a run (engine `gates::GateRecord`). `state` is the
 * flattened tag: `open` while held, `answered` once a person or the audited
 * bypass chose an option, `blocked` when it failed closed. `interrupted !=
 * approved` — a blocked gate is never an approval.
 */
export interface AgentTaskGate {
  id: string;
  question: string;
  options: AgentTaskGateOption[];
  state: "open" | "answered" | "blocked";
  opened_at: string;
  resolved_at: string | null;
  // Present only on `answered`.
  option_index?: number;
  option_label?: string;
  approved?: boolean;
  actor?: string;
  auto?: boolean;
  // Present only on `blocked`.
  reason?: string;
}

/** The typed verdict of a finished run (engine `AgentTaskRunOutcome`). */
export type AgentTaskRunOutcome =
  "succeeded" | "failed" | "partially-succeeded" | "skipped" | "blocked";

/** Files/insertions/deletions a run left on its bound branch. */
export interface AgentTaskDiffStat {
  files: number;
  insertions: number;
  deletions: number;
}

/** What a run cost, when the CLI reported usage. */
export interface AgentTaskRunCost {
  total_usd?: number;
  input_tokens?: number;
  output_tokens?: number;
}

/**
 * The durable conclusion a run leaves behind (engine `AgentTaskRunConclusion`):
 * the typed outcome plus how long it ran, what it exited with, how many
 * schema re-prompts it took, the final sha of the bound branch and what it
 * changed there, and the parsed cost when the CLI reported one.
 */
export interface AgentTaskRunConclusion {
  started: string;
  finished: string;
  duration_ms: number;
  outcome: AgentTaskRunOutcome;
  exit_code: number | null;
  retries: number;
  branch?: string;
  final_sha?: string;
  base_sha?: string;
  diffstat?: AgentTaskDiffStat;
  cost?: AgentTaskRunCost;
  findings: AgentTaskFinding[];
}

export interface AgentTaskRun {
  id: string;
  task_id: string;
  started_at: string;
  trigger: AgentTaskRunTrigger;
  // Why the run started, when a trigger fired it (event/api runs only).
  trigger_detail?: RunTriggerDetail;
  session_id: string;
  session_name: string;
  prompt_file: string;
  context_file: string;
  status: "running" | "completed" | "errored";
  completed_at: string | null;
  exit_code: number | null;
  summary: string | null;
  findings: AgentTaskFinding[];
  gates?: AgentTaskGate[];
  // The typed verdict and durable conclusion, present once the run ends.
  outcome?: AgentTaskRunOutcome;
  conclusion?: AgentTaskRunConclusion;
  // Schema-validation bookkeeping: re-prompts spent and whether the
  // findings ultimately validated. `schema_ok` is absent when no schema was set.
  retries?: number;
  schema_ok?: boolean;
  branch?: string;
  base_sha?: string;
}

export interface AgentTask {
  id: string;
  name: string;
  prompt: string;
  schedule: AgentTaskSchedule;
  // Event triggers this task listens on, and how many runs may be in
  // flight at once (defaults to 1).
  triggers?: AgentTaskTrigger[];
  concurrency: number;
  status: AgentTaskStatus;
  command: string[] | null;
  cwd: string | null;
  env: [string, string][];
  context: string | null;
  vogt_project: string | null;
  vogt_work_item: string | null;
  gates?: AgentTaskGateSpec[];
  auto_approve?: boolean;
  // An optional JSON Schema the findings block must satisfy, where the
  // block lives when it is a file, and the re-prompt budget before a mismatch
  // is recorded `partially-succeeded`. `branch` names the bound branch a run's
  // conclusion reports against.
  output_schema?: unknown | null;
  output_file?: string | null;
  output_schema_max_retries?: number;
  branch?: string | null;
  notify_on_start: boolean;
  notify_on_phrase: string | null;
  auto_retry_on_rate_limit: boolean;
  next_run: string | null;
  last_run: string | null;
  run_count: number;
  runs: AgentTaskRun[];
  created_at: string;
  updated_at: string;
}

export interface AgentTaskUpsertRequest {
  name: string;
  prompt: string;
  schedule: AgentTaskSchedule;
  triggers?: AgentTaskTrigger[];
  concurrency?: number;
  command?: string[] | null;
  cwd?: string | null;
  env?: [string, string][];
  context?: string | null;
  vogt_project?: string | null;
  vogt_work_item?: string | null;
  gates?: AgentTaskGateSpec[];
  auto_approve?: boolean;
  output_schema?: unknown | null;
  output_file?: string | null;
  output_schema_max_retries?: number;
  branch?: string | null;
  enabled?: boolean;
  notify_on_start?: boolean;
  notify_on_phrase?: string | null;
  auto_retry_on_rate_limit?: boolean;
}

export const api = {
  listSessions: async (
    signal?: AbortSignal,
    includeHidden = false,
  ): Promise<SessionList> => {
    // The rail's slim view (WI-2692): no command, economics or conversation.
    const path = includeHidden
      ? "/api/sessions?view=rail&include=hidden"
      : "/api/sessions?view=rail";
    const body = await req<SessionList | SessionSummary[]>(
      "GET",
      path,
      undefined,
      signal,
    );
    if (Array.isArray(body)) return { sessions: body, hidden_count: 0 };
    const count = body.hidden_count;
    return {
      sessions: Array.isArray(body.sessions) ? body.sessions : [],
      hidden_count: typeof count === "number" && count >= 0 ? count : 0,
    };
  },
  createSession: (s: CreateSessionRequest) =>
    req<SessionSummary>("POST", "/api/sessions", s),
  getSession: (id: string, signal?: AbortSignal, tailBytes?: number) =>
    req<SessionDetail>(
      "GET",
      // The waiting-session cards render a 12-line tail; asking for a bounded
      // tail_bytes avoids fetching and base64-decoding up to 4 MiB.
      tailBytes
        ? `/api/sessions/${id}?tail_bytes=${tailBytes}`
        : `/api/sessions/${id}`,
      undefined,
      signal,
      "detail",
    ),
  renameSession: (id: string, name: string) =>
    req<OkResponse>("PATCH", `/api/sessions/${id}`, { name }),
  killSession: (id: string) =>
    req<StopResponse>("POST", `/api/sessions/${id}/kill`),
  /** The engine's own hibernation routes; see `sessionHibernation.ts`, which
   *  prefers vogt-core's audited operations and falls back to these only
   *  when there is no core. */
  hibernateSession: (id: string, reason?: string) =>
    req<SessionSummary>(
      "POST",
      `/api/sessions/${id}/hibernate`,
      { reason },
      undefined,
      "long",
    ),
  wakeSession: (id: string) =>
    req<SessionSummary>(
      "POST",
      `/api/sessions/${id}/wake`,
      {},
      undefined,
      "long",
    ),
  keepSessionAwake: (id: string, keepAwake: boolean) =>
    req<SessionSummary>("POST", `/api/sessions/${id}/keep-awake`, {
      keep_awake: keepAwake,
    }),
  setSessionRole: (id: string, role: SessionRole) =>
    req<SessionSummary>("POST", `/api/sessions/${id}/role`, { role }),
  setSessionWorkItem: (id: string, workItem: string | null) =>
    req<SessionSummary>("POST", `/api/sessions/${id}/work-item`, {
      work_item: workItem,
    }),
  deleteSession: (id: string) =>
    req<OkResponse>("DELETE", `/api/sessions/${id}`),
  health: (signal?: AbortSignal) =>
    req<OkResponse>("GET", "/healthz", undefined, signal, "metadata"),
  authCheck: (signal?: AbortSignal) =>
    req<AuthCheck>("GET", "/api/auth/check", undefined, signal, "auth"),

  listDir: (path = "", signal?: AbortSignal) =>
    req<FileEntry[]>(
      "GET",
      `/api/dir?path=${encodeURIComponent(path)}`,
      undefined,
      signal,
      "list",
    ),
  tree: (
    path = "",
    depth = 1,
    signal?: AbortSignal,
    sessionId?: string | null,
  ) =>
    req<TreeNode[]>(
      "GET",
      `${fileBase(sessionId)}/tree?path=${encodeURIComponent(path)}&depth=${depth}`,
      undefined,
      signal,
      "list",
    ),
  readFile: (path: string, signal?: AbortSignal, sessionId?: string | null) =>
    req<FileRead>(
      "GET",
      `${fileBase(sessionId)}/files?path=${encodeURIComponent(path)}`,
      undefined,
      signal,
      "long",
    ),
  writeFile: (
    path: string,
    content: string,
    create_parents = false,
    if_match?: string,
    sessionId?: string | null,
  ) =>
    req<WriteFileResponse>("PUT", `${fileBase(sessionId)}/files`, {
      path,
      content,
      create_parents,
      // Only sent when the caller has a baseline to guard against: absent
      // preserves the server's last-writer-wins behaviour (new files, uploads).
      ...(if_match ? { if_match } : {}),
    }),
  /**
   * Streaming upload. The file is sent as the raw request body (no base64, no
   * JSON envelope), so neither the browser nor the engine buffers the whole
   * thing in memory — large files upload at a fixed, small memory cost. Used
   * by the file browser's upload; small text writes still use `writeFile`.
   */
  uploadFile: async (
    path: string,
    file: Blob,
    create_parents = false,
    sessionId?: string | null,
  ): Promise<WriteFileResponse> => {
    const params = new URLSearchParams({ path });
    if (create_parents) params.set("create_parents", "true");
    const res = await runtimeTransport().request(
      `${getBase()}${fileBase(sessionId)}/files/upload?${params.toString()}`,
      {
        method: "PUT",
        headers: authHeaders({ "Content-Type": "application/octet-stream" }),
        body: file,
      },
    );
    const text = await res.text();
    if (!res.ok) throw refused(res.status, text);
    invalidate();
    return text
      ? (JSON.parse(text) as WriteFileResponse)
      : { ok: true, bytes: 0, hash: "", mtime: 0 };
  },
  fileOp: (request: FileOpRequest, sessionId?: string | null) =>
    req<FileOpResponse>("POST", `${fileBase(sessionId)}/files/op`, request),
  downloadFile: async (
    path: string,
    sessionId?: string | null,
  ): Promise<void> => {
    const url = `${getBase()}${fileBase(sessionId)}/files/download?path=${encodeURIComponent(path)}`;
    const tok = getToken();
    const res = await runtimeTransport().request(url, {
      headers: tok ? { Authorization: `Bearer ${tok}` } : {},
    });
    if (!res.ok) throw refused(res.status, await res.text());
    const blob = await res.blob();
    const objUrl = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = objUrl;
    a.download = path.split("/").pop() || "download";
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    URL.revokeObjectURL(objUrl);
  },
  search: (q: string, path = "", signal?: AbortSignal) =>
    req<SearchHit[]>(
      "GET",
      `/api/search?q=${encodeURIComponent(q)}&path=${encodeURIComponent(path)}`,
      undefined,
      signal,
      "long",
    ),
  searchFiles: (q: string, path = "", max?: number, signal?: AbortSignal) =>
    req<FileSearchResult[]>(
      "GET",
      `/api/search/files?q=${encodeURIComponent(q)}&path=${encodeURIComponent(path)}${
        typeof max === "number" ? `&max=${max}` : ""
      }`,
      undefined,
      signal,
      "long",
    ),

  listAgentTasks: (signal?: AbortSignal) =>
    req<AgentTask[]>("GET", "/api/agent-tasks", undefined, signal),
  getAgentTask: (id: string) => req<AgentTask>("GET", `/api/agent-tasks/${id}`),
  createAgentTask: (task: AgentTaskUpsertRequest) =>
    req<AgentTask>("POST", "/api/agent-tasks", task),
  updateAgentTask: (id: string, task: Partial<AgentTaskUpsertRequest>) =>
    req<AgentTask>("PATCH", `/api/agent-tasks/${id}`, task),
  deleteAgentTask: (id: string) =>
    req<OkResponse>("DELETE", `/api/agent-tasks/${id}`),
  pauseAgentTask: (id: string) =>
    req<AgentTask>("POST", `/api/agent-tasks/${id}/pause`),
  resumeAgentTask: (id: string) =>
    req<AgentTask>("POST", `/api/agent-tasks/${id}/resume`),
  runAgentTask: (id: string) =>
    req<AgentTaskRun>("POST", `/api/agent-tasks/${id}/run`),
  /** Queue a steer for a task's in-flight run. */
  steerAgentTask: (
    id: string,
    body: {
      text: string;
      interrupt?: boolean;
      actor?: string;
      reason?: string;
    },
  ) => req<OkResponse>("POST", `/api/agent-tasks/${id}/steer`, body),
  /** Answer an open approval gate on a task's in-flight run. */
  answerAgentTaskGate: (
    id: string,
    gateId: string,
    body: { option: number; actor?: string; reason?: string },
  ) =>
    req<AgentTaskGate>(
      "POST",
      `/api/agent-tasks/${id}/gates/${gateId}/answer`,
      body,
    ),
  cleanupAgentTaskArtifacts: (keepLatestRunsPerTask: number) =>
    req<{
      removed_task_dir_count: number;
      removed_prompt_file_count: number;
      removed_context_file_count: number;
      removed_bytes: number;
    }>("POST", "/api/agent-tasks/artifacts/cleanup", {
      keep_latest_runs_per_task: keepLatestRunsPerTask,
    }),

  listHistorySessions: (limit = 50, offset = 0, signal?: AbortSignal) =>
    req<HistorySessionMetadata[]>(
      "GET",
      `/api/history/sessions?limit=${limit}&offset=${offset}`,
      undefined,
      signal,
      "list",
    ),
  searchHistory: (
    query: string,
    limit = 20,
    includeLive = true,
    signal?: AbortSignal,
  ) =>
    req<HistorySearchResult[]>(
      "GET",
      `/api/history/search?q=${encodeURIComponent(query)}&limit=${limit}&include_live=${includeLive}`,
      undefined,
      signal,
      "long",
    ),
  getHistorySession: (id: string, signal?: AbortSignal) =>
    req<HistorySessionMetadata>(
      "GET",
      `/api/history/${id}`,
      undefined,
      signal,
      "detail",
    ),
  getHistorySessionLog: (
    id: string,
    tailBytes = 64 * 1024,
    signal?: AbortSignal,
  ) =>
    req<HistoryLogPreview>(
      "GET",
      `/api/history/${id}/log?tail_bytes=${tailBytes}`,
      undefined,
      signal,
      "long",
    ),
  deleteHistorySession: (id: string) =>
    req<OkResponse>("DELETE", `/api/history/${id}`),
  cleanupHistorySessions: (retentionDays: number) =>
    req<{ ok: boolean; removed_sessions: number; retention_days: number }>(
      "POST",
      "/api/history/cleanup",
      { retention_days: retentionDays },
    ),
  downloadHistorySession: async (id: string): Promise<void> => {
    const url = `${getBase()}/api/history/${id}/download`;
    const tok = getToken();
    const res = await runtimeTransport().request(url, {
      headers: tok ? { Authorization: `Bearer ${tok}` } : {},
    });
    if (!res.ok) throw refused(res.status, await res.text());
    const blob = await res.blob();
    const disposition = res.headers.get("content-disposition") ?? "";
    const match = disposition.match(/filename=\"([^\"]+)\"/i);
    const filename = match?.[1] || `${id}.log`;
    const objUrl = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = objUrl;
    a.download = filename;
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    URL.revokeObjectURL(objUrl);
  },

  gitStatus: (repo = "") =>
    req<GitStatusResp>(
      "GET",
      `/api/git/status?repo=${encodeURIComponent(repo)}`,
    ),
  gitLog: (repo = "", n = 50) =>
    req<GitLogEntry[]>(
      "GET",
      `/api/git/log?repo=${encodeURIComponent(repo)}&n=${n}`,
    ),
  gitBranch: (repo = "") =>
    req<GitBranch>("GET", `/api/git/branch?repo=${encodeURIComponent(repo)}`),
  gitDiff: (repo: string, path: string, staged = false) =>
    req<GitDiffResp>(
      "GET",
      `/api/git/diff?repo=${encodeURIComponent(repo)}&path=${encodeURIComponent(path)}&staged=${staged}`,
    ),
  gitOp: (request: GitOpRequest) =>
    req<GitOpResponse>("POST", "/api/git/op", request),

  // Public — no token required.
  publicConfig: (signal?: AbortSignal) =>
    cachedRead(
      cacheKey(cacheIdentity(getBase(), getToken()), "api.config"),
      (requestSignal) =>
        fetchWithRetry(
          `${getBase()}/api/config`,
          { signal: requestSignal },
          {
            deadlineMs: DEADLINE_MS.metadata,
          },
        ).then((r) => r.json() as Promise<PublicConfig>),
      PUBLIC_CONFIG_POLICY,
      signal,
    ),
  operationalStatus: (signal?: AbortSignal) =>
    req<OperationalStatus>("GET", "/api/status", undefined, signal, "metadata"),
  /** The runtime-pinned agent CLIs; `upstream` also asks npm's latest. */
  agentClis: (upstream = false, signal?: AbortSignal) =>
    req<AgentCliReport>(
      "GET",
      `/api/agent-clis${upstream ? "?upstream=true" : ""}`,
      undefined,
      signal,
      upstream ? "long" : "metadata",
    ),
  /** Make `version` of `tool` the one new sessions run; the report after. */
  updateAgentCli: (tool: string, version: string) =>
    req<AgentCliReport>(
      "POST",
      `/api/agent-clis/${encodeURIComponent(tool)}`,
      { version },
      undefined,
      "install",
    ),

  guiLaunch: (command: string[], via_sway = true) =>
    req<GuiProc>("POST", "/api/gui/launch", { command, via_sway }),
  guiProcesses: () => req<GuiProc[]>("GET", "/api/gui/processes"),
  guiKill: (pid: number) =>
    req<{ ok: boolean }>("POST", `/api/gui/kill?pid=${pid}`),

  listPushSubscriptions: () =>
    req<PushSubscriptionEntry[]>("GET", "/api/push/list"),
  updatePushSubscription: (
    id: string,
    update: {
      label?: string | null;
      clear_label?: boolean;
      prefs?: PushPreferences;
    },
  ) =>
    req<{
      ok: boolean;
      id: string;
      label: string | null;
      prefs: PushPreferences;
    }>("POST", "/api/push/update", { id, ...update }),
  pushTest: (title = "Vogt test", body = "Push notifications are working.") =>
    req<{ ok: number; fail: number; queued: number }>(
      "POST",
      "/api/push/test",
      { title, body },
    ),
  flushPushDigests: () =>
    req<{ ok: number; fail: number; queued: number }>(
      "POST",
      "/api/push/flush-digests",
    ),

  // `profile` names which configured backend runs this turn. Omitted
  // means the deployment's default, which is what every caller sent before
  // profiles existed.
  // `signal` lets the composer cancel a slow turn (the Stop button): aborting
  // the fetch tears the request down cleanly, and the engine treats the
  // dropped connection as a benign cancellation rather than a failure.
  assistantMessage: (
    text: string,
    profile?: string,
    signal?: AbortSignal,
    utterance?: string,
  ) =>
    req<AssistantReply>(
      "POST",
      "/api/assistant/message",
      {
        text,
        ...(profile ? { profile } : {}),
        ...(utterance !== undefined ? { utterance } : {}),
      },
      signal,
    ),
  assistantAction: (id: string, approve: boolean) =>
    req<AssistantReply>("POST", `/api/assistant/actions/${id}`, { approve }),
  assistantReplaceReason: (id: string, reason: string) =>
    req<AssistantReasonPreview>("PATCH", `/api/assistant/actions/${id}`, {
      reason,
    }),
  assistantHistory: () =>
    req<AssistantHistory>("GET", "/api/assistant/history"),
  assistantReset: () => req<OkResponse>("POST", "/api/assistant/reset"),
  /**
   * Server-side STT: upload captured audio, get text back. Used by a
   * client with no on-device recognizer. Throws `ApiError` with `status: 404`
   * when the route is unconfigured, which the caller reads as "fall back"
   * — audio is proxied, never stored.
   */
  assistantStt: async (
    audio: Blob,
    signal?: AbortSignal,
    prompt?: string,
  ): Promise<{ text: string }> => {
    const form = new FormData();
    // The engine forwards the first file-bearing field regardless of name; the
    // filename's extension hints the provider at the container.
    form.append("file", audio, "take.webm");
    // An optional vocabulary bias — project and session names the transcriber
    // has never heard — forwarded to the backend as `prompt`. Omitted when
    // empty so the request is byte-for-byte the old one.
    if (prompt && prompt.trim()) form.append("prompt", prompt.trim());
    const res = await runtimeTransport().request(
      `${getBase()}/api/assistant/stt`,
      {
        method: "POST",
        headers: authHeaders(),
        body: form,
        signal,
      },
    );
    const text = await res.text();
    if (!res.ok) throw refused(res.status, text);
    return text ? (JSON.parse(text) as { text: string }) : { text: "" };
  },
  /**
   * Server-side TTS: send reply text, get an audio blob to play. Used
   * by a client with no on-device synthesis. Throws `ApiError` with
   * `status: 404` when unconfigured, so the caller falls back.
   */
  assistantTts: async (text: string, signal?: AbortSignal): Promise<Blob> => {
    const res = await runtimeTransport().request(
      `${getBase()}/api/assistant/tts`,
      {
        method: "POST",
        headers: authHeaders({ "Content-Type": "application/json" }),
        body: JSON.stringify({ text }),
        signal,
      },
    );
    if (!res.ok) throw refused(res.status, await res.text());
    return res.blob();
  },
  sessionInput: (id: string, text: string, submit = false) =>
    req<OkResponse>("POST", `/api/sessions/${id}/input`, { text, submit }),
  /**
   * Client diagnostics: a small batch of structured events for the engine's
   * log stream (see `diag.ts`). `keepalive` so a flush on page hide survives
   * the page; the engine answers 204 and stores nothing.
   */
  clientLog: async (
    events: { t: number; event: string; fields: Record<string, unknown> }[],
  ): Promise<void> => {
    const res = await runtimeTransport().request(
      `${getBase()}/api/client-log`,
      {
        method: "POST",
        headers: authHeaders({ "Content-Type": "application/json" }),
        body: JSON.stringify({ events }),
        keepalive: true,
      },
    );
    if (!res.ok) throw refused(res.status, await res.text());
  },

  /**
   * A terminal performance trace uploaded by "Send diagnostics" (WI-4950):
   * sizes and timings only, stored per session on the engine and capped.
   */
  clientDiag: async (upload: unknown): Promise<void> => {
    const res = await runtimeTransport().request(
      `${getBase()}/api/client-diag`,
      {
        method: "POST",
        headers: authHeaders({ "Content-Type": "application/json" }),
        body: JSON.stringify(upload),
      },
    );
    if (!res.ok) throw refused(res.status, await res.text());
  },

  getBase: () => getBase(),
  getToken: () => getToken(),
};

export interface SessionTemplate {
  name: string;
  description: string;
  command: string[] | null;
  cwd: string | null;
  env: [string, string][];
  default_name?: string | null;
  match_repo_names?: string[];
  match_path_prefixes?: string[];
  tags?: string[];
}

export interface PublicConfig {
  gui_stream_url: string | null;
  /** Server-owned proof that the configured stream is safe to advertise. */
  gui_stream_available?: boolean;
  version: string;
  product_version?: string;
  source_ref?: string;
  source_sha?: string;
  /** The git commit the engine was built from; `source_sha` is the changeset id on a graft line. */
  git_sha?: string;
  release_url?: string | null;
  /** Build-time feature availability, e.g. `{ selkies: "1.6.2" | null }`. */
  features?: Record<string, string | null | undefined>;
  session_templates?: SessionTemplate[];
  /** True when the server has an assistant backend key provisioned. */
  assistant_enabled?: boolean;
  /**
   * Whether the server-side speech routes are configured. A client
   * with no on-device recognizer/synthesis uses them as its speech path, and
   * these flags let it choose that path by capability rather than by provoking
   * a 404. Presence only — never a key or a base URL.
   */
  assistant_stt_enabled?: boolean;
  assistant_tts_enabled?: boolean;
  /**
   * A live call (`/api/assistant/call`) can be placed: the assistant, STT and
   * TTS are all configured and calls are not turned off. Absent from an
   * older engine, which reads as false.
   */
  assistant_call_enabled?: boolean;
  /**
   * Whether this front door has a vogt-core behind it, and where its surfaces
   * are mounted. Presence only — never a token. Read before offering a Vogt
   * tab: one that opens and then reports an outage is a worse answer than no
   * tab at all.
   */
  vogt?: {
    configured: boolean;
    api_prefix?: string;
    mcp_prefix?: string;
  };
  assistant_model?: string | null;
  /**
   * The provider profiles a request may name. A name and the model
   * that name runs, and nothing else: the key would be spendable and the base
   * URL is an exposure value, so neither is advertised.
   */
  assistant_profiles?: { name: string; model: string; default: boolean }[];
  /**
   * Quick chats (WI-1097): the drivers this engine can run a chat with and
   * the models each offers. Absent when chats are off, so the Chat button
   * is hidden rather than opening onto a 404.
   */
  chat?: ChatConfigInfo;
}

export interface AssistantTranscriptEntry {
  role: "user" | "assistant";
  text: string;
  tool_trace?: string[];
  created_at?: string;
  session_refs?: { id: string; name: string; activity: ActivityState }[];
  actions?: { kind: "open-session"; session_id: string; label: string }[];
  /** The reply was cut off by the listener speaking over it during a call. */
  interrupted?: boolean;
}

/** Keystrokes the assistant wants to type into a terminal. */
export interface AssistantSendInputAction {
  kind: "send_input";
  id: string;
  session_id: string;
  session_name: string;
  text: string;
  submit: boolean;
}

/**
 * A Vogt write the assistant wants to make. `reason` is what Vogt records in
 * its audit log, so it is approved as deliberately as the payload is.
 */
export interface AssistantVogtWriteAction {
  kind: "vogt_write";
  id: string;
  operation: string;
  target: string;
  reason: string;
  payload: string;
  /** Approving it ends something for good (a session stop or remove). */
  destructive?: boolean;
  /**
   * The session a session write acts on, resolved by the engine. Present for
   * every session write: a card that showed only the id asked for approval
   * of an opaque string (WI-1267).
   */
  session?: AssistantSessionTarget;
  /** Other sessions the reason names: a sign the request was misheard. */
  reason_names?: string[];
}

export interface AssistantSessionTarget {
  id: string;
  name: string;
  activity: string;
  work_item?: string;
  cwd: string;
}

/** The exact card returned after a Vogt-write reason preview/update. */
export type AssistantReasonPreview = AssistantVogtWriteAction;

/**
 * Discriminated because the two effectors have nothing in common but the gate:
 * a card that renders one as the other would ask for approval of the wrong
 * thing.
 */
export type AssistantPendingAction =
  AssistantSendInputAction | AssistantVogtWriteAction;

export interface AssistantReply {
  reply: string | null;
  pending_action?: AssistantPendingAction;
  tool_trace?: string[];
  created_at?: string;
  session_refs?: { id: string; name: string; activity: ActivityState }[];
  actions?: { kind: "open-session"; session_id: string; label: string }[];
  /** The turn was cut short; `reply` is what had been said by then. */
  interrupted?: boolean;
}

export interface AssistantHistory {
  transcript: AssistantTranscriptEntry[];
  pending_action?: AssistantPendingAction;
}

export interface OperationalStatus {
  version: string;
  product_version?: string;
  source_ref?: string;
  source_sha?: string;
  /** The git commit the engine was built from; `source_sha` is the changeset id on a graft line. */
  git_sha?: string;
  release_url?: string | null;
  session_count: number;
  push_subscription_count: number;
  gui_process_count: number;
  gui_stream_configured: boolean;
  fcm_enabled: boolean;
  history: {
    enabled: boolean;
    archived_session_count: number | null;
    log_file_count: number | null;
    log_bytes: number | null;
    db_bytes: number | null;
  };
  agent_tasks: {
    task_count: number;
    prompt_task_dir_count: number;
    prompt_file_count: number;
    context_file_count: number;
    prompt_bytes: number;
    orphan_task_dir_count: number;
  };
  auth_broker: {
    auto_agent_auth: boolean;
    helper: string;
    /** Latest session launched without its credentials (secrets manager unreachable). */
    degraded_session_count?: number;
    degraded?: { session_id: string; at: string; reason: string };
  };
  storage: {
    state_dir: string;
    workspace_root: string;
  };
}

/** One runtime-pinned agent CLI as the engine reports it. */
export interface AgentCliTool {
  tool: string;
  package: string;
  binary: string;
  /** The variable that pins it at container start. */
  env_var: string;
  baked_version: string | null;
  active_version: string | null;
  source: "image" | "runtime" | "absent";
  installed_versions: string[];
  upstream_latest?: string | null;
  update_available?: boolean | null;
}

export interface AgentCliReport {
  root: string;
  installer_present: boolean;
  tools: AgentCliTool[];
}

export interface AuthCheck {
  ok: boolean;
  version: string;
  product_version?: string;
  storage: { state_dir: string; workspace_root: string };
  /** Who the front door decided the caller is; absent on older engines. */
  identity?: { name: string; scopes: string[]; capabilities: string[] };
}

export interface GuiProc {
  pid: number;
  command: string[];
  launched_at: string;
}

export type GitStatusKind =
  "untracked" | "modified" | "staged" | "conflicted" | "renamed" | "deleted";

export interface GitStatusEntry {
  path: string;
  index: string;
  worktree: string;
  kind: GitStatusKind;
}

export interface GitStatusResp {
  repo: string;
  is_repo?: boolean;
  branch: string;
  ahead: number;
  behind: number;
  entries: GitStatusEntry[];
}

export interface GitLogEntry {
  hash: string;
  short: string;
  author: string;
  date: string;
  subject: string;
}

export interface GitBranch {
  current: string;
  all: string[];
}

export interface GitDiffResp {
  path: string;
  current: string;
  head: string;
}

/**
 * Subscribe to server-wide events via SSE. Returns an unsubscribe function.
 *
 * Uses fetch + ReadableStream rather than the native EventSource so the
 * Authorization header can be sent (EventSource has no header support).
 */
export interface EventStreamHooks {
  /** The stream is established: the response was accepted and has a body. */
  onOpen?: () => void;
  /**
   * A complete frame arrived — an event, or one of the server's `:ka`
   * keep-alive comments (every 15s, `events_stream` in the engine). Comments
   * carry no data and never reach `onEvent`; this is the only way a client
   * can tell a quiet, healthy stream from a dead one.
   */
  onHeartbeat?: () => void;
}

export function subscribeEvents(
  onEvent: (ev: ServerEvent) => void,
  onError?: (e: Event) => void,
  hooks: EventStreamHooks = {},
): () => void {
  if (isDemoMode()) {
    const candidate = runtimeTransport() as {
      subscribe?: (listener: (event: ServerEvent) => void) => () => void;
    };
    if (candidate.subscribe) {
      const unsubscribe = candidate.subscribe(onEvent);
      hooks.onOpen?.();
      return unsubscribe;
    }
  }
  let cancelled = false;
  const controller = new AbortController();

  (async () => {
    try {
      const res = await runtimeTransport().request(`${getBase()}/api/events`, {
        headers: authHeaders({ Accept: "text/event-stream" }),
        signal: controller.signal,
        // Kept out of the HTTP cache. The engine answers `no-cache`, which a
        // cache may still store, and Firefox holds a second GET for the same
        // URL behind the entry the first is still writing — so a second tab
        // (or window) on the same profile never got its headers while the
        // first tab's stream was open, and every wake tore that pending
        // connect down and started another (WI-2324).
        cache: "no-store",
      });
      // A 401 on the stream alone must not sign the reader out (WI-2708).
      // It joins the shared `/api/auth/check` re-check; only that check's
      // own 401 ends the session. Any other answer, including a dead
      // socket, leaves the credential and lets the stream reconnect.
      if (!res.ok || !res.body) {
        if (res.status === 401) {
          // Re-check, and publish only if that check also returns 401.
          // Publishing the stream's own status would sign out immediately.
          void import("./authRecheck").then(
            async ({ resolveAuthRejection }) => {
              const confirmed = await resolveAuthRejection(
                { status: 401, detail: "the event stream was refused" },
                { fromStream: true },
              );
              if (confirmed)
                reportAuthResponse(confirmed.status, confirmed.detail, true);
            },
          );
        } else if (!res.ok) {
          reportAuthResponse(res.status, "the event stream was refused");
        }
        throw new Error(`SSE failed: ${res.status}`);
      }
      if (cancelled) return;
      hooks.onOpen?.();
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buf = "";
      while (!cancelled) {
        const { value, done } = await reader.read();
        // A server that closes the stream — a restart, a proxy's idle
        // timeout, a network drop the body ends cleanly on — used to break
        // out of this loop and return, which reported nothing: the store
        // still believed it was connected, no reconnect was ever scheduled,
        // and every surface that re-reads on `vogt-changed` went quiet while
        // looking live. That is exactly the liveness rule's "a lost stream shall be
        // indicated and shall reconcile on reconnect", so an end is a
        // failure here and goes out through the same path a failed connect
        // does. An end caused by *this* client unsubscribing is caught by
        // the `cancelled` guard below, as an abort already was.
        if (done) throw new Error("the event stream ended");
        buf += decoder.decode(value, { stream: true });
        let idx;
        while ((idx = buf.indexOf("\n\n")) !== -1) {
          const frame = buf.slice(0, idx);
          buf = buf.slice(idx + 2);
          hooks.onHeartbeat?.();
          const lines = frame.split("\n");
          let data = "";
          for (const line of lines) {
            if (line.startsWith("data:")) data += line.slice(5).trimStart();
          }
          if (!data) continue;
          try {
            onEvent(JSON.parse(data) as ServerEvent);
          } catch {
            /* ignore malformed frames */
          }
        }
      }
    } catch (e) {
      if (!cancelled && onError) onError(e as Event);
    }
  })();

  return () => {
    cancelled = true;
    controller.abort();
  };
}

/**
 * Open a WebSocket attached to a session. The bearer token is sent as the
 * first text frame after `open` (`{"type":"auth","token":"..."}`) — browsers
 * can't set Authorization on a WS handshake, and we don't want the token
 * leaking into proxy/access logs via the query string.
 */
export function openAttach(id: string, resumeFrom?: number): RuntimeSocket {
  const base = getBase() || `${location.protocol}//${location.host}`;
  const wsBase = base.replace(/^http/, "ws");
  const ws = runtimeTransport().openSocket(
    `${wsBase}/api/sessions/${id}/attach`,
  );
  ws.binaryType = "arraybuffer";
  const tok = getToken();
  ws.addEventListener(
    "open",
    () => {
      ws.send(
        JSON.stringify({
          type: "auth",
          token: tok,
          // The tail budget is sent on EVERY attach, warm or cold (F1). It bounds
          // the server's reply on all three paths: a cold snapshot, a warm delta
          // whose cursor aged out of the ring, and a warm delta that is simply
          // larger than the budget — all capped to a ground-state tail the same
          // size the cache-restore path enforces, so no attach ever ships and
          // replays the whole scrollback ring. A warm delta that fits the budget
          // is still returned byte-exact (reset:false).
          snapshot_tail_bytes: REPLAY_TAIL_MAX_BYTES,
          ...(resumeFrom === undefined ? {} : { resume_from: resumeFrom }),
          // WI-4950: with the perf trace on, ask for the engine send time of each
          // output frame so the trace can split network from client delay.
          ...(traceEnabled() ? { stamps: true } : {}),
        }),
      );
    },
    { once: true },
  );
  return ws;
}

// ── Quick chats (WI-1097) ───────────────────────────────────────────────────

export interface ChatModel {
  id: string;
  label: string;
}

export interface ChatConfigInfo {
  drivers: { name: string; label: string; models: ChatModel[] }[];
}

export type ChatState = "idle" | "running" | "awaiting-approval";

export interface ChatSummary {
  id: string;
  title: string;
  driver: string;
  model: string | null;
  creator: string;
  created_at: string;
  updated_at: string;
  archived: boolean;
  work_item?: string | null;
  promoted_session?: string | null;
  state: ChatState;
  live: boolean;
  message_count: number;
  preview?: string | null;
}

export type ChatEntryKind =
  | "user"
  | "assistant"
  | "tool-call"
  | "tool-result"
  | "notice"
  | "error"
  | "approval";

export interface ChatEntry {
  seq: number;
  at: string;
  kind: ChatEntryKind;
  text: string;
  tool_name?: string | null;
  tool_use_id?: string | null;
  is_error?: boolean;
  retryable?: boolean;
  by?: string | null;
}

export interface ChatApproval {
  id: string;
  tool_name: string;
  summary: string;
  source: "gate" | "driver" | string;
  status: "pending" | "allowed" | "denied" | "expired" | string;
  requested_at: string;
  expires_at: string;
  decided_by?: string | null;
}

export interface ChatDetail extends ChatSummary {
  entries: ChatEntry[];
  approvals: ChatApproval[];
}

export interface ChatSendResult {
  chat: ChatSummary;
  entries: ChatEntry[];
  finished: boolean;
}

export type ChatEvent =
  | { type: "entry"; entry: ChatEntry }
  | { type: "progress"; tool_name?: string | null; text: string }
  | { type: "approval"; approval: ChatApproval }
  | { type: "chat"; chat: ChatSummary }
  | { type: "lagged"; skipped: number };

const chatPath = (id: string) => `/api/chats/${encodeURIComponent(id)}`;

export const chatApi = {
  list: (
    opts: { q?: string; archived?: "true" | "false" | "all" } = {},
    signal?: AbortSignal,
  ) => {
    const query = new URLSearchParams({ archived: opts.archived ?? "false" });
    if (opts.q?.trim()) query.set("q", opts.q.trim());
    return req<ChatSummary[]>("GET", `/api/chats?${query}`, undefined, signal);
  },
  get: (id: string, signal?: AbortSignal) =>
    req<ChatDetail>("GET", chatPath(id), undefined, signal, "detail"),
  create: (body: {
    model?: string | null;
    message?: string;
    title?: string;
    work_item?: string;
  }) => req<ChatSendResult>("POST", "/api/chats", body, undefined, "long"),
  send: (id: string, text: string) =>
    req<ChatSendResult>(
      "POST",
      `${chatPath(id)}/messages`,
      { text },
      undefined,
      "long",
    ),
  decide: (id: string, approvalId: string, allow: boolean, message?: string) =>
    req<ChatApproval>(
      "POST",
      `${chatPath(id)}/approvals/${encodeURIComponent(approvalId)}`,
      { allow, ...(message ? { message } : {}) },
    ),
  setModel: (id: string, model: string) =>
    req<ChatSummary>("POST", `${chatPath(id)}/model`, { model }),
  interrupt: (id: string) =>
    req<ChatSummary>("POST", `${chatPath(id)}/interrupt`, {}),
  archive: (id: string, archived: boolean) =>
    req<ChatSummary>("POST", `${chatPath(id)}/archive`, { archived }),
  promote: (id: string, body: { cwd?: string; name?: string } = {}) =>
    req<{ chat: ChatSummary; session: SessionSummary }>(
      "POST",
      `${chatPath(id)}/promote`,
      body,
      undefined,
      "long",
    ),
};

/**
 * Follow one chat's live events (`GET /api/chats/{id}/events`). The stream
 * ending or failing is reported through `onDrop`, and the caller re-reads
 * the chat and reconnects: a gap in a stream is never trusted as "nothing
 * happened".
 */
export function subscribeChat(
  id: string,
  onEvent: (event: ChatEvent) => void,
  onDrop: (error: unknown) => void,
): () => void {
  let cancelled = false;
  const controller = new AbortController();
  (async () => {
    try {
      const res = await runtimeTransport().request(
        `${getBase()}${chatPath(id)}/events`,
        {
          headers: authHeaders({ Accept: "text/event-stream" }),
          signal: controller.signal,
        },
      );
      if (!res.ok || !res.body) {
        if (!res.ok)
          reportAuthResponse(res.status, "the chat stream was refused");
        throw new Error(`chat stream failed: ${res.status}`);
      }
      const reader = res.body.getReader();
      const decoder = new TextDecoder();
      let buf = "";
      while (!cancelled) {
        const { value, done } = await reader.read();
        if (done) throw new Error("the chat stream ended");
        buf += decoder.decode(value, { stream: true });
        let idx;
        while ((idx = buf.indexOf("\n\n")) !== -1) {
          const frame = buf.slice(0, idx);
          buf = buf.slice(idx + 2);
          let data = "";
          for (const line of frame.split("\n")) {
            if (line.startsWith("data:")) data += line.slice(5).trimStart();
          }
          if (!data) continue;
          try {
            onEvent(JSON.parse(data) as ChatEvent);
          } catch {
            /* ignore malformed frames */
          }
        }
      }
    } catch (e) {
      if (!cancelled) onDrop(e);
    }
  })();
  return () => {
    cancelled = true;
    controller.abort();
  };
}
