// Community: forge triage, kept out of the Inbox.
//
// Vogt answers and triages issues, PRs and discussions on the repositories it
// tracks (docs/design/forge-triage.md). Routine triage lives here and nowhere
// else: nothing in this file reads or writes the Inbox, and the Inbox never
// reads these operations.
//
// Rules this file keeps:
//
//   1. **Reporter text is data.** A thread's title and author are drawn as
//      text nodes, never as HTML or markdown, and the body is not shown at
//      all: it is linked. What the maintainer reads is Vogt's own summary and
//      proposed reply.
//   2. **A write says who asked for it.** Every act collects a reason the
//      user typed; nothing here composes or prefills one.
//   3. **Acts are against a revision.** Each write sends the revision it was
//      shown, so an act on a thread that moved is refused by the server
//      (`revision_conflict`), and the message is rendered as given.
//   4. **Absence is stated.** An unreachable Vogt says so; it is never drawn
//      as an empty queue.
//   5. **A view is a place.** The tab, the filters and the open thread live in
//      the URL.

import {
  Component,
  For,
  Show,
  createEffect,
  createResource,
  createSignal,
} from "solid-js";
import { useSearchParams } from "@solidjs/router";
import SurfaceHeader from "./SurfaceHeader";
import TriageModeControl from "./TriageModeControl";
import { safeHref } from "./markdown";
import { onVogtLive } from "./viewAge";
import {
  approveTriageThread,
  fetchTriageCounts,
  getTriageThread,
  linkTriageWork,
  listTriageThreads,
  markTriageHandled,
  rejectTriageThread,
  rerunTriageThread,
  type TriageBucket,
  type TriageCounts,
  type TriageThreadDetail,
  type TriageThreadRow,
} from "./vogtApi";

export const COMMUNITY_TABS: { bucket: TriageBucket; label: string }[] = [
  { bucket: "needs_me", label: "Needs me" },
  { bucket: "waiting", label: "Waiting" },
  { bucket: "handled", label: "Handled" },
];

const STATE_LABELS: Record<string, string> = {
  new: "new",
  triaging: "triaging",
  drafted: "draft awaiting approval",
  needs_maintainer: "needs a maintainer",
  replied: "replied",
  waiting: "waiting for the reporter",
  handled: "handled",
};

export const stateLabel = (state: string): string => STATE_LABELS[state] ?? state;

function one(value: string | string[] | undefined): string {
  return Array.isArray(value) ? (value[0] ?? "") : (value ?? "");
}

function tabFrom(value: string): TriageBucket {
  return COMMUNITY_TABS.find((tab) => tab.bucket === value)?.bucket ?? "needs_me";
}

function ageOf(value: string): string {
  const at = new Date(value).valueOf();
  if (Number.isNaN(at)) return "age unknown";
  const seconds = Math.max(0, Math.round((Date.now() - at) / 1000));
  if (seconds < 90) return `${seconds}s ago`;
  if (seconds < 5400) return `${Math.round(seconds / 60)}m ago`;
  if (seconds < 172800) return `${Math.round(seconds / 3600)}h ago`;
  return `${Math.round(seconds / 86400)}d ago`;
}

const messageOf = (error: unknown): string =>
  error instanceof Error ? error.message : "Vogt did not answer.";

type Loaded<T> = { ok: true; value: T } | { ok: false; reason: string };

async function attempt<T>(work: () => Promise<T>): Promise<Loaded<T>> {
  try {
    return { ok: true, value: await work() };
  } catch (error) {
    return { ok: false, reason: messageOf(error) };
  }
}

/** The proposed reply Approve would post: the `comment` or `request_info`
 *  action's body, or the empty string when the thread proposes none. */
export function proposedBody(thread: TriageThreadDetail): string {
  for (const action of thread.pending_actions) {
    if (action.status !== "proposed") continue;
    const body = action.payload["body"];
    if (typeof body === "string") return body;
  }
  return "";
}

const Drawer: Component<{
  id: string;
  onClose: () => void;
  onChanged: () => void;
  onError: (message: string) => void;
  onNotice?: (message: string) => void;
}> = (props) => {
  const [detail, { refetch }] = createResource(
    () => props.id,
    (id) => attempt(() => getTriageThread(id)),
  );
  const [body, setBody] = createSignal("");
  const [skipped, setSkipped] = createSignal<string[]>([]);
  const [reason, setReason] = createSignal("");
  const [workRef, setWorkRef] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [failure, setFailure] = createSignal<string | null>(null);

  const thread = (): TriageThreadDetail | null => {
    const result = detail();
    return result?.ok ? result.value : null;
  };

  // A newly read thread resets the draft; a half-typed edit survives a
  // background re-read of the same revision.
  let seen = "";
  createEffect(() => {
    const current = thread();
    if (!current) return;
    const key = `${current.id}@${current.revision}`;
    if (key === seen) return;
    seen = key;
    setBody(proposedBody(current));
    setSkipped([]);
  });

  const proposed = () => thread()?.pending_actions.filter((a) => a.status === "proposed") ?? [];
  const isReply = (kind: string) => kind === "comment" || kind === "request_info";
  const chosen = () => proposed().filter((a) => !skipped().includes(a.id));
  const reasonOk = () => reason().trim().length > 0;

  const act = async (work: (current: TriageThreadDetail, why: string) => Promise<unknown>, notice: string) => {
    const current = thread();
    const why = reason().trim();
    if (!current || !why || busy()) return;
    setBusy(true);
    setFailure(null);
    try {
      await work(current, why);
      props.onNotice?.(notice);
      setReason("");
      props.onChanged();
      await refetch();
    } catch (error) {
      const message = messageOf(error);
      setFailure(message);
      props.onError(message);
    } finally {
      setBusy(false);
    }
  };

  const approve = () =>
    act(
      (current, why) =>
        approveTriageThread({
          id: current.id,
          reason: why,
          expectedRevision: current.revision,
          editedBody: body() !== proposedBody(current) ? body() : null,
          actionIds: chosen().map((a) => a.id),
        }),
      "Approved; Vogt is posting it.",
    );

  const link = () =>
    act(
      (current, why) => linkTriageWork(current.id, workRef().trim(), current.revision, why),
      "Linked.",
    );

  return (
    <aside class="community-drawer" aria-label="Thread detail">
      <button type="button" class="community-close" onClick={props.onClose}>
        Close
      </button>
      <Show
        when={thread()}
        fallback={
          <Show
            when={detail()?.ok === false}
            fallback={<p class="community-muted">Asking Vogt for the thread…</p>}
          >
            <p class="community-failure" role="alert">
              {(detail() as { reason: string }).reason}
            </p>
          </Show>
        }
      >
        {(current) => (
          <>
            <h2 class="community-thread-title">
              {current().repo}#{current().number} {current().title}
            </h2>
            <p class="community-muted">
              {current().forge} {current().kind} by {current().author} ·{" "}
              {stateLabel(current().state)}
              <Show when={safeHref(current().url)}>
                {(href) => (
                  <>
                    {" · "}
                    <a href={href()} target="_blank" rel="noopener noreferrer">
                      open on the forge
                    </a>
                  </>
                )}
              </Show>
            </p>
            <Show when={current().summary}>
              {(summary) => (
                <section>
                  <h3>Summary</h3>
                  <p class="community-summary">{summary()}</p>
                </section>
              )}
            </Show>
            <Show
              when={proposed().length > 0}
              fallback={<p class="community-muted">Nothing is proposed for this thread.</p>}
            >
              <section>
                <h3>Proposed</h3>
                <For each={proposed()}>
                  {(action) => (
                    <label class="community-action">
                      <input
                        type="checkbox"
                        checked={!skipped().includes(action.id)}
                        onChange={(event) =>
                          setSkipped((now) =>
                            event.currentTarget.checked
                              ? now.filter((id) => id !== action.id)
                              : [...now, action.id],
                          )
                        }
                      />
                      {isReply(action.kind) ? "post the reply" : action.kind}
                      <Show when={!isReply(action.kind)}>
                        {" "}
                        <code>{JSON.stringify(action.payload)}</code>
                      </Show>
                    </label>
                  )}
                </For>
                <Show when={proposedBody(current()) !== "" || proposed().some((a) => isReply(a.kind))}>
                  <label class="community-reply">
                    <span>Proposed reply (editable)</span>
                    <textarea
                      rows="8"
                      value={body()}
                      onInput={(event) => setBody(event.currentTarget.value)}
                    />
                  </label>
                </Show>
              </section>
            </Show>
            <Show when={current().runs.length > 0}>
              <section>
                <h3>Runs</h3>
                <ul class="community-runs">
                  <For each={current().runs}>
                    {(run) => (
                      <li>
                        {run.outcome ?? "running"} · {run.turns} turn{run.turns === 1 ? "" : "s"}
                        <Show when={run.cost_usd !== null}> · ${run.cost_usd?.toFixed(4)}</Show>
                        <Show when={run.error}> · {run.error}</Show>
                      </li>
                    )}
                  </For>
                </ul>
              </section>
            </Show>
            <section class="community-write">
              <label>
                <span>Reason (recorded in the audit trail)</span>
                <input
                  type="text"
                  value={reason()}
                  onInput={(event) => setReason(event.currentTarget.value)}
                  placeholder="Why? Vogt audits it."
                />
              </label>
              <div class="community-actions">
                <button
                  type="button"
                  disabled={busy() || !reasonOk() || chosen().length === 0}
                  onClick={() => void approve()}
                >
                  Approve &amp; post
                </button>
                <button
                  type="button"
                  disabled={busy() || !reasonOk()}
                  onClick={() =>
                    void act(
                      (c, why) => rejectTriageThread(c.id, c.revision, why),
                      "Rejected.",
                    )
                  }
                >
                  Reject
                </button>
                <button
                  type="button"
                  disabled={busy() || !reasonOk()}
                  onClick={() =>
                    void act(
                      (c, why) => markTriageHandled(c.id, c.revision, why),
                      "Marked handled.",
                    )
                  }
                >
                  Mark handled
                </button>
                <button
                  type="button"
                  disabled={busy() || !reasonOk()}
                  onClick={() =>
                    void act(
                      (c, why) => rerunTriageThread(c.id, c.revision, why),
                      "Re-run queued.",
                    )
                  }
                >
                  Re-run
                </button>
              </div>
              <div class="community-link">
                <label>
                  <span>
                    Linked work item
                    <Show when={current().linked_work_ref}>
                      {(ref) => (
                        <>
                          {" "}
                          <a href={`#/w/${encodeURIComponent(ref())}`}>{ref()}</a>
                        </>
                      )}
                    </Show>
                  </span>
                  <input
                    type="text"
                    value={workRef()}
                    onInput={(event) => setWorkRef(event.currentTarget.value)}
                    placeholder="WI-123"
                  />
                </label>
                <button
                  type="button"
                  disabled={busy() || !reasonOk() || workRef().trim() === ""}
                  onClick={() => void link()}
                >
                  Link work item
                </button>
              </div>
              <Show when={failure()}>
                {(message) => (
                  <p class="community-failure" role="alert">
                    {message()}
                  </p>
                )}
              </Show>
            </section>
          </>
        )}
      </Show>
    </aside>
  );
};

const Row: Component<{ row: TriageThreadRow; open: boolean; onOpen: () => void }> = (props) => (
  <li class={`community-row${props.open ? " active" : ""}`}>
    <button type="button" onClick={props.onOpen} aria-current={props.open ? "true" : undefined}>
      <span class="community-forge">{props.row.forge}</span>
      <span class="community-ref">
        {props.row.repo}#{props.row.number}
      </span>
      <span class="community-title">{props.row.title}</span>
      <span class="community-muted">{props.row.author}</span>
      <Show when={props.row.category}>
        <span class="wid-chip">{props.row.category}</span>
      </Show>
      <Show when={props.row.tier !== null}>
        <span class="wid-chip">tier {props.row.tier}</span>
      </Show>
      <span class="community-muted">{ageOf(props.row.last_external_at)}</span>
      <Show when={props.row.linked_work_ref}>
        <span class="wid-chip">{props.row.linked_work_ref}</span>
      </Show>
    </button>
  </li>
);

const Community: Component<{
  onError?: (message: string) => void;
  onNotice?: (message: string) => void;
}> = (props) => {
  const [search, setSearch] = useSearchParams();
  const tab = () => tabFrom(one(search.tab));
  const project = () => one(search.p);
  const query = () => one(search.q);
  const open = () => one(search.t);
  const fail = (message: string) => props.onError?.(message);

  const [counts, { refetch: refetchCounts }] = createResource(() =>
    attempt<TriageCounts>(() => fetchTriageCounts()),
  );
  const [rows, { refetch: refetchRows }] = createResource(
    () => ({ bucket: tab(), project: project(), query: query() }),
    (key) =>
      attempt(() =>
        listTriageThreads({
          bucket: key.bucket,
          project: key.project || undefined,
          query: key.query || undefined,
        }),
      ),
  );

  const refresh = () => {
    void refetchCounts();
    void refetchRows();
  };
  onVogtLive(refresh);

  const countFor = (bucket: TriageBucket): number | null => {
    const result = counts();
    if (!result?.ok) return null;
    return bucket === "needs_me"
      ? result.value.needs_me
      : bucket === "waiting"
        ? result.value.waiting
        : result.value.handled_7d;
  };

  const items = (): TriageThreadRow[] => {
    const result = rows();
    return result?.ok ? result.value.items : [];
  };

  return (
    <section class="vogt-surface community-surface" aria-label="Community">
      <SurfaceHeader
        class="community-header"
        label="Community header"
        title={<h1>Community</h1>}
        controls={
          <div class="community-filters">
            <input
              type="search"
              aria-label="Filter threads"
              placeholder="Filter"
              value={query()}
              onChange={(event) => setSearch({ q: event.currentTarget.value || null })}
            />
            <input
              type="text"
              aria-label="Project"
              placeholder="project"
              value={project()}
              onChange={(event) => setSearch({ p: event.currentTarget.value || null })}
            />
          </div>
        }
      />
      <div class="community-tabs" role="tablist" aria-label="Community queues">
        <For each={COMMUNITY_TABS}>
          {(entry) => (
            <button
              type="button"
              role="tab"
              aria-selected={tab() === entry.bucket}
              class={tab() === entry.bucket ? "active" : ""}
              onClick={() => setSearch({ tab: entry.bucket, t: null })}
            >
              {entry.label}
              <Show when={countFor(entry.bucket) !== null}>
                <span
                  class={`community-badge${entry.bucket === "needs_me" && (countFor("needs_me") ?? 0) > 0 ? " attention" : ""}`}
                  aria-label={`${countFor(entry.bucket)} ${entry.label}`}
                >
                  {countFor(entry.bucket)}
                </span>
              </Show>
            </button>
          )}
        </For>
      </div>
      <Show when={project() !== ""}>
        <TriageModeControl project={project()} onError={fail} />
      </Show>
      <div class="community-body">
        <Show
          when={rows()?.ok !== false}
          fallback={
            <p class="community-failure" role="alert">
              Vogt could not list threads: {(rows() as { reason: string }).reason}
            </p>
          }
        >
          <Show
            when={items().length > 0}
            fallback={
              <p class="community-muted">
                {rows.loading ? "Asking Vogt…" : "No threads in this queue."}
              </p>
            }
          >
            <ul class="community-list">
              <For each={items()}>
                {(row) => (
                  <Row
                    row={row}
                    open={open() === row.id}
                    onOpen={() => setSearch({ t: row.id })}
                  />
                )}
              </For>
            </ul>
          </Show>
        </Show>
        <Show when={open()}>
          <Drawer
            id={open()}
            onClose={() => setSearch({ t: null })}
            onChanged={refresh}
            onError={fail}
            onNotice={props.onNotice}
          />
        </Show>
      </div>
    </section>
  );
};

export default Community;
