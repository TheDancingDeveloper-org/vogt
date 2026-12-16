// The Vogt half of the product, as the PWA sees it.
//
// Everything here goes through the front door: the engine holds the only
// published port and proxies `/api/vogt/...` to vogt-core, injecting the core
// token paired with this client's front-door token. The browser
// therefore holds one credential, the same one `api.ts` already uses, and
// never sees a core token.
//
// Two rules this module exists to keep, both checkable rather than trusted:
//
//   1. **Every path is an operation.** `ROUTES` names each one after the
//      operation in Vogt's registry that serves it, and a test in the Python
//      suite reads this file and resolves every path against that registry.
//      A view that grows its own endpoint fails the build, not the review —
//      the same rule the legacy GUI has always kept.
//   2. **A write says who asked for it.** Every mutating call takes a
//      `reason`, because Vogt refuses one without it; the GUI's job is to
//      have collected a reason the *user* typed (the write rule: a mutating
//      operation appears only through a view that collects one). `call()`
//      cannot invent one — there is no default.

import { ApiError, getBase, getToken, reportAuthResponse } from "./api";
import type { SessionRole } from "./api";
import { fetchWithRetry } from "./transport";
import { DEADLINE_MS } from "./deadlines";
import {
  cacheIdentity,
  cacheKey,
  cachedReadWithValidator,
  invalidate,
  STABLE_READ_POLICY,
  type CacheFetchResult,
} from "./swr";
import { invalidateTaxonomy } from "./taxonomyInvalidation";

/** Where the front door mounts vogt-core. */
export const VOGT_PREFIX = "/api/vogt";

/** One entry per operation the PWA reads or writes. Names match the registry. */
export const ROUTES = {
  status: "/status",
  "place.metrics": "/place/metrics",
  "project.list": "/projects",
  "project.get": "/projects/get",
  "project.brief": "/projects/brief",
  "project.import": "/projects/import",
  "project.register": "/projects",
  "forge.repos": "/forge/repos",
  "forge.account_status": "/forge/accounts",
  "forge.account_link": "/forge/accounts",
  sweep: "/sweep",
  coverage: "/coverage",
  "work.list": "/work",
  "board.list": "/board/list",
  "work.get": "/work/get",
  "work.get_many": "/work/get-many",
  "work.create": "/work",
  "work.transition": "/work/transition",
  "work.comment": "/work/comment",
  "work.update": "/work/update",
  backlog: "/backlog",
  bugs: "/bugs",
  why: "/why",
  "workflow.list": "/workflows",
  "label.list": "/labels",
  "initiative.list": "/initiatives",
  "actor.list": "/actors",
  "auth.logout": "/auth/logout",
  "auth.whoami": "/auth/whoami",
  "decision.answer": "/decisions/answer",
  "decision.withdraw": "/decisions/withdraw",
  "drift.list": "/drift",
  "drift.resolve": "/drift/resolve",
  deps: "/deps",
  "observations.list": "/observations",
  compliance: "/compliance",
  "audit.list": "/audit",
  notifications: "/notifications",
  "inbox.list": "/inbox",
  "inbox.archive": "/inbox/archive",
  "inbox.snooze": "/inbox/snooze",
  "inbox.restore": "/inbox/restore",
  "preference.get": "/preferences",
  "preference.set": "/preferences",
  suppress: "/suppressions",
  "work.adopt": "/work/adopt",
  "events.list": "/events",
  "session.list": "/sessions",
  "session.start": "/sessions",
  "session.stop": "/sessions/stop",
  "session.hibernate": "/sessions/hibernate",
  "session.wake": "/sessions/wake",
  "session.keep_awake": "/sessions/keep-awake",
  "session.set_role": "/sessions/role",
  "session.bind_work": "/sessions/work-item",
  "session.sweep": "/sessions/sweep",
  "session.answer": "/sessions/answer",
  "session.grant_decide": "/sessions/grants/decide",
  "triage.list": "/triage/threads",
  "triage.get": "/triage/threads/get",
  "triage.counts": "/triage/counts",
  "triage.approve": "/triage/threads/approve",
  "triage.reject": "/triage/threads/reject",
  "triage.mark_handled": "/triage/threads/handled",
  "triage.rerun": "/triage/threads/rerun",
  "triage.link_work": "/triage/threads/link",
  "triage.settings_get": "/triage/settings",
  "triage.settings_set": "/triage/settings",
  "triage.for_work": "/triage/by-work",
} as const;

export type VogtOperation = keyof typeof ROUTES;

/** What the front door says when vogt-core is not there. */
export class VogtUnavailable extends Error {
  constructor(
    public readonly status: number,
    message: string,
  ) {
    super(message);
  }
}

/** The `error.code` the engine's front door puts on a request it shed
 *  because it already had its cap of requests open against the core
 *  (`BUSY_CODE` in `engine/server/src/vogt_core.rs`). */
export const BUSY_CODE = "front_door_busy";

/** The front door is busy, not gone (WI-1224): it shed this request without
 *  forwarding it, and said when to ask again. `call()` has already asked
 *  again (`BUSY_RETRIES` times) by the time a caller sees this, so it means
 *  "still busy" — a transient state to show as such, never as an outage. */
export class VogtBusy extends ApiError {
  constructor(
    message: string,
    public readonly retryAfterMs: number,
  ) {
    super(503, message);
    this.name = "VogtBusy";
    this.message = "Vogt is busy right now. Try again in a moment.";
  }
}

/** How many times `call()` asks again after a shed before surfacing
 *  `VogtBusy`. Bounded, because a door that sheds is a door under load. */
export const BUSY_RETRIES = 2;
/** The wait used when a shed carries no usable `Retry-After`, and the bounds
 *  on any it does carry — a header must not park a read for minutes. */
const BUSY_DEFAULT_MS = 2_000;
const BUSY_MIN_MS = 250;
const BUSY_MAX_MS = 10_000;

/** `Retry-After` in milliseconds: delta-seconds or an HTTP date. */
export function retryAfterMs(header: string | null, now = Date.now()): number {
  let ms = BUSY_DEFAULT_MS;
  const value = header?.trim();
  if (value) {
    if (/^\d+$/.test(value)) ms = Number(value) * 1_000;
    else {
      const at = Date.parse(value);
      if (!Number.isNaN(at)) ms = at - now;
    }
  }
  return Math.min(BUSY_MAX_MS, Math.max(BUSY_MIN_MS, ms));
}

/** The wait before asking a busy door again: what it asked for, spread over
 *  [wait, 2*wait) so every request it shed in one burst does not come back
 *  in the same instant and get shed again. */
function busyBackoffMs(waitMs: number): number {
  return waitMs + Math.random() * waitMs;
}

function isShed(status: number, code: unknown): boolean {
  return status === 503 && code === BUSY_CODE;
}

function isAbsent(status: number): boolean {
  // 503: this front door has no core configured, or could not ask it. 502:
  // it has one and the core did not answer; 504: a proxy in front gave up
  // waiting for it. All mean "Vogt cannot be asked right now", which every
  // Vogt surface renders as an outage with the server's own reason rather
  // than as empty data. A shed 503 is checked first and is not one of these:
  // see `isShed`.
  return status === 502 || status === 503 || status === 504;
}

function sleep(ms: number, signal?: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const aborted = () => signal?.reason ?? new DOMException("Aborted", "AbortError");
    if (signal?.aborted) {
      reject(aborted());
      return;
    }
    const onAbort = () => {
      clearTimeout(timer);
      reject(aborted());
    };
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve();
    }, ms);
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

async function call<T>(
  operation: VogtOperation,
  params: Record<string, unknown> = {},
  method: "GET" | "POST" = "GET",
  signal?: AbortSignal,
  options: { cache?: boolean } = {},
): Promise<T> {
  const path = ROUTES[operation];
  if (!path) throw new Error(`no route for ${operation}`);

  const token = getToken();
  const headers: Record<string, string> = { Accept: "application/json" };
  if (token) headers.Authorization = `Bearer ${token}`;

  let url = `${getBase()}${VOGT_PREFIX}${path}`;
  let body: string | undefined;
  if (method === "GET") {
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value === undefined || value === null || value === "") continue;
      for (const one of Array.isArray(value) ? value : [value]) {
        query.append(key, String(one));
      }
    }
    const qs = query.toString();
    if (qs) url += `?${qs}`;
  } else {
    headers["Content-Type"] = "application/json";
    body = JSON.stringify(params);
  }

  const read = async (
    requestSignal?: AbortSignal,
    etag?: string | null,
  ): Promise<CacheFetchResult<T> | "not-modified"> => {
    const requestHeaders = { ...headers };
    if (etag) requestHeaders["If-None-Match"] = etag;
    for (let shed = 0; ; shed += 1) {
      const res = await fetchWithRetry(
        url,
        { method, headers: requestHeaders, body, signal: requestSignal },
        { deadlineMs: DEADLINE_MS[method === "GET" ? "list" : "detail"] },
      );
      if (res.status === 304) return "not-modified";
      const text = await res.text();
      if (!res.ok) {
        let message = text;
        let code: unknown;
        try {
          const parsed = JSON.parse(text);
          message = parsed?.error?.message ?? text;
          code = parsed?.error?.code;
        } catch {
          // A non-JSON body from a proxy hop; the status still carries meaning.
        }
        if (isShed(res.status, code)) {
          // The door refused before forwarding, so asking again cannot repeat
          // a write — any method may. The wire answered, so the transport has
          // already recorded a success: a shed never feeds the breaker.
          const wait = retryAfterMs(res.headers.get("retry-after"));
          if (shed >= BUSY_RETRIES) throw new VogtBusy(message, wait);
          await sleep(busyBackoffMs(wait), requestSignal);
          continue;
        }
        if (isAbsent(res.status)) throw new VogtUnavailable(res.status, message);
        // A 401 from behind the front door is the same fact as a 401 from the
        // engine's own API — the one credential the browser holds is dead — so it
        // ends the session once for the whole shell rather than becoming one
        // stranded panel per Vogt surface. Everything else, a 403 most of
        // all, stays the caller's to render: the credential is fine, and it is
        // the capability the reader needs told about.
        reportAuthResponse(res.status, message);
        throw new ApiError(res.status, message);
      }
      return {
        value: text ? (JSON.parse(text) as T) : (undefined as T),
        etag: res.headers.get("etag"),
      };
    }
  };

  if (method === "GET" && options.cache !== false && STABLE_READ_OPERATIONS.has(operation)) {
    return cachedReadWithValidator(
      cacheKey(cacheIdentity(getBase(), token), operation, params),
      (etag, requestSignal) => read(requestSignal, etag),
      STABLE_READ_POLICY,
      signal,
    );
  }
  const result = await read(signal);
  if (method !== "GET") {
    invalidate();
    if (operation === "project.register" || operation === "project.import") {
      invalidateTaxonomy("projects");
    }
  }
  if (result === "not-modified") {
    throw new Error("unexpected conditional response for uncached read");
  }
  return result.value;
}

const STABLE_READ_OPERATIONS = new Set<VogtOperation>([
  "project.list",
  "workflow.list",
  "label.list",
  "initiative.list",
  "actor.list",
]);

// -- the shapes the surfaces read ------------------------------------------
//
// Deliberately partial: each interface carries what a view renders, not
// everything the API returns. Widening one is a decision to render more.

export type TrustState = string;

export interface FreshnessSummary {
  status: "fresh" | "partial" | "never_swept" | string;
  /** The oldest sweep any of this answer's evidence came from. */
  oldest_relevant_sweep?: string | null;
  age_seconds?: number | null;
  /** Per-collector coverage: collector name to its state for this answer.
   *  A collector that did not run is *in* this map saying so — which is the
   *  difference between "nothing found" and "not collected". */
  collectors?: Record<string, string>;
  detail?: string | null;
}

/**
 * The normalized attention contract planned for the canonical Inbox.
 *
 * Inbox.tsx consumes this one server-owned projection and never falls back to
 * merging notifications, drift, or events in the browser.
 */
export interface InboxEntry {
  entry_key: string;
  source: "github" | "drift" | "ci" | "agent" | string;
  kind: string;
  occurred_at?: string | null;
  observed_at?: string | null;
  title: string;
  summary?: string | null;
  project_slug?: string | null;
  work_item_ref?: string | null;
  session_id?: string | null;
  source_subject_key?: string | null;
  source_url?: string | null;
  trust_state?: TrustState;
  freshness?: "current" | "stale" | "provisional" | "live" | "unknown" | string;
  triage_state?: "active" | "archived" | "snoozed" | string;
  snooze_until?: string | null;
  evidence_snapshot?: Record<string, unknown> | null;
  proposed_change?: Record<string, unknown> | null;
  action?: {
    kind?: "drift" | "observation" | "session" | "grant" | string;
    drift_id?: string;
    subject_key?: string;
    /** A pending grant a person approves or denies (WI-973). */
    grant_id?: string;
    /** A pending decision a person answers (WI-1321). */
    decision_id?: string;
    /** False when the engine would refuse the grant (WI-4523): no Approve. */
    approvable?: boolean;
    /** Why the engine would refuse it, when `approvable` is false. */
    refusal?: string;
  };
  /** Who caused the occurrence (resolved at collect time). Drift, CI and
   *  agent entries are the instance itself: a bot inside the org. */
  actor_login?: string | null;
  actor_kind?: "human" | "bot" | null;
  actor_relation?: "org_member" | "external" | "unknown";
}

export interface InboxSourceCoverage {
  status: "current" | "partial" | "unswept" | "unconfigured" | "failed" | string;
  count: number;
  observed_at?: string | null;
  registered?: number;
  detail?: string | null;
}

export interface InboxListResult {
  entries: InboxEntry[];
  next_cursor?: string | null;
  snapshot_at: string;
  high_water?: Record<string, string | null>;
  coverage: Record<string, InboxSourceCoverage>;
  counts?: Record<string, number>;
  github_scope?: string;
  instance_scope?: string | null;
  engine_available?: boolean;
  engine_status?: "not_configured" | "available" | "unreachable" | string;
  engine_detail?: string | null;
  /** Under `actor=external`: entries hidden because their author is unknown. */
  actor_unknown_hidden?: number;
}

/** The structured Inbox filter saved per account (`inbox.filter`). */
export interface InboxSavedFilterWire {
  sources?: string[] | null;
  actor?: "any" | "external" | "org" | "bot";
  triage_states?: ("active" | "archived" | "snoozed")[];
}

export interface PlaceMetricsResult {
  /** The badge: the count under the caller's saved Inbox filter. */
  inbox_active?: number | null;
  inbox_active_unfiltered?: number | null;
  inbox_filter?: InboxSavedFilterWire | null;
  projects_total?: number | null;
  work_total?: number | null;
  backlog_total_considered?: number | null;
  drift_present?: boolean | null;
  revision?: number;
  generated_at?: string;
}

export interface WorkItem {
  id: string;
  ref: string;
  kind: string;
  title: string;
  body?: string;
  state: string;
  priority: string;
  effort?: string | null;
  project_slug?: string | null;
  initiative_id?: string | null;
  origin?: string;
  trust_state?: TrustState;
  assignee_identity_ref?: string | null;
  labels?: string[];
  relations?: { kind: string; related_id: string }[];
  created_at: string;
  updated_at: string;
}

export interface BoardCellRequest {
  lane_key: string;
  state: string;
  cursor?: string;
}

/** The live coding sessions of one work item (`with_sessions`). `worst` is
 *  the session most in need of attention, in the core's attention words. */
export interface LiveSessions {
  count: number;
  worst: string | null;
  ids: string[];
}

/** A board card row. `live_sessions` is present only when the call asked
 *  `with_sessions`; `null` means unknown (the engine could not be asked),
 *  which is not the same as `{ count: 0 }`. Used by the board only: the
 *  shared WorkItem type is untouched. */
export type WorkListRow = WorkItem & { live_sessions?: LiveSessions | null };

export interface BoardCellPage {
  lane_key: string;
  state: string;
  items: WorkListRow[];
  total: number;
  next_cursor?: string | null;
}

export interface BoardListResult {
  cells: BoardCellPage[];
  column_totals: Record<string, number>;
  lane_totals: Record<string, number>;
  /** Declared cards the Board draws for this filter, terminal columns included. */
  total: number;
  /**
   * How many things the Backlog would consider for this same scope:
   * declared work plus open forge subjects not yet tracked as work items. The
   * Board draws only the declared cards, so this is the honest denominator the
   * surface uses to say what it is leaving out. Optional so an older server is
   * read as "no observed population known", never as zero candidates.
   */
  backlog_candidates?: number;
  /** The declared-only slice of `backlog_candidates` — the population the rail counts. */
  declared_total?: number;
  /**
   * Set for a project scope: "unlinked" is the machine-readable
   * link-or-publish CTA — the cells are empty because the project has no
   * work surface yet, not because there is nothing to do. Null/absent on
   * the global Board and on older servers.
   */
  link_state?: "linked" | "unlinked" | null;
  /**
   * Declared rows excluded because their project is unlinked (the
   * link-or-publish withdrawal); on an unlinked project scope, the open native items a
   * link or publish would migrate.
   */
  excluded_unlinked?: number;
  snapshot: string;
  snapshot_at: string;
  revision: number;
}

export interface RankedEntry {
  origin: string;
  /** Set on observed subjects: what kind of thing was seen, and where. */
  observation_kind?: string | null;
  source_url?: string | null;
  observed_at?: string | null;
  /** The work item ref an observed subject was adopted as, if it was. */
  adopted_as?: string | null;
  ref: string;
  title: string;
  kind: string;
  state: string;
  priority: string;
  project_slug?: string | null;
  trust_state?: TrustState;
  labels?: string[];
  /** Absent on a work.list search hit: that row was not ranked, so the
   *  surface shows a dash rather than a made-up score. */
  score?: number;
  updated_at: string;
  item?: WorkItem | null;
}

export interface RankedView {
  items: RankedEntry[];
  /** How many candidates were ranked to produce `items`, before the cut. */
  total_considered?: number;
  declared?: number;
  observed?: number;
  suppressed?: number;
  /**
   * Set for a project scope: "unlinked" is the machine-readable
   * link-or-publish CTA — empty items because the project has no work
   * surface yet. Null/absent on the global view and on older servers.
   */
  link_state?: "linked" | "unlinked" | null;
  /**
   * Native declared items excluded because their project is unlinked
   * On an unlinked project scope, the count a link or publish
   * would migrate upstream.
   */
  excluded_unlinked?: number;
  scope?: string | null;
  freshness: FreshnessSummary;
}

export interface ScoreContribution {
  input: string;
  detail?: string | null;
  value: number;
  weight: number;
  contribution: number;
}

export interface WhyResult {
  ref: string;
  title: string;
  total: number;
  contributions: ScoreContribution[];
  /** Documented inputs this build cannot compute, each with the note saying
   *  why. Their absence is not a zero, and rendering it as one would be the
   *  explanation lying. */
  inputs_not_yet_available: Record<string, string>;
}

/** One row of the ordered notification feed, as `events.list` returns it.
 *
 *  `Event` in `core/entities.py`. Three of these fields are what make a work
 *  item's state history answerable at all, and none of them is decoration:
 *
 *  - `summary` is the payload the audit log deliberately does not keep. A
 *    `work.transitioned` event carries `{ref, from, to}` there, which is the
 *    only place the state an item *came from* is recorded — `audit` holds a
 *    `payload_digest`, so it can prove a transition happened and cannot say
 *    what it was. Typed loosely because its shape is the event kind's: a
 *    reader has to say what it expects and cope with it not being there.
 *  - `audit_id` names the audit row that explains this event, which is the
 *    join between "what the state was" and "why somebody changed it".
 *  - `actor_id` is an id, not an identity. It says *that* an actor did this;
 *    the readable name lives on the audit row this event points at.
 *
 *  `seq` is the cursor. Nothing prunes this table, so an entity's slice of
 *  the feed is complete rather than recent — which is the property that lets
 *  a surface page it to the end and say it has the whole story. */
export interface VogtEvent {
  seq: number;
  kind: string;
  entity_kind: string;
  entity_id: string;
  actor_id?: string | null;
  audit_id?: string | null;
  summary?: Record<string, unknown>;
  at: string;
}

export interface EventListResult {
  events: VogtEvent[];
  /** The seq of the last row returned, or the caller's own cursor when the
   *  page was empty — so a poller never rewinds. */
  next_cursor: number;
}

export interface AuditRecord {
  id: string;
  txn_id: string;
  revision: number;
  actor_id: string;
  actor_identity_ref: string;
  operation: string;
  entity_kind: string;
  entity_id: string;
  reason: string;
  payload_digest: string;
  at: string;
}

export interface WorkflowState {
  name: string;
  is_initial?: boolean;
  is_terminal?: boolean;
}

export interface Workflow {
  kind: string;
  initial_state: string;
  states: string[];
  /** Adjacency, not edge pairs: `{open: ["in_progress", "wont_do"], …}`.
   *  Read only as a hint — the server decides what is legal, and a client
   *  that pre-empts it will eventually be wrong about a workflow somebody
   *  edited. */
  transitions?: Record<string, string[]>;
}

export interface SessionSummary {
  id: string;
  engine_session_id: string;
  project?: string | null;
  work_item?: string | null;
  /** The bound item's title and workflow state, joined by the core (WI-998). */
  work_item_title?: string | null;
  work_item_state?: string | null;
  /** False for a session the engine holds that the core never started. */
  linked?: boolean;
  actor: string;
  cwd: string;
  template?: string | null;
  /** What the session was *asked* to run — not what the agent inside
   *  it is using now, which nothing here can know. */
  model?: string | null;
  effort?: string | null;
  reason: string;
  started_at: string;
  stopped_at?: string | null;
  activity?: string | null;
  alive?: boolean | null;
  /** `oversight` or `worker` (WI-957); null when the engine was not asked. */
  role?: SessionRole | null;
  /** The engine session id of the session that started this one (WI-1323);
   *  null for a person's start. The rail nests workers under it (WI-1736). */
  started_by_session?: string | null;
  started_by_kind?: "person" | "oversight" | "worker" | null;
}

/** One branch bound to a work item.
 *
 *  `source` is the whole point: `declared` is a branch a Vogt-started session
 *  said it would use, `observed` is one a sweep found in the checkout, and
 *  `both` is the two agreeing. A branch on one side only is `drift` — declared
 *  and observed are kept separate, never merged, so the surface shows
 *  the disagreement rather than papering over it. `last_commit_age_seconds` is
 *  derived server-side at read time, so it is current without the observation
 *  churning every sweep. */
export interface WorkItemBranch {
  name: string;
  source: "declared" | "observed" | "both";
  drift?: boolean;
  tip?: string | null;
  ahead?: number | null;
  behind?: number | null;
  default_branch?: string | null;
  last_commit_at?: string | null;
  last_commit_age_seconds?: number | null;
  observed_at?: string | null;
}

/** The pull request observed to implement a work item.
 *
 *  Read from the `implemented_by` PR edge, never declared. `state` is the
 *  *derived* state, richer than the observation's raw open/closed/merged:
 *  `draft` and `in-review` are read off the PR's own fields so the git phase
 *  can tell "opened" from "being reviewed". Every field carries where it came
 *  from and how old it is. */
export interface WorkItemPullRequest {
  number: number;
  state: "draft" | "open" | "in-review" | "merged" | "closed";
  title?: string | null;
  url?: string | null;
  draft?: boolean;
  review_decision?: string | null;
  checks?: string | null;
  mergeable?: string | null;
  head_ref?: string | null;
  base?: string | null;
  provenance?: string | null;
  updated_at?: string | null;
  updated_age_seconds?: number | null;
  observed_at?: string | null;
  observed_age_seconds?: number | null;
}

/** One contradiction between a work item and its git evidence. Derived
 *  and read-only: Vogt reports the disagreement, it does not reconcile
 *  it. */
export interface GitStoryDrift {
  code: string;
  message: string;
  provenance?: string | null;
}

/** Where a work item is in git, derived from branches + the PR edge.
 *
 *  `phase` is a derived opinion shown *beside* the workflow state, never as it:
 *  a `merged` phase on an item still `in_progress` is exactly the disagreement
 *  this makes visible. `drift` carries the obvious contradictions.
 *  `task_conclusion_available` records that the task-run conclusion is an
 *  engine-side seam not yet folded into the phase. */
export interface WorkItemGitStory {
  phase: "no_branch" | "branch_active" | "pr_open" | "in_review" | "merged";
  workflow_state: string;
  branches?: WorkItemBranch[];
  pull_request?: WorkItemPullRequest | null;
  drift?: GitStoryDrift[];
  task_conclusion_available?: boolean;
}

export interface WorkDetail {
  item: WorkItem;
  comments: { id: string; body: string; created_at: string }[];
  sessions: SessionSummary[];
  /** Branches this item is worked on, declared and observed side by
   *  side. Empty when no branch has been declared and none observed. */
  branches?: WorkItemBranch[];
  /** The derived git story: branch/PR summary, a phase shown beside the
   *  workflow state, and the contradictions between them as drift. Absent when
   *  there is no git evidence at all. */
  git?: WorkItemGitStory | null;
  /** On a transition into a finished state: sessions still bound to the item
   *  and running or hibernated (WI-998). A warning — nothing was refused and
   *  nothing unbound. */
  live_sessions?: SessionSummary[];
}

/** The evidence a drift proposal carries, copied at raise time.
 *
 *  Self-contained on purpose: retention prunes the two stores independently,
 *  and a proposal that outlived its evidence would be an act with nothing
 *  behind it. This is the *observed* side of every disagreement, and it is
 *  what a reader is required to see before resolving one. */
export interface EvidenceSnapshot {
  subject_key?: string;
  content_digest?: string;
  observed_at?: string;
  collector?: string;
  payload?: Record<string, unknown>;
}

export interface DriftProposal {
  id: string;
  kind: string;
  subject_kind: string;
  subject_id: string;
  project_id?: string | null;
  project_slug?: string | null;
  summary: string;
  evidence_observation_id?: string | null;
  evidence_snapshot?: EvidenceSnapshot;
  /** What accepting would write. `from`/`to` are the declared and observed
   *  values for the kinds that propose a change; the kinds that propose none
   *  say so with an `action` instead. */
  proposed_change?: Record<string, unknown>;
  status: "open" | "accepted" | "rejected" | "contested" | string;
  opened_at: string;
  /** Set where a sweep newer than this proposal no longer reproduces the
   *  condition that raised it. Not a resolution: the proposal is
   *  still open and still needs a person. It clears if the condition
   *  reproduces again. */
  superseded_at?: string | null;
  superseded_detail?: string | null;
  resolved_by_actor_id?: string | null;
  resolved_by_identity_ref?: string | null;
  resolved_at?: string | null;
  resolution_reason?: string | null;
}

export interface DriftListResult {
  proposals: DriftProposal[];
  /** Kinds the shipped policy never auto-accepts, and why. Quoted rather
   *  than restated in a view: two copies of a policy is one too many. */
  human_gated?: Record<string, string>;
  freshness: FreshnessSummary;
}

export interface DriftResult {
  proposal: DriftProposal;
  change_applied: boolean;
}

/** One recorded reference between projects.
 *
 *  Records *which projects reference which* and stops there: no lockfile is
 *  parsed and no package version is resolved (by design), so there is no
 *  ecosystem or constraint here and a view must not imply one. */
export interface DepRef {
  subject_key: string;
  from_project_id: string;
  from_project_slug?: string | null;
  ref_kind: string;
  raw_target: string;
  manifest?: string | null;
  to_project_id?: string | null;
  to_project_slug?: string | null;
  observed_at: string;
}

export interface DepsResult {
  project: string;
  references_out: DepRef[];
  referenced_by: DepRef[];
  unresolved: number;
  freshness: FreshnessSummary;
}

/** One thing a collector found, as the observed store holds it.
 *
 *  The raw evidence row, not a view over it: `observations.list` is the one
 *  operation that returns the observed store itself, and a surface reading it
 *  is reading what was *seen* rather than what a ranking made of it.
 *
 *  `payload` is deliberately `unknown`-valued. Its shape is the collector's,
 *  it differs per `kind`, and a reader that wants a field out of it has to
 *  say what it expects and cope with the field not being there — which is the
 *  honest position, since a sweep from an older build wrote older payloads. */
export interface Observation {
  id: string;
  sweep_id: string;
  collector: string;
  kind: string;
  project_id?: string | null;
  subject_key: string;
  payload?: Record<string, unknown>;
  content_digest: string;
  source_url?: string | null;
  promoted?: boolean;
  observed_at: string;
}

export interface ObservationsResult {
  observations: Observation[];
  /** How many rows this answer carries. Equal to `limit` means the store had
   *  at least that many and the list is cut, not complete. */
  total: number;
}

export interface CriterionView {
  rule: string;
  target: string;
  satisfied: boolean;
  detail: string;
}

export interface ComplianceResult {
  project: string;
  status: string;
  contract_version: string;
  checked_at?: string | null;
  /** How old this answer is. Never refreshed implicitly, so a view that
   *  renders the status without the age is showing a claim of unknown date. */
  age_seconds?: number | null;
  failing: CriterionView[];
  detail?: string | null;
}

// -- reads ------------------------------------------------------------------

export const listWorkflows = (options: { cache?: boolean } = {}) =>
  call<{ workflows: Workflow[] }>("workflow.list", {}, "GET", undefined, options);

export const placeMetrics = () => call<PlaceMetricsResult>("place.metrics");

/** The GUI renders whole items, so it asks for `mode: "full"`: the core's
 *  default is the compact `summary` row an agent's context can hold. */
export const listWork = (
  params: Record<string, unknown> = {},
  signal?: AbortSignal,
) =>
  call<{
    items: WorkItem[];
    total?: number;
    /** Null on the last page; the next `offset` to ask for otherwise. */
    next_offset?: number | null;
    /** "unlinked" on a project scope is the link-or-publish marker. */
    link_state?: "linked" | "unlinked" | null;
  }>("work.list", { mode: "full", ...params }, "GET", signal);

export const listBoard = (params: Record<string, unknown>, signal?: AbortSignal) =>
  call<BoardListResult>("board.list", params, "POST", signal);

export const getWork = (ref: string) =>
  call<WorkDetail>("work.get", { ref, mode: "full", include: ["all"] });

/** The most refs one `work.get_many` takes (`WORK_GET_MANY_LIMIT` in the
 *  core's models); a caller with more asks in pages of this size. */
export const WORK_GET_MANY_LIMIT = 200;

/** Compact rows for a set of refs in one read (WI-1224): what the session
 *  rail's chips ask, rather than one search per ref. */
export const getWorkMany = (refs: string[], signal?: AbortSignal) =>
  call<{
    items: Pick<WorkItem, "ref" | "title" | "kind" | "state" | "priority" | "project_slug">[];
    missing: string[];
  }>("work.get_many", { refs }, "GET", signal);

export const backlog = (params: Record<string, unknown> = {}) =>
  call<RankedView>("backlog", { mode: "full", ...params });

export const bugs = (params: Record<string, unknown> = {}) =>
  call<RankedView>("bugs", params);

export const why = (ref: string) => call<WhyResult>("why", { ref });

export interface ProjectListEntry {
  slug: string;
  name: string;
  root_path: string;
}

export const listProjects = (
  params: Record<string, unknown> = {},
  signal?: AbortSignal,
  options: { cache?: boolean } = {},
) => call<{ projects: ProjectListEntry[]; total: number }>(
  "project.list",
  params,
  "GET",
  signal,
  options,
);

export const listLabels = (options: { cache?: boolean } = {}) =>
  call<{ labels: { name: string; color?: string }[] }>(
    "label.list",
    {},
    "GET",
    undefined,
    options,
  );

export const listInitiatives = (options: { cache?: boolean } = {}) =>
  // `id` is not decoration: work items carry `initiative_id`, so a swimlane
  // cannot be labelled from the slug alone.
  call<{ initiatives: { id: string; slug: string; title: string }[] }>(
    "initiative.list",
    { mode: "full" },
    "GET",
    undefined,
    options,
  );

export const listActors = (options: { cache?: boolean } = {}) =>
  call<{ actors: { identity_ref: string; display_name: string }[] }>(
    "actor.list",
    {},
    "GET",
    undefined,
    options,
  );

export const notifications = (params: Record<string, unknown> = {}) =>
  // The inbox. Its coverage block is the load-bearing half: an empty list
  // under a collector that did not run means "nobody asked", which is a
  // different answer from "nothing to say".
  call<Record<string, unknown>>("notifications", params);

/** Read the canonical server-owned Inbox. The browser never composes legacy
 * notification, drift, event or engine reads into this answer. */
export const listInbox = (params: Record<string, unknown> = {}) =>
  call<InboxListResult>("inbox.list", params);

export const archiveInbox = (entry_key: string, reason: string) =>
  call<{ entry: InboxEntry }>(
    "inbox.archive",
    { entry_key, reason },
    "POST",
  );

export const snoozeInbox = (entry_key: string, until: string, reason: string) =>
  call<{ entry: InboxEntry }>(
    "inbox.snooze",
    { entry_key, until, reason },
    "POST",
  );

export const restoreInbox = (entry_key: string, reason: string) =>
  call<{ entry: InboxEntry }>(
    "inbox.restore",
    { entry_key, reason },
    "POST",
  );

/** One of the caller's own server-side settings. */
export interface PreferenceView {
  key: string;
  value: Record<string, unknown>;
  version: number;
  updated_at: string;
}

/** Read the caller's own settings — one key, or all of them. Per account,
 *  so a filter saved on the phone is the one the desktop restores. */
export const getPreferences = (key?: string, signal?: AbortSignal) =>
  call<{ preferences: PreferenceView[] }>(
    "preference.get",
    key ? { key } : {},
    "GET",
    signal,
  );

/** Save one setting (`{}` clears it). Audited like every write, so it takes
 *  a reason; the caller can only ever write its own row. */
export const setPreference = (
  key: string,
  value: Record<string, unknown>,
  reason: string,
) =>
  call<{ preference: PreferenceView }>(
    "preference.set",
    { key, value, reason },
    "POST",
  );

/** `suppress` and `work.adopt` are subject operations, not Inbox ones: the
 *  Backlog's observed rows reach the same two writes with the same reason
 *  rule. */
export const suppressSubject = (subject: string, reason: string) =>
  call<Record<string, unknown>>("suppress", { subject, reason }, "POST");

export const adoptSubject = (subject: string, reason: string) =>
  call<Record<string, unknown>>("work.adopt", { subject, reason }, "POST");

export const resolveInboxDrift = (
  id: string,
  resolution: "accepted" | "rejected",
  reason: string,
) => call<DriftResult>("drift.resolve", { id, resolution, reason }, "POST");

/** Approve or deny a grant a session asked for (WI-973). A person's
 *  decision: the core refuses it from any agent. */
export const decideGrant = (
  id: string,
  decision: "approve" | "deny",
  reason: string,
) => call<{ grant: { id: string; state: string } }>(
  "session.grant_decide",
  { id, decision, reason },
  "POST",
);

/** Answer a pending decision an agent asked with one of its option labels
 *  (WI-1321). A person's answer: the core refuses it from any agent
 *  (`person_required`). Nothing is applied; the asker reads the answer. */
export const decisionAnswer = (
  id: string,
  label: string,
  note: string,
  reason: string,
) => call<{ decision: { id: string; state: string } }>(
  "decision.answer",
  { id, label, note, reason },
  "POST",
);

/** Withdraw a pending decision. A person, or the session that asked. */
export const decisionWithdraw = (id: string, reason: string) =>
  call<{ decision: { id: string; state: string } }>(
    "decision.withdraw",
    { id, reason },
    "POST",
  );

/** Who this browser's credential is, as the core decided it. */
export const whoami = () =>
  call<{ identity_ref: string; kind?: string }>("auth.whoami");

/** The audit log, narrowed and paged.
 *
 *  `AuditListResult` carries `total` beside the records: how many match the
 *  narrowing, ignoring `limit` and `offset`. It is not decoration — with
 *  `offset` it is what lets a reader page past the newest records and know
 *  whether they are looking at the whole story, and a client that dropped it
 *  from the type would be a client that could not say how much it was hiding.
 *
 *  Optional here and only here: an older core answers without it, and a
 *  surface that read `0` for "the server did not say" would report an empty
 *  log — which on this operation above all is a claim rather than a shrug. */
export const listAudit = (params: Record<string, unknown> = {}) =>
  call<{ records: AuditRecord[]; total?: number }>("audit.list", params);

export const projectBrief = (slug: string) =>
  call<Record<string, unknown> & { freshness: FreshnessSummary }>(
    "project.brief",
    { slug, mode: "full" },
  );

export const listDrift = (params: Record<string, unknown> = {}) =>
  call<DriftListResult>("drift.list", params);

export const deps = (project: string) =>
  call<DepsResult>("deps", { project });

/** The observed store, unranked.
 *
 *  Everything else this client reads is a *view*: `backlog` and `bugs` rank,
 *  `why` explains a ranking, and all three filter out subjects a decision hid.
 *  This is the evidence itself, including the rows those views drop, which is
 *  the only place a surface can read what a collector actually saw.
 *
 *  There is no work-item parameter, and that is the registry's shape rather
 *  than an omission: an observation is filed under its own subject key
 *  (`session:01J…`), not under the item it happens to be about. A reader that
 *  wants one item's evidence asks for the kinds it understands and matches on
 *  the payload, which is what `WorkItemDetail` does. */
export const listObservations = (params: Record<string, unknown> = {}) =>
  call<ObservationsResult>("observations.list", params);

export const compliance = (project: string) =>
  call<ComplianceResult>("compliance", { project });

/** The ordered feed, from a cursor and optionally about one entity.
 *
 *  The cursor feed behind view freshness: a surface that polls this and reports how
 *  old its answer is tells the truth; one that re-lists and calls itself live
 *  does not.
 *
 *  `entity_id` is the second thing it is for, and the parameter is the id
 *  rather than the ref — the same shape `audit.list` takes, so the two feeds
 *  narrow alike. Narrowed, this is a work item's *state history*: the server
 *  applies the filter in SQL, so paging a narrowed feed walks that item's
 *  events and not whichever slice of the whole feed happened to contain some
 *  of them. A caller that filtered a page itself would decide the history
 *  ended at the first quiet stretch, which on a busy estate is immediately.
 *
 *  Takes a bag rather than positional arguments because there are now three
 *  of them and two are optional; a signature where `entity_id` came third
 *  would be one where narrowing meant restating the defaults. */
export const listEvents = (
  params: { after?: number; limit?: number; entity_id?: string } = {},
) => call<EventListResult>("events.list", params);

/** Each caller names its `mode`: `full` costs transcript reads per row, and the
 *  starters read (railStarters.ts) asks for two fields only (WI-4532). */
export const listSessions = (
  params: { mode: "full" | "digest" } & Record<string, unknown>,
  signal?: AbortSignal,
) =>
  call<{
    sessions: SessionSummary[];
    engine?: string | null;
    /** More links match than this page returned (WI-1736). */
    truncated?: boolean;
    /** How many the engine left out of its default list (WI-1289). */
    hidden_count?: number;
  }>(
    "session.list",
    params,
    "GET",
    signal,
  );

/** One row of `session.sweep`: a session and where it sits in the
 *  oversight order (WI-915). Screen text is untrusted terminal output. */
export interface SessionSweepRow {
  attention:
    | "approval"
    | "blocked"
    | "waiting"
    | "stalled"
    | "running"
    | "idle"
    | "hibernated"
    | "exited"
    | "unknown";
  attention_reason: string;
  /** WI-996 E0b: an overseer's recorded pick on the dialog an approval row shows. */
  recommendation?: Record<string, unknown> | null;
  session: SessionSummary & {
    linked?: boolean;
    last_output_at?: string | null;
    turn_started_at?: string | null;
    last_reply_excerpt?: string | null;
    permission_mode?: string | null;
    running?: {
      agent?: string | null;
      model?: string | null;
      model_basis?: string | null;
      effort?: string | null;
      effort_basis?: string | null;
    } | null;
    approval?: {
      question: string;
      kind?: string;
      options?: { number: number; label: string; selected?: boolean }[];
    } | null;
    resources?: {
      rss_bytes: number;
      cpu_pct: number;
      processes: number;
      over_threshold?: boolean;
      memory_current?: number;
      memory_max?: number;
      memory_peak?: number;
      oom_kill?: number;
      observed_at?: string;
      memory_warning?: boolean;
    } | null;
  };
  screen_tail: string[];
  ready?: boolean | null;
}

export interface SessionSweepResult {
  rows: SessionSweepRow[];
  counts: Record<string, number>;
  swept_at: string;
  engine?: string | null;
}

/** Answer a session's dialog by option, refused if it changed (WI-917). */
export const answerSessionInVogt = (
  id: string,
  option: number,
  expectQuestion: string,
  reason = "answered from the Oversight board",
) =>
  call<{ dismissed: boolean; chosen: { number: number; label: string } }>(
    "session.answer",
    { id, option, expect_question: expectQuestion, reason },
    "POST",
  );

/** Every live and hibernated session, most urgent first. */
export const sweepSessions = (
  params: { screen_lines?: number; project?: string } = {},
  signal?: AbortSignal,
) =>
  // Digest is the MCP default; the board reads `row.session`, so ask for full.
  call<SessionSweepResult>("session.sweep", { mode: "full", ...params }, "GET", signal);

// -- writes, each carrying the reason its view collected --------------------

export const transitionWork = (ref: string, to_state: string, reason: string) =>
  call<WorkDetail>("work.transition", { ref, to_state, reason }, "POST");

export const commentWork = (ref: string, body: string, reason: string) =>
  call<Record<string, unknown>>(
    "work.comment",
    { ref, body, reason },
    "POST",
  );

export const updateWork = (
  params: Record<string, unknown> & { ref: string; reason: string },
) => call<WorkDetail>("work.update", params, "POST");

export const createWork = (
  params: Record<string, unknown> & { reason: string },
) => call<WorkDetail>("work.create", params, "POST");

/** Resolve exactly one proposal.
 *
 *  Singular by signature, and that is the requirement rather than an
 *  oversight: bulk accept is deferred by name in `REQUIREMENTS.md` §3, so
 *  there is no list form of this call for a view to reach for. */
export const resolveDrift = (
  id: string,
  resolution: "accepted" | "rejected" | "contested",
  reason: string,
) => call<DriftResult>("drift.resolve", { id, resolution, reason }, "POST");

/** Clone a named repository, register it, and read what is already there.
 *
 *  `repo` may be typed by hand or chosen from {@link listForgeRepos}. The
 *  picker is an *enumeration* of what the acting credential can see, not a
 *  candidate crawl: the token is
 *  the scope, and a person still confirms what is imported. */
export const importProject = (
  params: Record<string, unknown> & { repo: string; reason: string },
) => call<Record<string, unknown>>("project.import", params, "POST");

/** One repository the acting credential can see, as the picker renders it. */
export interface ForgeRepoView {
  owner: string;
  name: string;
  default_branch: string | null;
  visibility: string;
  url: string;
  already_registered: boolean;
}

export interface ForgeReposResult {
  repos: ForgeRepoView[];
  login: string | null;
  detail: string | null;
}

/** Enumerate the repositories the linked credential can see, so a
 *  person can pick which to import. Lists by credential, never by
 *  crawl — an empty list with a `detail` means "not collected", not "you have
 *  no repositories". */
export const listForgeRepos = (host = "github.com") =>
  call<ForgeReposResult>("forge.repos", { host }, "GET");

/** One linked forge account, as `forge.account_status` reports it — never
 *  carrying the token. */
export interface ForgeAccountView {
  host: string;
  login: string;
  scopes: string;
  linked: boolean;
}

/** Whether the acting actor has linked a forge account, and as whom. */
export const forgeAccountStatus = (host?: string) =>
  call<{ accounts: ForgeAccountView[] }>(
    "forge.account_status",
    host ? { host } : {},
    "GET",
  );

/** Link the acting actor's own forge PAT. Validated against the forge,
 *  stored encrypted, never echoed — the answer is who it authenticated as. */
export const linkForgeAccount = (params: {
  host?: string;
  token: string;
  reason: string;
}) =>
  call<{ host: string; login: string | null; scopes: string; linked: boolean }>(
    "forge.account_link",
    params,
    "POST",
  );

/** Register an existing folder or repository as a project. */
export const registerProject = (
  params: Record<string, unknown> & {
    name: string;
    root_path: string;
    reason: string;
  },
) => call<{ project: { slug: string; name: string } }>(
  "project.register",
  params,
  "POST",
);

/** One collector's coverage row — what has looked at what, and how long ago. */
export interface CoverageEntry {
  collector: string;
  status: string;
  last_swept_at: string | null;
  age_seconds: number | null;
  projects: number;
}

export interface CoverageResult {
  collectors: CoverageEntry[];
  swept_project_ids: string[];
  unswept_project_ids: string[];
}

export interface SweepResult {
  scope: string;
  projects: number;
  subjects: number;
  dep_refs: number;
}

/** Run the collectors over the registered projects. */
export const runSweep = (params: { project?: string; reason: string }) =>
  call<SweepResult>("sweep", params, "POST");

/** What has looked at what, and how long ago. */
export const fetchCoverage = () => call<CoverageResult>("coverage", {}, "GET");

export const startSession = (
  params: Record<string, unknown> & { reason: string },
) => call<{ session: SessionSummary }>("session.start", params, "POST");

export const stopSession = (id: string, reason: string) =>
  call<{ session: SessionSummary }>("session.stop", { id, reason }, "POST");

/** Hibernate a session through the core (audited; revokes its token). */
export const hibernateSessionInVogt = (id: string, reason: string) =>
  call<{ session: SessionSummary }>("session.hibernate", { id, reason }, "POST");

/** Wake a hibernated session through the core, which mints it a new token. */
export const wakeSessionInVogt = (id: string, reason: string) =>
  call<{ session: SessionSummary }>("session.wake", { id, reason }, "POST");

/** Pin a session awake (or unpin it) through the core. */
export const keepSessionAwakeInVogt = (id: string, keepAwake: boolean, reason: string) =>
  call<{ session: SessionSummary }>(
    "session.keep_awake",
    { id, keep_awake: keepAwake, reason },
    "POST",
  );

/** Nominate a session as oversight (or make it a worker again) through the
 *  core (WI-957). */
export const setSessionRoleInVogt = (id: string, role: SessionRole, reason: string) =>
  call<{ session: SessionSummary }>("session.set_role", { id, role, reason }, "POST");

/** What `session.bind_work` answers (WI-998). */
export interface BindSessionWorkResult {
  session: SessionSummary;
  previous_work_item?: string | null;
  /** The item is filed under another project; the bind still happened. */
  project_mismatch?: boolean;
  engine_label: "written" | "not_found" | "unavailable";
  engine?: string | null;
}

/** The sentence a finishing transition earns when sessions are still bound
 *  to the item (WI-998): a warning, never a refusal, and nothing unbound. */
export function liveSessionsWarning(
  ref: string,
  live: SessionSummary[] | undefined,
): string | null {
  if (!live || live.length === 0) return null;
  const which = live.map((session) => session.id).join(", ");
  return live.length === 1
    ? `1 session is still bound to ${ref} (${which}); it was not stopped or unbound.`
    : `${live.length} sessions are still bound to ${ref} (${which}); they were not stopped or unbound.`;
}

/** Bind a session to the work item it serves, or unbind it (`null`),
 *  through the core (WI-998). Audited; never moves the item's state. */
export const bindSessionWorkInVogt = (id: string, workItem: string | null, reason: string) =>
  call<BindSessionWorkResult>(
    "session.bind_work",
    { id, work_item: workItem, reason },
    "POST",
  );

/**
 * Revoke the session this browser holds, at the core. The local half — the
 * stored credential and the return to the gate — is `signOut` in `api.ts`;
 * `session.ts` runs the two in order.
 */
export function logout(reason: string): Promise<{ revoked: boolean }> {
  return call<{ revoked: boolean }>("auth.logout", { reason }, "POST");
}

// -- forge triage (the Community view) --------------------------------------
//
// The registry serves every triage operation at a flat path with the thread
// named in the parameters, so `call()` needs no path substitution.

export type TriageMode = "off" | "draft" | "auto_reply";
export type TriageBucket = "needs_me" | "waiting" | "handled";

/** One thread, summary shape. Our own words about it, never the reporter's. */
export interface TriageThreadRow {
  id: string;
  project_slug: string;
  forge: string;
  repo: string;
  number: number;
  kind: string;
  url: string;
  title: string;
  author: string;
  state: string;
  bucket: TriageBucket | string;
  tier: number | null;
  category: string | null;
  linked_work_ref: string | null;
  last_external_at: string;
  revision: number;
}

export interface TriageActionView {
  id: string;
  kind: string;
  payload: Record<string, unknown>;
  status: string;
}

export interface TriageRunSummary {
  id: string;
  outcome: string | null;
  turns: number;
  cost_usd: number | null;
  finished_at: string | null;
  error: string | null;
}

export interface TriageThreadDetail extends TriageThreadRow {
  summary: string | null;
  pending_actions: TriageActionView[];
  runs: TriageRunSummary[];
}

export interface TriageCounts {
  needs_me: number;
  waiting: number;
  handled_7d: number;
}

export interface TriageSettings {
  project_slug: string;
  mode: TriageMode | string;
  auto_act: boolean;
  max_turns: number;
  sandbox_repro: boolean;
  triage_labels: string[];
  revision: number;
}

export const listTriageThreads = (
  params: { bucket?: TriageBucket; project?: string; query?: string; offset?: number; limit?: number },
  signal?: AbortSignal,
) =>
  call<{ items: TriageThreadRow[]; next_offset: number | null }>(
    "triage.list",
    { mode: "summary", ...params },
    "GET",
    signal,
  );

export const getTriageThread = (id: string, signal?: AbortSignal) =>
  call<TriageThreadDetail>("triage.get", { id }, "GET", signal);

export const fetchTriageCounts = (signal?: AbortSignal) =>
  call<TriageCounts>("triage.counts", {}, "GET", signal);

/** Post the approved draft. `editedBody` is the maintainer's edit; `actionIds`
 *  the subset of proposed actions to apply (all when omitted). */
export const approveTriageThread = (params: {
  id: string;
  reason: string;
  expectedRevision: number;
  editedBody?: string | null;
  actionIds?: string[] | null;
}) =>
  call<TriageThreadDetail>(
    "triage.approve",
    {
      id: params.id,
      reason: params.reason,
      expected_revision: params.expectedRevision,
      edited_body: params.editedBody ?? null,
      action_ids: params.actionIds ?? null,
    },
    "POST",
  );

export const rejectTriageThread = (id: string, expectedRevision: number, reason: string) =>
  call<TriageThreadRow>(
    "triage.reject",
    { id, reason, expected_revision: expectedRevision },
    "POST",
  );

export const markTriageHandled = (id: string, expectedRevision: number, reason: string) =>
  call<TriageThreadRow>(
    "triage.mark_handled",
    { id, reason, expected_revision: expectedRevision },
    "POST",
  );

export const rerunTriageThread = (id: string, expectedRevision: number, reason: string) =>
  call<TriageThreadRow>(
    "triage.rerun",
    { id, reason, expected_revision: expectedRevision },
    "POST",
  );

export const linkTriageWork = (
  id: string,
  workRef: string,
  expectedRevision: number,
  reason: string,
) =>
  call<TriageThreadRow>(
    "triage.link_work",
    { id, work_ref: workRef, reason, expected_revision: expectedRevision },
    "POST",
  );

export const getTriageSettings = (project: string, signal?: AbortSignal) =>
  call<TriageSettings>("triage.settings_get", { project }, "GET", signal);

export const setTriageSettings = (params: {
  project: string;
  reason: string;
  expectedRevision: number;
  mode?: TriageMode;
  autoAct?: boolean;
  sandboxRepro?: boolean;
}) =>
  call<TriageSettings>(
    "triage.settings_set",
    {
      project: params.project,
      reason: params.reason,
      expected_revision: params.expectedRevision,
      mode: params.mode,
      auto_act: params.autoAct,
      sandbox_repro: params.sandboxRepro,
    },
    "POST",
  );

/** The triage threads linked to a work item (usually none or one). */
export const fetchTriageForWork = (ref: string, signal?: AbortSignal) =>
  call<{ ref: string; threads: TriageThreadRow[] }>("triage.for_work", { ref }, "GET", signal);
