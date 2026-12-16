import {
  Component,
  ErrorBoundary,
  For,
  Show,
  createEffect,
  createMemo,
  createSignal,
  lazy,
  on,
  onCleanup,
  onMount,
  untrack,
} from "solid-js";
import { useLocation, useNavigate, useParams } from "@solidjs/router";
import { Capacitor } from "@capacitor/core";
import type { TerminalActions } from "./Terminal";
import type { AgentTaskDraftGuard } from "./AgentTasks";
import Board from "./Board";
import { setFileViewOpener } from "./markdown";
import Sessions from "./Sessions";
import RouteOutcomeView from "./RouteOutcome";
import { isEditableTarget, matchAppShortcut } from "./keyboardShortcuts";
import { saveRegisteredEditor } from "./editorRegistry";
import { moreSheetItems } from "./phoneMoreSheet";
import ModKeyRow from "./ModKeyRow";
import FileTree from "./FileTree";
import type { FileWorkflow } from "./FileWorkflowDialog";
import CommandPalette, { invalidateCommandPaletteProviders } from "./CommandPalette";
import Dialog from "./Dialog";
import { ShellActionsContext } from "./shellActions";
import FeedbackCenter, {
  createFeedbackQueue,
  type FeedbackOptions,
} from "./FeedbackCenter";
import { getLayoutMode, setLayoutMode } from "./layout";
import { createResizablePane } from "./resizablePane";
import {
  SESSION_AREA_MIN_HEIGHT,
  createSessionAreaHeight,
} from "./sessionAreaHeight";
import { createNarrow } from "./narrow";
import {
  buildDefaultSessionName,
  mergeTemplates,
  resolveTemplateContext,
  resolveTemplateLaunch,
  sortTemplatesForContext,
  type TemplateContext,
} from "./customTemplates";
import { isBookmarked, toggleBookmark, bookmarks } from "./bookmarks";
import {
  api as apiModule,
  ApiError,
  authRejectionDiagnosis,
  getBase,
  validateCredentials,
} from "./api";
import type { PublicConfig, SessionTemplate } from "./api";
import { clearStoredAuth, subscribeAuthRejected, subscribeAuthState } from "./api";
import { signOutAndRevoke } from "./session";
import { loginWithPassword } from "./authApi";
import type { AuthRejection } from "./api";
import { resolveAuthRejection } from "./authRecheck";
import {
  createSession,
  deleteSession,
  isConnected,
  killSession,
  refreshSessions,
  renameSession,
  sessionsError,
  onVogtChangedEvent,
  sessionsStore,
  startEventStream,
  stopEventStream,
} from "./store";
import {
  FINISHED_STATES,
  watchSessionWorkItems,
  workItemFacts,
} from "./sessionWorkItems";
import { autoSessionName } from "./terminalNaming";
import {
  closeTab,
  focusTab,
  openAssistantTab,
  openChatTab,
  openEditorTab,
  openGitTab,
  openGuiTab,
  openHistoryTab,
  openOversightTab,
  openTasksTab,
  openTerminalTab,
  openWorkItemTab,
  renameTab,
  replaceTabs,
  recentPlaceLabel,
  recentPlacesStore,
  rememberPlace,
  surfaceHref,
  snapshotTabs,
  tabsStore,
  type Tab,
} from "./tabs";
import { terminalWorkspaceHandle } from "./paneComposeBus";
import { SESSION_DND_MIME } from "./terminalDnd";
import type { SessionSummary } from "./api";
import { getToken, setBase, setToken } from "./api";
import SetupWizard from "./SetupWizard";
import { SETUP_PENDING_KEY, fetchInstallStatus } from "./installApi";
import {
  deleteWorkspaceLayout,
  getWorkspaceLayout,
  saveWorkspaceLayout,
} from "./workspaceLayouts";
import {
  describeRoute,
  documentTitleForRoute,
  isCurrentPlace,
  isCurrentTool,
  settingsReturnRoute,
  type PrimaryPlace,
} from "./routeModel";
import { productDocumentTitle } from "./identity";
import {
  hasUnsavedWork,
  protectDirtyEditorExit,
  shouldMountTab,
  touchRecentTerminal,
} from "./tabLifecycle";
import { discardEditorDraft } from "./editorDrafts";
import {
  createPlaceMetrics,
  type PlaceMetric,
} from "./placeMetrics";
import { savedInboxFilter } from "./inboxFilter";
import { createNow, onVogtLive } from "./viewAge";
import { fetchTriageCounts } from "./vogtApi";
import { noteForeground } from "./wakeCoordinator";
import { startPrewarm } from "./terminalPrewarm";
import {
  activityClass,
  activityLabel,
  isOversight,
  permissionPostureLabel,
  sessionActivityAge,
  sessionStateWord,
  sessionRuntimeHint,
} from "./sessionRowModel";
import { railSections, setRailSection, type RailSections } from "./railSections";
import {
  RAIL_SECTION_TITLES,
  buildRailModel,
  flattenRail,
  railBadges,
  railFinished,
  railSectionOf,
  type RailEntry,
  type RailHeadEntry,
} from "./sessionRail";
import { createRailKeys, createRailRowFields } from "./railRowFields";
import { noteRailSessions, railStarters } from "./railStarters";
import { railSessions } from "./railSessions";
import { setExpanded } from "./fileTreeState";
import { demoManifest, resetDemoData } from "./runtimeTransport";
import {
  bindSessionWork,
  hibernateSession,
  setKeepAwake,
  setSessionRole,
  wakeSession,
} from "./sessionHibernation";
import { sessionRoleAction } from "./sessionRoleMenu";

// -- what the first screen does not have to carry -----------
//
// Every place below is reached by a route, and no route needs all of them.
// Kept eager: the shell itself, the Board and the Sessions place, which are
// the two landing routes — a lazy landing place is a second round trip
// before anything is drawn. Everything else, including the terminal (xterm)
// and the editor (Monaco and its language workers), arrives when the route
// that needs it does. This is what took the initial bundle from 848kB to
// 218kB; `scripts/check_bundle.py` is what keeps it there.
//
// Deliberately *without* a `Suspense` boundary around them. Suspense catches
// every resource beneath it, not only the one that is lazy: with a boundary
// here, a Backlog filter change re-suspends the surface's own ranked read,
// the boundary swaps in its fallback, and the control the reader just
// clicked is destroyed under their finger. A place with nothing drawn for
// the few milliseconds its chunk takes is the cheaper of the two.
const TerminalWorkspace = lazy(() => import("./TerminalWorkspace"));
const Editor = lazy(() => import("./Editor"));
const EditorWorkspace = lazy(() => import("./EditorWorkspace"));
const AgentTasks = lazy(() => import("./AgentTasks"));
const Assistant = lazy(() => import("./Assistant"));
const Chat = lazy(() => import("./Chat"));
const AuditBrowser = lazy(() => import("./AuditBrowser"));
const Community = lazy(() => import("./Community"));
const Backlog = lazy(() => import("./Backlog"));
const Inbox = lazy(() => import("./Inbox"));
const GitTab = lazy(() => import("./Git"));
const GuiTab = lazy(() => import("./Gui"));
const Projects = lazy(() => import("./Projects"));
const WorkItemDetail = lazy(() => import("./WorkItemDetail"));
const SetupSteps = lazy(() => import("./SetupSteps"));
const History = lazy(() => import("./History"));
const Oversight = lazy(() => import("./Oversight"));
const KeyboardShortcuts = lazy(() => import("./KeyboardShortcuts"));
const Settings = lazy(() => import("./Settings"));
const TemplateSelector = lazy(() => import("./TemplateSelector"));
import FilesPlace from "./FilesPlace";
const FileWorkflowDialog = lazy(() => import("./FileWorkflowDialog"));


/**
 * A glanceable count beside a nav place. `tone` carries the attention grammar
 * from design 5b / 4a rule 4 — "three count weights only": a muted number is
 * informational, a solid accent badge is unread (Inbox), an outlined amber
 * badge is drift (Projects), and a red badge is a session waiting. A tone only
 * paints once the metric is `ready` and its attention signal is non-zero, so a
 * loading or stale count never flashes colour. For `accent` the metric's own
 * value is the signal; for `drift` the caller passes a separate `attention`
 * count (the shell's drift-existence metric), because the number shown is the
 * project total, not the drift count.
 */
const PlaceCount: Component<{
  metric: PlaceMetric;
  label: string;
  tone?: "accent" | "drift";
  attention?: number;
  /** A saved filter the count honours, described; the label says so. */
  filtered?: string | null;
}> = (props) => {
  const copy = () => {
    if (props.metric.state === "loading") return { glyph: "…", label: `${props.label} loading` };
    if (props.metric.state === "unavailable") return { glyph: "—", label: `${props.label} unavailable` };
    const value = props.metric.value ?? 0;
    const glyph = value > 999 ? "999+" : `${value}`;
    const filtered = props.filtered ? ` — filter on: ${props.filtered}` : "";
    return props.metric.state === "stale"
      ? { glyph, label: `${value} ${props.label}${filtered}, refreshing` }
      : { glyph, label: `${value} ${props.label}${filtered}` };
  };
  const attention = () => props.attention ?? props.metric.value ?? 0;
  const toned = () => props.metric.state === "ready" && attention() > 0;
  return (
    <span
      class="place-count"
      classList={{
        "place-count--attention": (props.metric.value ?? 0) > 0 && props.label.includes("waiting"),
        "place-count--accent": props.tone === "accent" && toned(),
        "place-count--drift": props.tone === "drift" && toned(),
        "place-count--filtered": Boolean(props.filtered),
      }}
      data-state={props.metric.state}
      aria-label={copy().label}
      title={copy().label}
    >
      {copy().glyph}
    </span>
  );
};

interface LoginScreenProps {
  initialToken: string;
  initialBase: string;
  error: string | null;
  /** The token path: validate, store, enter the shell. */
  onAuthenticated: (token: string, base: string) => Promise<void>;
  /** The password path: log in for a session, then the same as above. */
  onLogin: (username: string, password: string, base: string) => Promise<void>;
}

/**
 * The gate. A person signs in with a username and password and receives a
 * session — a bearer the core minted for them, expiring on its own. The
 * token field is one disclosure away for the other kind of caller: an agent
 * or a script holding an API token from `vogt token issue`, or an operator
 * with the break-glass engine token.
 */
const LoginScreen: Component<LoginScreenProps> = (props) => {
  const [mode, setMode] = createSignal<"password" | "token">(
    props.initialToken ? "token" : "password",
  );
  const [username, setUsername] = createSignal("");
  const [password, setPassword] = createSignal("");
  const [token, setTokenDraft] = createSignal(props.initialToken);
  const [base, setBaseDraft] = createSignal(props.initialBase);
  const [showSecret, setShowSecret] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [error, setError] = createSignal<string | null>(props.error);
  const native = Capacitor.isNativePlatform();

  const describe = (value: unknown): string => {
    if (value instanceof ApiError) {
      if (value.status === 401) {
        // The server's diagnosis of a presented token (WI-5135): revoked
        // and when, expired and when, or unknown.
        const diagnosis = authRejectionDiagnosis(value);
        if (diagnosis) return `That token was rejected: ${diagnosis}.`;
        return mode() === "password"
          ? "That username or password was not accepted (401). Check them and try again."
          : "That token was rejected (401). Check the current Vogt token and try again.";
      }
      if (value.status === 429) {
        return "Too many failed sign-ins for that username. Wait a minute and try again.";
      }
      if (value.status === 503) {
        return "Vogt is up but its core is unavailable, so sign-in cannot be checked right now. Try again shortly.";
      }
      return `The server rejected the sign-in (HTTP ${value.status}).`;
    }
    return `Could not reach Vogt: ${value instanceof Error ? value.message : String(value)}`;
  };

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    const candidateBase = base().trim().replace(/\/+$/, "");
    if (mode() === "password") {
      const candidateUser = username().trim();
      if (!candidateUser || !password()) {
        setError("A username and password are required to continue.");
        return;
      }
      setBusy(true);
      setError(null);
      try {
        await props.onLogin(candidateUser, password(), candidateBase);
      } catch (value) {
        setError(describe(value));
      } finally {
        setBusy(false);
      }
      return;
    }
    const candidateToken = token().trim();
    if (!candidateToken) {
      setError("A bearer token is required to continue.");
      return;
    }
    setBusy(true);
    setError(null);
    try {
      await props.onAuthenticated(candidateToken, candidateBase);
    } catch (value) {
      setError(describe(value));
    } finally {
      setBusy(false);
    }
  };

  return (
    <main class="login-screen">
      <form class="login-card" onSubmit={submit}>
        <div class="login-eyebrow">Vogt</div>
        <h1>Sign in to Vogt</h1>
        <Show
          when={mode() === "password"}
          fallback={
            <>
              <p class="login-copy">
                Paste an API token from <code>vogt token issue</code>, or the
                deployment's engine token. The workspace stays locked until the
                server confirms it.
              </p>
              <label>
                Bearer token
                <input
                  type={showSecret() ? "text" : "password"}
                  value={token()}
                  onInput={(event) => {
                    setTokenDraft(event.currentTarget.value);
                    setError(null);
                  }}
                  autocomplete="off"
                  spellcheck={false}
                  autofocus
                />
              </label>
            </>
          }
        >
          <p class="login-copy">
            Sign in with your Vogt username and password. The workspace stays
            locked until the server confirms who you are.
          </p>
          <label>
            Username
            <input
              type="text"
              value={username()}
              onInput={(event) => {
                setUsername(event.currentTarget.value);
                setError(null);
              }}
              autocomplete="username"
              autocapitalize="none"
              spellcheck={false}
              autofocus
            />
          </label>
          <label>
            Password
            <input
              type={showSecret() ? "text" : "password"}
              value={password()}
              onInput={(event) => {
                setPassword(event.currentTarget.value);
                setError(null);
              }}
              autocomplete="current-password"
            />
          </label>
        </Show>
        <Show when={!native}>
          <label>
            Backend URL
            <input
              type="url"
              value={base()}
              onInput={(event) => setBaseDraft(event.currentTarget.value)}
              placeholder="https://your-vogt.example (blank = this site)"
              autocomplete="url"
              spellcheck={false}
            />
          </label>
        </Show>
        <label class="login-checkbox">
          <input
            type="checkbox"
            checked={showSecret()}
            onChange={(event) => setShowSecret(event.currentTarget.checked)}
          />
          {mode() === "password" ? "Show password" : "Show token"}
        </label>
        <Show when={error()}>
          <div class="login-error" role="alert">{error()}</div>
        </Show>
        <button class="login-submit" type="submit" disabled={busy()}>
          {busy() ? "Signing in…" : "Sign in"}
        </button>
        <p class="login-help">
          <Show
            when={mode() === "password"}
            fallback={
              <>
                Have a username and password?{" "}
                <button
                  type="button"
                  class="setup-link"
                  onClick={() => {
                    setMode("password");
                    setError(null);
                  }}
                >
                  Sign in with a password
                </button>
              </>
            }
          >
            Using an API token or the engine token?{" "}
            <button
              type="button"
              class="setup-link"
              onClick={() => {
                setMode("token");
                setError(null);
              }}
            >
              Sign in with a token
            </button>
          </Show>
        </p>
        <p class="login-help">
          Your session is stored only in this browser profile and is sent over the
          configured HTTPS connection.
        </p>
      </form>
    </main>
  );
};

/**
 * Where each tab was last seen, including its query string.
 *
 * `pathFor` gives a tab's canonical path and nothing more, so activating a
 * tab used to drop everything after the `?` — which on a Vogt surface is the
 * filter set, the thing a link is required to restore. Held in memory
 * rather than persisted: it describes this window's history, and a filter
 * worth keeping across restarts is a saved filter, which is a different
 * feature with a name.
 */
const lastUrlByTab = new Map<string, string>();

function urlForTab(tab: Tab): string {
  return lastUrlByTab.get(tab.id) ?? pathFor(tab);
}

function pathFor(tab: Tab): string {
  if (tab.kind === "terminal") return `/t/${tab.sessionId}`;
  if (tab.kind === "editor") return `/e/${encodeURIComponent(tab.path)}`;
  if (tab.kind === "git") return `/g/${encodeURIComponent(tab.repo)}`;
  if (tab.kind === "gui") return "/gui";
  if (tab.kind === "history") return "/history";
  if (tab.kind === "oversight") return "/oversight";
  if (tab.kind === "workitem") return `/w/${encodeURIComponent(tab.ref)}`;
  if (tab.kind === "assistant") return "/assistant";
  if (tab.kind === "chat") return "/chat";
  return "/tasks";
}

const App: Component = () => {
  const navigate = useNavigate();
  setFileViewOpener((path) => { openEditorTab(path); navigate(`/e/${encodeURIComponent(path)}`); });
  const params = useParams<{ id?: string; path?: string; ref?: string }>();
  const location = useLocation();
  const [settingsOpen, setSettingsOpen] = createSignal(false);
  let settingsReturnUrl = "/sessions";
  let settingsRouted = false;
  let settingsHasHistoryReturn = false;
  const [commandPaletteOpen, setCommandPaletteOpen] = createSignal(false);
  /** Set while the palette is open as a work-item picker for Bind (WI-998). */
  const [workItemPick, setWorkItemPick] = createSignal<
    { title: string; onPick: (ref: string) => void } | null
  >(null);
  // The phone bottom bar reaches four places; the fifth "More" slot opens this
  // sheet, which carries every other place plus Settings and Sign out so both
  // are one tap from the bar rather than a command-palette round trip.
  const [moreSheetOpen, setMoreSheetOpen] = createSignal(false);

  const placesRail = createResizablePane({
    key: "places-rail",
    defaultWidth: 248,
    min: 180,
    max: 420,
  });
  // Height of the running-session block. 0 is "auto": the area flexes to
  // fill leftover rail space, which is how the rail shipped. A drag pins an
  // explicit height; double-click / Home puts auto back.
  const sessionArea = createSessionAreaHeight();
  let sessionAreaEl: HTMLDivElement | undefined;
  /** Largest height that still leaves the places list (nav, files, footer) visible. */
  const sessionAreaMax = (): number => {
    const area = sessionAreaEl;
    const rail = area?.closest(".places-rail");
    if (!area || !(rail instanceof HTMLElement)) return 480;
    // Room the rail still has, plus the height this area already occupies.
    // 160px stays with everything under the list (recent places, files, footer)
    // so the rail itself never becomes the scroller.
    // What sits strictly below the area (files, recent places, footer) must
    // keep about 160px. Measuring from the area's top, not from its current
    // height, is what lets a key step grow an auto-sized list.
    const top = area.getBoundingClientRect().top - rail.getBoundingClientRect().top;
    const room = rail.clientHeight - top - 160;
    return Math.max(SESSION_AREA_MIN_HEIGHT, Math.floor(room));
  };
  // The rail's resize/collapse is a desktop feature layered on the *desktop*
  // grid. Below the shell's own narrow breakpoint the rail is not a grid
  // column at all — it is `display: none`, replaced by the bottom nav — and
  // an inline `grid-template-columns` here would out-specificity that
  // stylesheet rule and reserve the desktop rail's width anyway, which is
  // exactly what happened the first time this shipped: Inbox measured at
  // 768px lost two thirds of its width to a column nothing was drawing into.
  const shellNarrow = createNarrow();
  const [fileWorkflow, setFileWorkflow] = createSignal<FileWorkflow | null>(null);
  const [templateSelectorOpen, setTemplateSelectorOpen] = createSignal(false);
  const [templateSelectorContext, setTemplateSelectorContext] =
    createSignal<TemplateContext | null>(null);
  const [shortcutsOpen, setShortcutsOpen] = createSignal(false);
  const placeMetrics = createPlaceMetrics();
  const sessionMetric = (): PlaceMetric => ({
    value: sessionsStore.ready ? sessionsStore.order.length : null,
    state: sessionsStore.ready
      ? isConnected()
        ? "ready"
        : "stale"
      : sessionsError()
        ? "unavailable"
        : "loading",
  });
  const railNow = createNow(30_000);
  const [openMenuId, setOpenMenuId] = createSignal<string | null>(null);
  // While a row's action menu is open, hold the rail order steady: a
  // reshuffle mid-interaction slides the row (and its menu) under the
  // pointer, so a click meant for one session's Rename lands on the one that
  // took its place (#686). The order itself is the engine's (oversight, then
  // last event) with bookmarks lifted between the two (WI-1289).
  // The rail's sections (WI-1736): the engine's list grouped by what needs a
  // person, with workers nested under the oversight session that started them.
  // Who started whom is Vogt's, read on its own cycle (railStarters.ts).
  createEffect(on(() => sessionsStore.order.join("\n"), noteRailSessions));
  // The few terminal panes shown most recently stay mounted; the rest unmount,
  // save their cache, and restore it on revisit (WI-3129).
  const [liveTerminals, setLiveTerminals] = createSignal<string[]>([]);
  createEffect(on(() => tabsStore.active, (active) => {
    setLiveTerminals((recent) => touchRecentTerminal(recent, active, untrack(() => tabsStore.tabs)));
  }));
  const [railQuery, setRailQuery] = createSignal("");
  const [railFolded, setRailFolded] = createSignal<ReadonlySet<string>>(new Set());
  const toggleRailFolded = (id: string) =>
    setRailFolded((current) => {
      const next = new Set(current);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  // While a row's action menu is open, hold the order it is shown in: a
  // reshuffle mid-interaction slides the row (and its menu) under the pointer,
  // so a click meant for one session's Rename lands on another (#686).
  const railEntries = createMemo<RailEntry[]>((prev) => {
    // The shared, memoised order (railSessions.ts, WI-2696): it re-sorts only
    // when a sort input changes, not on every resource or activity tick.
    const sessions = railSessions();
    const held = openMenuId() !== null && prev.length > 0
      ? prev.flatMap((entry) => (entry.kind === "row" ? [entry.session.id] : []))
      : undefined;
    const model = buildRailModel(sessions, {
      now: railNow(),
      bookmarked: new Set(bookmarks()),
      starters: railStarters(),
      collapsed: railFolded(),
      query: railQuery(),
      hiddenCount: sessionsStore.hiddenCount,
      held,
    });
    // A session-list refresh builds new objects for the same ids. <For> keys
    // on reference, so handing it a new object replaces the row — and a row
    // that held focus takes the keyboard with it, off the Files tree and onto
    // the Sessions list (WI-1682). Reuse the previous object unless something
    // the row renders changed.
    const priorSessions = new Map(
      prev.flatMap((entry) => (entry.kind === "row" ? [[entry.session.id, entry.session] as const] : [])),
    );
    const keepRow = (session: SessionSummary): SessionSummary => {
      const old = priorSessions.get(session.id);
      if (!old) return session;
      return old.name === session.name
        && old.activity === session.activity
        && old.exit_code === session.exit_code
        && old.role === session.role
        && old.cwd === session.cwd
        && old.work_item === session.work_item
        && old.blocked === session.blocked
        && old.keep_awake === session.keep_awake
        && old.permission_mode === session.permission_mode
        && old.approval?.kind === session.approval?.kind
        ? old
        : session;
    };
    const kept = {
      ...model,
      pinned: model.pinned.map(keepRow),
      sections: model.sections.map((section) => ({
        ...section,
        rows: section.rows.map((row) => ({
          ...row,
          session: keepRow(row.session),
          children: row.children.map(keepRow),
        })),
      })),
    };
    const flat = flattenRail(
      kept,
      {
        open: (id) => (id === "pinned" ? railSections.pinned : railSections[id as keyof RailSections]),
        expanded: (id) => !railFolded().has(id),
      },
      prev,
    );
    // Before the list has answered there is nothing to group. Keep one Running
    // header, so its count can say "loading" or "unavailable" as it always has.
    if (flat.length === 0 && !sessionsStore.ready) {
      return [{
        kind: "head",
        key: "head:running",
        id: "running",
        title: RAIL_SECTION_TITLES.running,
        count: 0,
        open: railSections.running,
        needs: 0,
      }];
    }
    return flat;
  }, []);
  // A section's header: a button that folds its rows. The count is the number
  // of sessions in it, so a folded section still says how many it holds.
  // Keyed rows: see railRowFields.ts (WI-2328).
  const { byKey: railEntryByKey, keys: railKeys } = createRailKeys(railEntries);
  const railSectionHead = (entry: RailHeadEntry) => (
    <button
      type="button"
      class="places-section-toggle places-section-label places-section-label--counted rail-section-head"
      aria-expanded={railSections[entry.id]}
      onClick={() => {
        const open = railSections[entry.id];
        setRailSection(entry.id, !open);
        // Opening Older pages in what the engine hid, so its rows exist to show.
        if (!open && entry.id === "older" && !railSections.showHidden) setRailSection("showHidden", true);
      }}
    >
      <span class="places-section-caret" aria-hidden="true">{railSections[entry.id] ? "▾" : "▸"}</span>
      <span>{entry.title}</span>
      <PlaceCount metric={{ value: entry.count, state: sessionMetric().state }} label={`${entry.title.toLowerCase()} sessions`} />
      <Show when={entry.needs > 0}>
        <span class="session-list-needs" title={`${entry.needs} pinned ${entry.needs === 1 ? "session needs" : "sessions need"} you`}>
          {entry.needs} need you
        </span>
      </Show>
    </button>
  );
  // The Places link's tally (WI-1736, R2): how many sessions need a person and
  // how many run, counted over every session, pinned and filtered alike.
  const railTally = createMemo(() => {
    const now = railNow();
    let needs = 0;
    let running = 0;
    for (const id of sessionsStore.order) {
      const s = sessionsStore.sessions[id];
      if (!s) continue;
      const section = railSectionOf(s, now);
      if (section === "needs") needs += 1;
      else if (section === "running") running += 1;
    }
    return { needs, running };
  });
  // Memoised: the rail card, its metric and the header each read this, and
  // every read walked all 1,278 sessions again on every event (WI-2328).
  const waitingSessionList = createMemo(() =>
    sessionsStore.ready
      ? sessionsStore.order
          .map((id) => sessionsStore.sessions[id])
          .filter(
            (s): s is SessionSummary =>
              Boolean(s) &&
              s!.exit_code === null &&
              s!.activity === "waiting-for-input",
          )
      : []);
  const waitingSessionMetric = (): PlaceMetric => ({
    value: sessionsStore.ready ? waitingSessionList().length : null,
    state: sessionMetric().state,
  });

  /** rail-spec.md B1: at most one card, outage wins ties, "running" never
   *  earns one. It is a pointer to WaitingSessionCard on Sessions, never a
   *  second copy of it — so there is nothing here that sends a keystroke. */
  const railAttention = (): { href: string; outage: boolean; title: string; detail: string } | null => {
    const outage = sessionMetric().state === "unavailable" || sessionMetric().state === "stale";
    if (outage) {
      return {
        href: "#/sessions",
        outage: true,
        title: "Engine unavailable",
        detail: sessionsError() || "Vogt cannot reach the session engine right now.",
      };
    }
    const waiting = waitingSessionList();
    const first = waiting[0];
    if (!first) return null;
    const cwdTail = first.cwd ? first.cwd.split("/").filter(Boolean).pop() : null;
    const age = sessionActivityAge(first, railNow());
    return {
      href: waiting.length === 1 ? `#/t/${first.id}` : "#/sessions",
      outage: false,
      title: `${waiting.length} session${waiting.length === 1 ? "" : "s"} waiting`,
      detail: [first.name, cwdTail, age].filter(Boolean).join(" · "),
    };
  };

  const openSettings = () => {
    const here = `${location.pathname}${location.search}`;
    settingsReturnUrl = settingsReturnRoute(here, settingsReturnUrl);
    settingsHasHistoryReturn = true;
    navigate("/settings");
  };

  const feedback = createFeedbackQueue();
  const showToast = (message: string, options: FeedbackOptions = {}) =>
    feedback.push(message, options);

  // Per-tab terminal action registry. Solid keeps Terminal components mounted
  // across tab switches, so we register actions by tab id on mount and read
  // them via a getter keyed on the active tab. This avoids the stale-closure
  // problem of single mutable `activeSend` / `activeCopy` refs.
  const senders = new Map<string, (data: string | ArrayBuffer) => void>();
  const actions = new Map<string, TerminalActions>();
  let taskDraftGuard: AgentTaskDraftGuard | null = null;
  const activeSend = (data: string) => {
    const id = tabsStore.active;
    if (id) senders.get(id)?.(data);
  };
  const activeCopy = async () => {
    const id = tabsStore.active;
    if (id) await actions.get(id)?.copy();
  };
  const activePaste = async () => {
    const id = tabsStore.active;
    if (id) await actions.get(id)?.paste();
  };
  const activeSelectAll = () => {
    const id = tabsStore.active;
    if (id) actions.get(id)?.selectAll();
  };
  const activeFocusComposer = () => {
    const id = tabsStore.active;
    if (id) actions.get(id)?.focusComposer?.();
  };

  // Custom prompt / confirm modals — native `prompt()` / `confirm()` are
  // blocked or ignored in some PWA contexts (iOS standalone) and look out of
  // place on mobile. These promises resolve when the user picks an option.
  interface PromptReq {
    title: string;
    defaultValue?: string;
    placeholder?: string;
    resolve: (v: string | null) => void;
  }
  interface ConfirmReq {
    title: string;
    body?: string;
    resolve: (ok: boolean) => void;
  }
  const [promptReq, setPromptReq] = createSignal<PromptReq | null>(null);
  const [confirmReq, setConfirmReq] = createSignal<ConfirmReq | null>(null);
  const [promptDraft, setPromptDraft] = createSignal("");
  const promptUser = (
    title: string,
    defaultValue = "",
    placeholder = "",
  ): Promise<string | null> => {
    setPromptDraft(defaultValue);
    return new Promise((resolve) =>
      setPromptReq({ title, defaultValue, placeholder, resolve }),
    );
  };
  const confirmUser = (title: string, body?: string): Promise<boolean> => {
    return new Promise((resolve) => setConfirmReq({ title, body, resolve }));
  };

  // A PTY bell (BEL) lights the session's rail dot until the reader opens it.
  // The set is transient — bells are attention, not durable state to persist.
  const [belledSessions, setBelledSessions] = createSignal<Set<string>>(new Set());
  const ringBell = (sessionId: string) =>
    setBelledSessions((prev) => new Set(prev).add(sessionId));
  const clearBell = (sessionId: string) =>
    setBelledSessions((prev) => {
      if (!prev.has(sessionId)) return prev;
      const next = new Set(prev);
      next.delete(sessionId);
      return next;
    });

  const [publicCfg, setPublicCfg] = createSignal<PublicConfig | null>(null);
  const [configReady, setConfigReady] = createSignal(false);
  const [authState, setAuthState] = createSignal<"checking" | "unauthenticated" | "authenticated">("checking");
  const [authError, setAuthError] = createSignal<string | null>(null);
  // First-run install mode: true only when the instance said so, and
  // only checked when there is no saved credential — a reader whose token was
  // rejected is sent to the sign-in gate, because a rejection proves a token
  // exists somewhere and install mode is therefore closed on the core side.
  const [installMode, setInstallMode] = createSignal(false);
  const [wizardDismissed, setWizardDismissed] = createSignal(false);
  const layoutMode = getLayoutMode();

  // Check if we're in IDE mode
  const isIDEMode = layoutMode === "ide";
  const activeKind = () =>
    tabsStore.tabs.find((tab) => tab.id === tabsStore.active)?.kind ?? null;
  const editorWorkspaceActive = () =>
    isIDEMode && activeKind() === "editor" && location.pathname.startsWith("/e/");
  const sessionWorkspaceActive = () => routeOutcome()?.kind === "tool";
  const terminalScreenActive = () =>
    activeKind() === "terminal" && location.pathname.startsWith("/t/");
  const guiEnabled = () => Boolean(publicCfg()?.gui_stream_available);
  const routeOutcome = () => describeRoute(
    location.pathname,
    {
      configReady: configReady(),
      sessionsState: sessionsStore.ready
        ? "ready"
        : sessionsError()
          ? "unavailable"
          : "loading",
      sessionExists: (id) => Boolean(sessionsStore.sessions[id]),
      assistantEnabled: Boolean(publicCfg()?.assistant_enabled),
      chatEnabled: Boolean(publicCfg()?.chat),
      guiAvailable: guiEnabled(),
    },
    settingsReturnUrl,
  );
  const currentPlace = (place: PrimaryPlace) =>
    isCurrentPlace(routeOutcome(), place);
  /** The chat `#/chat/<id>` names (WI-1097), or null for the list. */
  const chatRouteId = () => {
    const match = /^\/chat\/([0-9a-fA-F-]{36})$/.exec(location.pathname);
    return match?.[1] ?? null;
  };
  const currentTool = () => {
    const outcome = routeOutcome();
    return outcome?.kind === "tool" || outcome?.kind === "settings"
      ? outcome.tool ?? null
      : null;
  };
  const routeProblem = () => {
    const outcome = routeOutcome();
    return outcome && (
      outcome.kind === "loading" ||
      outcome.kind === "unavailable" ||
      outcome.kind === "not-found"
    )
      ? outcome
      : null;
  };

  createEffect(() => {
    const state = authState();
    document.title = state === "checking"
      ? productDocumentTitle("Checking session")
      : state === "unauthenticated"
        ? productDocumentTitle("Sign in")
        : documentTitleForRoute(routeOutcome(), location.pathname);
  });

  /**
   * The one place a refused credential becomes a signed-out shell.
   *
   * Boot already handled a 401 correctly and nothing handled one that arrived
   * afterwards, so a token rotated mid-session left every panel holding its
   * own error and the shell still claiming to be authenticated — a lie the UI
   * never re-examined, and no way back to the login screen short of a reload
   * the reader had no reason to try. It lives here, once, because the fact is
   * session-level: a call site doing its own version would be a second answer
   * to the same question.
   *
   * What does *not* arrive here matters as much. A 403 and an unreachable
   * engine never reach this function — `api.ts` publishes 401 alone — because
   * a missing capability and an absent server are the caller's to render, and
   * signing the reader out over either is the forbidden collapse of "offline"
   * into "unauthorized".
   */
  const endSession = (rejection: AuthRejection) => {
    // Already at the gate: a second 401 from a panel that was still in flight
    // must not overwrite the copy the reader is reading.
    if (authState() === "unauthenticated") return;
    // Otherwise the stream reconnects on the dead token until the backoff
    // gives up, and each attempt reports the same rejection again.
    stopEventStream();
    clearStoredAuth();
    setAuthError(
      rejection.status === 401
        ? "Your session was rejected (401). Sign in again to continue."
        : "You are signed out. Sign in to continue.",
    );
    setAuthState("unauthenticated");
  };

  /**
   * A published 401 is provisional. Confirm it with one shared
   * `/api/auth/check` (3s) before wiping the token; a transport error or any
   * other status keeps the session. The event stream never reaches here on
   * its own — see `subscribeEvents`.
   */
  const onAuthRejected = (rejection: AuthRejection) => {
    if (authState() === "unauthenticated") return;
    void resolveAuthRejection(rejection, {
      confirmed: rejection.confirmed === true,
    }).then((confirmed) => {
      if (confirmed) endSession(confirmed);
    });
  };

  onMount(() => {
    const unsubscribeAuthState = subscribeAuthState(() => {
      stopEventStream();
      window.location.reload();
    });
    onCleanup(unsubscribeAuthState);
    // Confirmed refusals only. A lone 401 from a read, the event stream, or
    // another tab is re-checked once before this runs `endSession`.
    onCleanup(subscribeAuthRejected(onAuthRejected));
    apiModule
      .publicConfig()
      .then((c) => setPublicCfg(c))
      .catch(() => {
        /* server may be down; non-fatal */
      })
      .finally(() => setConfigReady(true));

    void (async () => {
      const token = getToken();
      if (!token) {
        // Ask about install mode before showing the gate, so the first thing
        // a new operator sees is the wizard rather than a demand for a token
        // no one has minted yet. `null` — unreachable, or a deployment
        // that predates the install surface — falls back to the gate.
        const install = await fetchInstallStatus();
        setInstallMode(install?.install_mode ?? false);
        setAuthState("unauthenticated");
        return;
      }
      try {
        await validateCredentials(token, getBase());
        setAuthError(null);
        setAuthState("authenticated");
        await refreshSessions();
        startEventStream();
        noteForeground("boot");
        // Warm the most-recently-active panes in the background so a later
        // click restores from cache and reattaches with a cheap delta.
        startPrewarm();
        void placeMetrics.refresh();

        // The saved Inbox filter is per account: read it once signed in, so the

        // Inbox restores it on entry and the badge label can describe it.

        void savedInboxFilter.load();
      } catch (error) {
        if (error instanceof ApiError && error.status === 401) {
          const diagnosis = authRejectionDiagnosis(error);
          setAuthError(
            diagnosis
              ? `Your saved session was rejected: ${diagnosis}. Sign in again to continue.`
              : "Your saved session was rejected. Sign in again to continue.",
          );
          setAuthState("unauthenticated");
          return;
        }
        // Not a 401: the engine is unreachable or the probe flaked — a cold
        // start whose network is not up yet, a VPN still connecting, an HTTP/3
        // hiccup on the tailnet. The stored token is valid as far as anyone
        // knows, so keep the session rather than collapse "offline" into
        // "signed out" — the same rule `endSession` follows mid-session, where
        // only a real 401 returns to the gate. Signing the reader out here is
        // what made the installed app demand a token on every cold open: the
        // first probe lost the race to the network and the remembered session
        // was thrown away. Enter the shell authenticated instead; the event
        // stream reconnects on its own, panels render their own offline state,
        // and a genuine 401 from any later read still routes through
        // `endSession`. The only deliberate way back to the gate is Sign out.
        setAuthError(null);
        setAuthState("authenticated");
        await refreshSessions().catch(() => {
          /* engine still away; the stream's reconnect will catch up */
        });
        startEventStream();
        noteForeground("boot");
        startPrewarm();
        void placeMetrics.refresh();

        void savedInboxFilter.load();
      }
    })();
  });

  /**
   * The password path. The core mints a session for the person and the
   * rest is the token path: the session bearer is validated against the
   * front door and stored exactly where a pasted token would live.
   */
  const login = async (username: string, password: string, base: string) => {
    const session = await loginWithPassword(username, password, base);
    await authenticate(session.secret, base);
  };

  const authenticate = async (token: string, base: string) => {
    await validateCredentials(token, base);
    setToken(token);
    setBase(base);
    await refreshSessions();
    startEventStream();
    noteForeground("boot");
    startPrewarm();
    setAuthError(null);
    setAuthState("authenticated");
    void placeMetrics.refresh();

    void savedInboxFilter.load();
    // A fresh operator arriving from the identity wizard: the URL
    // effect resolved "/" to a default surface before there was a session,
    // so the handoff to the remaining setup steps happens here, at the
    // moment the first sign-in lands.
    if (localStorage.getItem(SETUP_PENDING_KEY) === "1") {
      navigate("/setup", { replace: true });
    }
  };

  onCleanup(() => {
    stopEventStream();
  });
  // The rail's work-item chips (WI-998) follow binds made anywhere.
  onCleanup(watchSessionWorkItems(onVogtChangedEvent, refreshSessions));
  // The badges follow the core's changes like every other surface — through
  // `onVogtLive`, so a backgrounded tab stops reading and reconciles once when
  // it comes back. Previously this subscribed to the raw event and refreshed
  // four counts per event per tab, hidden or not; two clients doing that were
  // 88% of the core's request volume. `nudge` coalesces the burst; this line
  // decides whether there is anyone to coalesce it for.
  onVogtLive(() => placeMetrics.nudge());

  // The Community badge: threads that need the maintainer. Its own read, not a
  // place metric, because forge triage is deliberately outside the Inbox and
  // its counts (`triage.counts`). An unreadable answer shows no badge rather
  // than a zero.
  const [communityNeeds, setCommunityNeeds] = createSignal<number | null>(null);
  const readCommunityNeeds = () => {
    if (!publicCfg()?.vogt?.configured) return;
    fetchTriageCounts().then(
      (counts) => setCommunityNeeds(counts.needs_me),
      () => setCommunityNeeds(null),
    );
  };
  createEffect(() => {
    if (publicCfg()?.vogt?.configured) readCommunityNeeds();
  });
  onVogtLive(readCommunityNeeds);
  onCleanup(() => placeMetrics.dispose());

  // Remember where the active tab is, so re-selecting it comes back here and
  // not to the surface's default view.
  createEffect(() => {
    const active = tabsStore.tabs.find((tab) => tab.id === tabsStore.active);
    if (!active) return;
    const here = `${location.pathname}${location.search}`;
    if (location.pathname === pathFor(active)) lastUrlByTab.set(active.id, here);
  });

  // Browser and installed-PWA lifecycle exits bypass the app's close-tab
  // confirmation. Ask the browser to guard the window only while real
  // unsaved work exists, then remove the listener immediately after
  // the last save so clean exits remain silent.
  createEffect(() => {
    if (!hasUnsavedWork(tabsStore.tabs)) return;
    window.addEventListener("beforeunload", protectDirtyEditorExit);
    onCleanup(() =>
      window.removeEventListener("beforeunload", protectDirtyEditorExit),
    );
  });

  createEffect(() => {
    if (!configReady() || guiEnabled()) return;
    for (const tab of tabsStore.tabs.filter((candidate) => candidate.kind === "gui")) {
      closeTab(tab.id);
    }
  });

  // URL syncing. createEffect (not createMemo) — we want side effects,
  // not a memoised value.
  createEffect(() => {
    const path = location.pathname;
    const currentSearch = location.search;
    if (path !== "/settings") {
      settingsReturnUrl = settingsReturnRoute(
        `${path}${currentSearch}`,
        settingsReturnUrl,
      );
    }
    if (path !== "/settings" && settingsOpen() && settingsRouted) {
      settingsRouted = false;
      settingsHasHistoryReturn = false;
      setSettingsOpen(false);
    }
    if (path === "/") {
      // A fresh operator arriving from the identity wizard is taken
      // to the remaining setup steps before any default surface; the flag is
      // cleared when they finish or leave setup by navigating elsewhere.
      if (localStorage.getItem(SETUP_PENDING_KEY) === "1") {
        navigate("/setup", { replace: true });
        return;
      }
      const narrow = window.matchMedia("(max-width: 768px)").matches ||
        (navigator.maxTouchPoints > 0 && window.innerWidth < 1024);
      navigate(narrow ? "/sessions" : "/board", { replace: true });
    } else if (path === "/sessions") {
      // Sessions is a stable place; its panes are opened by the explicit tool
      // routes below and are never represented as a product tab.
    } else if (path.startsWith("/t/") && params.id) {
      const sess = sessionsStore.sessions[params.id];
      // Resolve the live roster before opening anything. On a cold deep link,
      // treating "not loaded yet" as a session and persisting that phantom
      // made the later stale-tab cleanup navigate away from the not-found
      // route as soon as the roster arrived.
      if (!sessionsStore.ready && !sessionsError()) return;
      if (!sess) return;
      const label = sess?.name ?? params.id.slice(0, 6);
      openTerminalTab(params.id, label);
    } else if (path.startsWith("/e/") && params.path) {
      openEditorTab(decodeURIComponent(params.path));
    } else if (path.startsWith("/g/") && params.path !== undefined) {
      openGitTab(decodeURIComponent(params.path));
    } else if (path === "/g") {
      openGitTab("");
    } else if (path === "/gui") {
      if (guiEnabled()) openGuiTab();
    } else if (path === "/oversight") {
      openOversightTab();
    } else if (path === "/history") {
      openHistoryTab();
    } else if (path === "/tasks") {
      openTasksTab();
    } else if (path === "/assistant" || path.startsWith("/assistant/")) {
      // The same condition the rail carries. Without it a hand-typed
      // `#/assistant` opened a tab against routes that answer 404 when no key
      // is configured — the assistant does not exist unless it is
      // provisioned, and a tab that opens and then fails is a worse answer
      // than no tab.
      if (publicCfg()?.assistant_enabled) openAssistantTab();
    } else if (path === "/chat" || path.startsWith("/chat/")) {
      // Same rule as the Assistant: no tab onto routes that 404.
      if (publicCfg()?.chat) openChatTab();
    } else if (path === "/settings") {
      settingsRouted = true;
      setSettingsOpen(true);
    } else if (path.startsWith("/w/") && params.ref) {
      // Work items are addressable stable views. The URL selects the item;
      // unlike terminal/editor panes it does not create a product-level tab.
    }
    const outcome = routeOutcome();
    if (
      path !== "/" &&
      path !== "/settings" &&
      outcome?.kind !== "loading" &&
      outcome?.kind !== "unavailable" &&
      outcome?.kind !== "not-found"
    ) {
      const labels: Record<string, string> = {
        "/board": "Board",
        "/backlog": "Backlog",
        "/inbox": "Inbox",
        "/projects": "Projects",
        "/audit": "Audit",
        "/community": "Community",
        "/files": "Files",
        "/setup": "Setup",
        "/sessions": "Sessions",
        "/g": "Git",
        "/history": "History",
        "/oversight": "Oversight",
        "/tasks": "Tasks",
        "/gui": "GUI stream",
        "/assistant": "Assistant",
        "/chat": "Chat",
      };
      // A terminal chip is named by its live session, not the opaque id in
      // its URL; everything else keeps the route label. Dedupe on the surface
      // path (see `rememberPlace`) then means two filtered visits to one
      // surface leave one chip, not two that read the same.
      const label = recentPlaceLabel(
        `${path}${currentSearch}`,
        labels,
        (id) => sessionsStore.sessions[id]?.name,
      );
      rememberPlace(`${path}${currentSearch}`, label);
    }
  });

  // Server defaults merged with user's custom templates from localStorage.
  const allTemplates = () => mergeTemplates(publicCfg()?.session_templates ?? []);
  const availableTemplates = () =>
    sortTemplatesForContext(allTemplates(), templateSelectorContext());

  const activeTemplatePath = () => {
    const active = tabsStore.tabs.find((tab) => tab.id === tabsStore.active);
    if (!active) return undefined;
    if (active.kind === "editor") {
      const idx = active.path.lastIndexOf("/");
      return idx >= 0 ? active.path.slice(0, idx) : "";
    }
    if (active.kind === "git") {
      return active.repo || "";
    }
    return undefined;
  };

  const launchTemplateDirect = async (
    template: SessionTemplate,
    // Presets create immediately with their computed default name (e.g.
    // `shell-123`), matching the "no name prompt unless Shift" convention of
    // the + Session action; hold Shift on the preset to be asked for a name.
    promptForName = false,
  ) => {
    const context = await resolveTemplateContext(activeTemplatePath());
    const suggested = buildDefaultSessionName(template, context);
    let name: string | null = suggested;
    if (promptForName) {
      name = await promptUser("New session from preset", suggested, "name");
    }
    if (!name) return;
    try {
      const launch = resolveTemplateLaunch(template, context, name);
      const session = await createSession(name, launch.command, launch.cwd, launch.env);
      openTerminalTab(session.id, session.name);
      navigate(`/t/${session.id}`, { replace: false });
    } catch (e) {
      showToast(`create failed: ${(e as Error).message}`, { kind: "error" });
    }
  };

  const retryRealtimeConnection = async () => {
    stopEventStream();
    await refreshSessions();
    startEventStream();
    showToast("Refreshing sessions and event stream...");
  };

  const onCreate = async (
    cwd?: string,
    template?: SessionTemplate,
    // Sessions are created immediately with a cwd-derived name; hold Shift on
    // the create action (or come in via a template) to be asked for a name.
    promptForName = true,
  ): Promise<void> => {
    // If template selector should be shown
    if (!template && allTemplates().length > 1) {
      setTemplateSelectorContext(await resolveTemplateContext(cwd));
      setTemplateSelectorOpen(true);
      return;
    }

    const autoName = autoSessionName(
      cwd,
      Object.values(sessionsStore.sessions).map((s) => s.name),
    );
    let name: string | null = autoName;
    if (promptForName) {
      name = await promptUser(
        cwd ? `New session in ${cwd}` : "New session",
        autoName,
        "name",
      );
    }
    if (!name) return;
    try {
      const s = await createSession(
        name,
        template?.command || undefined,
        cwd,
        template?.env,
      );
      openTerminalTab(s.id, s.name);
      navigate(`/t/${s.id}`, { replace: false });
    } catch (e) {
      showToast("Session creation failed", {
        kind: "error",
        key: "session-create",
        details: (e as Error).message,
        actionLabel: "Retry",
        action: () => void onCreate(cwd, template),
      });
    }
  };

  const onTemplateSelect = async (template: SessionTemplate, name: string) => {
    setTemplateSelectorOpen(false);
    try {
      const launch = resolveTemplateLaunch(
        template,
        templateSelectorContext(),
        name,
      );
      const s = await createSession(
        name,
        launch.command,
        launch.cwd,
        launch.env,
      );
      openTerminalTab(s.id, s.name);
      navigate(`/t/${s.id}`, { replace: false });
      setTemplateSelectorContext(null);
    } catch (e) {
      showToast(`create failed: ${(e as Error).message}`, { kind: "error" });
    }
  };

  const onHibernation = async (
    s: SessionSummary,
    action: "hibernate" | "wake" | "pin" | "unpin",
  ) => {
    try {
      if (action === "hibernate") await hibernateSession(s.id);
      else if (action === "wake") await wakeSession(s.id);
      else await setKeepAwake(s.id, action === "pin");
      // The summary changes shape; read it again rather than wait for the
      // event (keep-awake publishes none).
      void refreshSessions();
    } catch (e) {
      showToast(`${action} failed: ${(e as Error).message}`, { kind: "error" });
    }
  };

  // Nominate a session as oversight (WI-957): pinned awake, listed first.
  // The role publishes no event, so read the list again, as keep-awake does.
  const onSetRole = async (s: SessionSummary, role: "oversight" | "worker") => {
    try {
      await setSessionRole(s.id, role);
      void refreshSessions();
    } catch (e) {
      showToast(`changing the role failed: ${(e as Error).message}`, { kind: "error" });
    }
  };

  // Bind a session to the work item it serves, or unbind it (WI-998).
  // Through the core, audited; the picker is the palette's work-item search.
  const onBindWork = async (s: SessionSummary, ref: string | null) => {
    try {
      await bindSessionWork(s.id, ref);
      void refreshSessions();
    } catch (e) {
      showToast(`${ref ? "binding" : "unbinding"} failed: ${(e as Error).message}`, {
        kind: "error",
      });
    }
  };
  const onPickWorkItem = (s: SessionSummary) => {
    setOpenMenuId(null);
    setWorkItemPick({
      title: `Bind ${s.name} to`,
      onPick: (ref) => void onBindWork(s, ref),
    });
    setCommandPaletteOpen(true);
  };

  const onRenameSession = async (s: SessionSummary) => {
    const name = await promptUser("Rename session", s.name);
    if (!name || name === s.name) return;
    try {
      await renameSession(s.id, name);
    } catch (e) {
      showToast(`rename failed: ${(e as Error).message}`, { kind: "error" });
    }
  };

  // Cross-links from a session to its files and its Git. A session
  // carries a cwd; "Git here" opens the Git tab rooted there, and "Open files
  // here" reveals that folder in the workspace file tree when it lies under the
  // workspace root.
  const onGitHere = (s: SessionSummary) => {
    setOpenMenuId(null);
    const cwd = s.cwd?.trim();
    navigate(cwd ? `/g/${encodeURIComponent(cwd)}` : "/g");
  };
  const onOpenFilesHere = async (s: SessionSummary) => {
    setOpenMenuId(null);
    setRailSection("files", true);
    const cwd = s.cwd?.replace(/\/+$/, "") ?? "";
    try {
      const status = await apiModule.operationalStatus();
      const root = status.storage.workspace_root.replace(/\/+$/, "");
      if (cwd && (cwd === root || cwd.startsWith(`${root}/`))) {
        const rel = cwd === root ? "" : cwd.slice(root.length + 1);
        // Expand each ancestor down to the folder so it is revealed in place.
        let acc = "";
        for (const part of rel.split("/").filter(Boolean)) {
          acc = acc ? `${acc}/${part}` : part;
          setExpanded(acc, true);
        }
      }
    } catch {
      // Best effort: without the workspace root we still open the Files section.
    }
    navigate("/sessions");
  };

  const onDuplicateSession = async (s: SessionSummary) => {
    try {
      const name = `${s.name}-copy`;
      let dup: SessionSummary;
      try {
        dup = await createSession(name, undefined, s.cwd || undefined);
      } catch (e) {
        const message = e instanceof Error ? e.message : String(e);
        if (!message.includes("escapes workspace_root")) throw e;
        dup = await createSession(name);
        showToast("Duplicate opened at the default cwd");
      }
      openTerminalTab(dup.id, dup.name);
      navigate(`/t/${dup.id}`);
    } catch (e) {
      showToast(`duplicate failed: ${(e as Error).message}`, { kind: "error" });
    }
  };

  // Compose an existing session into the active terminal workspace beside its
  // current pane. Creates no session; if no terminal tab is active there
  // is nowhere to split, so say so rather than failing silently.
  const onOpenBesideCurrent = (s: SessionSummary) => {
    setOpenMenuId(null);
    const activeTab = tabsStore.tabs.find((tab) => tab.id === tabsStore.active);
    const handle =
      activeTab?.kind === "terminal"
        ? terminalWorkspaceHandle(activeTab.id)
        : undefined;
    if (!activeTab || activeTab.kind !== "terminal" || !handle) {
      showToast("Open a terminal tab first, then split it beside this session");
      return;
    }
    navigate(`/t/${activeTab.sessionId}`);
    // Duplicate guard, touch + a11y path: a session already in the
    // workspace can't be shown twice, so focus its pane instead of splitting.
    if (handle.focusSession(s.id)) {
      showToast(`Focused ${s.name}`);
      return;
    }
    handle.splitWithSession("row", s.id);
  };

  const onSaveWorkspaceLayout = async () => {
    const now = new Date();
    const suggestedName = `Layout ${now.toLocaleDateString()} ${now.toLocaleTimeString([], {
      hour: "2-digit",
      minute: "2-digit",
    })}`;
    const name = await promptUser(
      "Save workspace layout",
      suggestedName,
      "layout name",
    );
    if (!name?.trim()) return false;

    const snapshot = snapshotTabs();
    const layout = saveWorkspaceLayout({
      name,
      layout_mode: getLayoutMode(),
      tabs: snapshot.tabs,
      active: snapshot.active,
    });
    showToast(`Saved layout "${layout.name}"`);
    return true;
  };

  const onRestoreWorkspaceLayout = async (layoutId: string) => {
    const layout = getWorkspaceLayout(layoutId);
    if (!layout) {
      showToast("Saved layout not found", { kind: "error" });
      return false;
    }

    const tabs = layout.tabs.filter(
      (tab) =>
        (tab.kind !== "gui" || guiEnabled()) &&
        (
          tab.kind !== "terminal" ||
          !sessionsStore.ready ||
          Boolean(sessionsStore.sessions[tab.sessionId])
        ),
    );
    const skipped = layout.tabs.length - tabs.length;
    const active =
      layout.active && tabs.some((tab) => tab.id === layout.active)
        ? layout.active
        : tabs[0]?.id ?? null;
    const nextActiveTab = tabs.find((tab) => tab.id === active) ?? null;
    const modeChanged = layout.layout_mode !== getLayoutMode();

    senders.clear();
    actions.clear();
    replaceTabs({ tabs, active });
    setSettingsOpen(false);
    setCommandPaletteOpen(false);
    setLayoutMode(layout.layout_mode);

    navigate(nextActiveTab ? pathFor(nextActiveTab) : "/", { replace: true });

    if (modeChanged) {
      window.location.reload();
      return true;
    }

    // Terminal tabs whose bound session no longer exists. A saved layout records
    // bindings, not shells: restore re-attaches to the sessions that are
    // still alive and offers to spin up fresh ones for the rest.
    const missingTerminals = layout.tabs.filter(
      (tab): tab is Extract<Tab, { kind: "terminal" }> =>
        tab.kind === "terminal" &&
        sessionsStore.ready &&
        !sessionsStore.sessions[tab.sessionId],
    );

    if (skipped > 0) {
      showToast(
        `Restored "${layout.name}" and skipped ${skipped} missing live session${skipped === 1 ? "" : "s"}.`,
      );
    } else {
      showToast(`Restored layout "${layout.name}"`);
    }

    if (missingTerminals.length > 0) {
      const count = missingTerminals.length;
      const create = await confirmUser(
        `Create ${count} missing session${count === 1 ? "" : "s"}?`,
        `"${layout.name}" referenced ${count} terminal session${count === 1 ? "" : "s"} that no longer exist. Open fresh shells for them?`,
      );
      if (create) {
        for (const tab of missingTerminals) {
          try {
            const created = await createSession(tab.label || "session");
            openTerminalTab(created.id, created.name);
          } catch (e) {
            showToast(`create failed: ${(e as Error).message}`, { kind: "error" });
          }
        }
      }
    }
    return true;
  };

  const onDeleteWorkspaceLayout = async (layoutId: string) => {
    const layout = getWorkspaceLayout(layoutId);
    if (!layout) return false;
    const ok = await confirmUser(
      `Delete layout "${layout.name}"?`,
      "This removes only the saved browser-local snapshot.",
    );
    if (!ok) return false;
    deleteWorkspaceLayout(layoutId);
    showToast(`Deleted layout "${layout.name}"`);
    return true;
  };

  const closeTabAndNavigate = (tabId: string) => {
    const tab = tabsStore.tabs.find((t) => t.id === tabId);
    const onThisTab =
      (location.pathname.startsWith("/t/") && `term:${params.id}` === tabId) ||
      (location.pathname.startsWith("/e/") &&
        `edit:${decodeURIComponent(params.path ?? "")}` === tabId) ||
      (location.pathname.startsWith("/g") &&
        `git:${decodeURIComponent(params.path ?? "")}` === tabId) ||
      (location.pathname === "/gui" && tabId === "gui") ||
      (location.pathname === "/history" && tabId === "history") ||
      (location.pathname === "/oversight" && tabId === "oversight") ||
      (location.pathname === "/tasks" && tabId === "tasks") ||
      ((location.pathname === "/assistant" || location.pathname.startsWith("/assistant/")) &&
        tabId === "assistant") ||
      ((location.pathname === "/chat" || location.pathname.startsWith("/chat/")) &&
        tabId === "chat") ||
      (location.pathname.startsWith("/w/") &&
        `workitem:${decodeURIComponent(params.ref ?? "")}` === tabId);

    // Drop any per-tab registrations so we don't leak references.
    senders.delete(tabId);
    actions.delete(tabId);
    if (tab?.kind === "editor") {
      queueMicrotask(() => discardEditorDraft(tabId));
    }

    closeTab(tabId);
    if (tab) {
      // Persist tab list — already done inside closeTab. No-op here.
    }
    if (!onThisTab) return;
    const next = tabsStore.tabs.find((t) => t.id === tabsStore.active);
    navigate(next ? pathFor(next) : "/", { replace: true });
  };

  // Once the server session list is loaded, remove tabs for sessions that no
  // longer exist (e.g. after a server restart). Runs exactly once: sessionsStore.ready
  // is the only tracked dependency. tabsStore and sessionsStore.sessions are read via
  // untrack so that subsequent tab opens/session arrivals don't re-trigger this and
  // incorrectly treat a brand-new tab (whose SSE event hasn't arrived yet) as stale.
  createEffect(() => {
    if (!sessionsStore.ready) return;
    const stale = untrack(() =>
      tabsStore.tabs.filter(
        (t) => t.kind === "terminal" && !sessionsStore.sessions[(t as Extract<Tab, { kind: "terminal" }>).sessionId],
      )
    );
    for (const tab of stale) {
      if (
        tab.kind === "terminal"
        && location.pathname === `/t/${encodeURIComponent(tab.sessionId)}`
      ) {
        senders.delete(tab.id);
        actions.delete(tab.id);
        closeTab(tab.id);
        if (shellNarrow()) navigate("/sessions", { replace: true });
      } else {
        closeTabAndNavigate(tab.id);
      }
    }
  });

  const requestCloseTab = async (tabId: string) => {
    const tab = tabsStore.tabs.find((t) => t.id === tabId);
    if (tab?.kind === "tasks" && taskDraftGuard?.dirty()) {
      taskDraftGuard.requestLeave(() => closeTabAndNavigate(tabId));
      return;
    }
    if (tab && tab.kind === "editor" && tab.dirty) {
      const ok = await confirmUser(
        "Discard unsaved changes?",
        `${tab.path} has unsaved edits.`,
      );
      if (!ok) return;
    }
    closeTabAndNavigate(tabId);
  };

  const onCloseSession = async (s: SessionSummary) => {
    // An exited session has no live shell to kill and its scrollback is already
    // archived — removing it is not a destructive act, so skip the confirm.
    if (s.exit_code === null) {
      const ok = await confirmUser(
        `Kill and remove "${s.name}"?`,
        "The shell and its scrollback will be discarded.",
      );
      if (!ok) return;
    }
    closeTabAndNavigate(`term:${s.id}`);
    try {
      try {
        await killSession(s.id);
      } catch {
        /* may already be dead */
      }
      await deleteSession(s.id);
    } catch (e) {
      showToast(`close failed: ${(e as Error).message}`, { kind: "error" });
    }
  };

  // App-level shortcuts are matched from the same registry the help dialog
  // renders. Browser-reserved alternatives and editable-surface contexts live
  // beside the binding instead of drifting between this handler and the UI.
  const onKeyDown = (e: KeyboardEvent) => {
    // "/" focuses the rail's session filter (WI-1736), unless a person is
    // already typing somewhere: an input, an editor or a terminal.
    if (e.key === "/" && !e.ctrlKey && !e.metaKey && !e.altKey) {
      const target = e.target instanceof HTMLElement ? e.target : null;
      const typing = target !== null && (
        target.isContentEditable
        || target.closest("input, textarea, select, .xterm, .monaco-editor") !== null
      );
      const search = document.querySelector<HTMLInputElement>("[data-rail-search]");
      if (!typing && search && search.offsetParent !== null) {
        e.preventDefault();
        search.focus();
        return;
      }
    }
    const shortcut = matchAppShortcut(e);
    if (!shortcut) return;

    if (shortcut.id === "open-command-palette") {
      e.preventDefault();
      setCommandPaletteOpen(true);
      return;
    }
    if (shortcut.id === "show-shortcut-help") {
      e.preventDefault();
      setShortcutsOpen(true);
      return;
    }
    if (shortcut.id === "editor-save") {
      // Monaco binds Ctrl/Cmd+S itself, and other inputs are not editors, so
      // the app handler only steps in when the keystroke lands OUTSIDE any
      // editable surface (the tab bar, the file tree, a split header) with an
      // editor tab active. That is exactly the case where the browser would
      // otherwise pop its Save-Page dialog.
      if (isEditableTarget(e.target)) return;
      const active = tabsStore.tabs.find((t) => t.id === tabsStore.active);
      if (active?.kind === "editor" && saveRegisteredEditor(active.id)) {
        e.preventDefault();
      }
      return;
    }
    if (shortcut.id === "toggle-places-rail") {
      // The rail is only a grid column on the desktop shell; below the narrow
      // breakpoint it is `display: none` and its collapse flag draws nothing,
      // so toggling it there would be an invisible keypress. The bottom bar's
      // "More" sheet is the phone equivalent of reaching the rail's places.
      e.preventDefault();
      placesRail.setCollapsed(!placesRail.collapsed());
      return;
    }
    if (shortcut.id === "new-terminal-session") {
      e.preventDefault();
      // Ctrl+Shift+T creates immediately with a cwd-derived name.
      void onCreate(undefined, undefined, false);
      return;
    }
    if (shortcut.id === "close-active-tab") {
      const active = tabsStore.active;
      if (active) {
        e.preventDefault();
        void requestCloseTab(active);
      }
      return;
    }
    if (shortcut.id === "next-tab" || shortcut.id === "previous-tab") {
      const tabs = tabsStore.tabs;
      if (tabs.length === 0) return;
      const idx = Math.max(
        0,
        tabs.findIndex((t) => t.id === tabsStore.active),
      );
      const delta = shortcut.id === "next-tab" ? 1 : -1;
      const next = tabs[(idx + delta + tabs.length) % tabs.length];
      if (next) {
        e.preventDefault();
        focusTab(next.id);
        navigate(urlForTab(next));
      }
    }
  };
  onMount(() => window.addEventListener("keydown", onKeyDown));
  onCleanup(() => window.removeEventListener("keydown", onKeyDown));

  return (
    <ShellActionsContext.Provider
      value={{ openCommandPalette: () => setCommandPaletteOpen(true) }}
    >
      <Show when={authState() === "authenticated"} fallback={
        <Show when={authState() === "unauthenticated"} fallback={<main class="login-loading">Checking your session…</main>}>
          <Show
            when={installMode() && !wizardDismissed()}
            fallback={
              <LoginScreen
                initialToken={getToken()}
                initialBase={getBase()}
                error={authError()}
                onAuthenticated={authenticate}
                onLogin={login}
              />
            }
          >
            <SetupWizard
              onSignIn={() => setWizardDismissed(true)}
              onAuthenticated={authenticate}
            />
          </Show>
        </Show>
      }>
      <div
        class="app"
        classList={{
          "app--rail-collapsed": !shellNarrow() && placesRail.collapsed(),
          // The phone bottom bar steps aside for a terminal; `.main` must give
          // back the room it reserved for the bar, or the terminal ends above
          // a band of nothing the height of a bar that is not there.
          "app--phone-nav-hidden": terminalScreenActive(),
        }}
        style={
          shellNarrow() || placesRail.collapsed()
            ? undefined
            : { "grid-template-columns": `${placesRail.width()}px 1fr` }
        }
      >
        <aside
          class="places-rail"
          aria-label="Places"
          hidden={placesRail.collapsed()}
        >
          <div class="places-brand">
            <span>Vogt</span>
            <button
              type="button"
              class="rail-collapse"
              aria-label="Hide the Places rail"
              title="Hide the Places rail (Ctrl/Cmd+B)"
              onClick={() => placesRail.setCollapsed(true)}
            >
              «
            </button>
          </div>
          <button type="button" class="rail-go-to" title="Go to… (Ctrl/Cmd+K)" onClick={() => setCommandPaletteOpen(true)}>Go to…</button>
          {/* B1: a pointer, not a second WaitingSession. Outage wins ties over
              a waiting session; "running" never earns a card. Click routes to
              the one waiting session's own terminal, or to Sessions when
              there is more than one or none to single out. */}
          <Show when={railAttention()}>
            {(attention) => (
              <a
                href={attention().href}
                class={`rail-attention${attention().outage ? " rail-attention--outage" : ""}`}
              >
                <span class="rail-attention-dot" aria-hidden="true" />
                <span class="rail-attention-body">
                  <span class="rail-attention-title">{attention().title}</span>
                  <span class="rail-attention-detail">{attention().detail}</span>
                </span>
              </a>
            )}
          </Show>
          <nav class="places-nav">
            <div class="places-group">
              <span class="places-group-label">Work</span>
              <a class={currentPlace("board") ? "active" : ""} aria-current={currentPlace("board") ? "page" : undefined} href={`#${surfaceHref(recentPlacesStore.places, "/board")}`}><span>Board</span><PlaceCount metric={placeMetrics.metrics.board} label="Board work items" /></a>
              <a class={currentPlace("backlog") ? "active" : ""} aria-current={currentPlace("backlog") ? "page" : undefined} href={`#${surfaceHref(recentPlacesStore.places, "/backlog")}`}><span>Backlog</span><PlaceCount metric={placeMetrics.metrics.backlog} label="Backlog candidates" /></a>
              <a class={currentPlace("inbox") ? "active" : ""} aria-current={currentPlace("inbox") ? "page" : undefined} href="#/inbox"><span>Inbox</span><PlaceCount metric={placeMetrics.metrics.inbox} label="active Inbox entries" tone="accent" filtered={placeMetrics.inboxFilter()} /></a>
            </div>
            <Show when={publicCfg()?.vogt?.configured}>
              <div class="places-group">
                <span class="places-group-label">Estate</span>
                <a class={currentPlace("projects") ? "active" : ""} aria-current={currentPlace("projects") ? "page" : undefined} href="#/projects"><span>Projects</span><PlaceCount metric={placeMetrics.metrics.projects} label="Projects" tone="drift" attention={placeMetrics.metrics.drift.value ?? 0} /></a>
                <a class={currentPlace("audit") ? "active" : ""} aria-current={currentPlace("audit") ? "page" : undefined} href="#/audit">Audit</a>
                <a class={currentPlace("community") ? "active" : ""} aria-current={currentPlace("community") ? "page" : undefined} href="#/community"><span>Community</span><Show when={(communityNeeds() ?? 0) > 0}><span class="community-badge attention" aria-label={`${communityNeeds()} threads need you`}>{communityNeeds()}</span></Show></a>
              </div>
            </Show>
            <div class="places-group">
              <span class="places-group-label">Machine</span>
              <a
                class={currentPlace("sessions") ? "active" : ""}
                aria-current={currentPlace("sessions") && !["git", "history", "oversight", "tasks", "gui", "assistant", "chat", "files"].includes(currentTool() ?? "") ? "page" : undefined}
                href="#/sessions"
              ><span>Sessions</span><PlaceCount metric={sessionMetric()} label="sessions" /><PlaceCount metric={{ value: sessionsStore.ready ? railTally().needs : null, state: sessionMetric().state }} label="sessions need you" tone="drift" /><PlaceCount metric={{ value: sessionsStore.ready ? railTally().running : null, state: sessionMetric().state }} label="running sessions" /></a>
              <a class={isCurrentTool(routeOutcome(), "files") ? "active" : ""} aria-current={isCurrentTool(routeOutcome(), "files") ? "page" : undefined} href="#/files">Files</a>
              <a class={isCurrentTool(routeOutcome(), "git") ? "active" : ""} aria-current={isCurrentTool(routeOutcome(), "git") ? "page" : undefined} href="#/g">Git</a>
              <a class={isCurrentTool(routeOutcome(), "oversight") ? "active" : ""} aria-current={isCurrentTool(routeOutcome(), "oversight") ? "page" : undefined} href="#/oversight">Oversight</a>
              <a class={isCurrentTool(routeOutcome(), "history") ? "active" : ""} aria-current={isCurrentTool(routeOutcome(), "history") ? "page" : undefined} href="#/history">History</a>
              <a class={isCurrentTool(routeOutcome(), "tasks") ? "active" : ""} aria-current={isCurrentTool(routeOutcome(), "tasks") ? "page" : undefined} href="#/tasks">Tasks</a>
              <Show when={guiEnabled()}><a class={isCurrentTool(routeOutcome(), "gui") ? "active" : ""} aria-current={isCurrentTool(routeOutcome(), "gui") ? "page" : undefined} href="#/gui">GUI stream</a></Show>
              <Show when={publicCfg()?.chat}><a class={isCurrentTool(routeOutcome(), "chat") ? "active" : ""} aria-current={isCurrentTool(routeOutcome(), "chat") ? "page" : undefined} href="#/chat">Chat</a></Show>
              <Show when={publicCfg()?.assistant_enabled}><a class={isCurrentTool(routeOutcome(), "assistant") ? "active" : ""} aria-current={isCurrentTool(routeOutcome(), "assistant") ? "page" : undefined} href="#/assistant">Assistant</a></Show>
            </div>
          </nav>
          <div
            class="places-rail-session-area"
            classList={{ "places-rail-session-area--sized": sessionArea.height() > 0 }}
            style={sessionArea.height() > 0 ? { height: `${sessionArea.height()}px` } : undefined}
            ref={sessionAreaEl}
          >
            <form
              role="search"
              class="rail-session-tools"
              onSubmit={(event) => event.preventDefault()}
            >
              <input
                type="search"
                class="rail-search"
                aria-label="Filter sessions"
                placeholder="Filter sessions"
                data-rail-search
                value={railQuery()}
                onInput={(event) => setRailQuery(event.currentTarget.value)}
                onKeyDown={(event) => {
                  if (event.key !== "Escape") return;
                  setRailQuery("");
                  event.currentTarget.blur();
                }}
              />
            </form>
            <div class="rail-session-list">
            <For
              each={railKeys()}
              fallback={<div class="empty">{railQuery() ? "No sessions match." : "No sessions yet."}</div>}
            >
              {(key) => (key.startsWith("head:") ? <Show when={railEntryByKey().get(key)} keyed>{(entry) => entry.kind === "head" && railSectionHead(entry)}</Show> : (() => { const row = createRailRowFields(railEntryByKey, key); const s = row.session;
                return (
                <>
                <div
                  role="link"
                  tabIndex={0}
                  draggable={true}
                  aria-current={tabsStore.active === `term:${s().id}` ? "page" : undefined}
                  aria-label={`${s().name}${isOversight(s()) ? ", oversight" : ""}, ${activityLabel(s().activity, s().exit_code)}`}
                  class={`session-row ${tabsStore.active === `term:${s().id}` ? "active" : ""} ${s().activity === "waiting-for-input" || row.section() === "needs" ? "waiting" : ""} ${isOversight(s()) ? "session-row--oversight" : ""} ${row.depth() === 1 ? "session-row--child" : ""} ${row.section() === "pinned" && railFinished(s()) ? "session-row--dimmed" : ""}`}
                  onDragStart={(event) => {
                    // Drag a session into the terminal workspace to mirror it as
                    // a split. The dedicated mime keeps the workspace from
                    // reacting to unrelated drags; the text/plain mirror lets a
                    // plain target still read the id. Touch/a11y: the ··· menu's
                    // "Add to current split" is the no-drag path.
                    if (event.dataTransfer) {
                      event.dataTransfer.effectAllowed = "copy";
                      event.dataTransfer.setData(SESSION_DND_MIME, s().id);
                      event.dataTransfer.setData("text/plain", s().id);
                    }
                  }}
                  onClick={() => {
                    setOpenMenuId(null);
                    clearBell(s().id);
                    openTerminalTab(s().id, s().name);
                    navigate(`/t/${s().id}`);
                  }}
                  onKeyDown={(event) => {
                    if (event.target !== event.currentTarget) return;
                    if (event.key !== "Enter" && event.key !== " ") return;
                    event.preventDefault();
                    setOpenMenuId(null);
                    clearBell(s().id);
                    openTerminalTab(s().id, s().name);
                    navigate(`/t/${s().id}`);
                  }}
                  onContextMenu={(e) => {
                    // rail-spec.md B2: right-click widens today's rename-only
                    // shortcut into the same menu the `···` trigger opens.
                    e.preventDefault();
                    setOpenMenuId(s().id);
                  }}
                  title={`${s().name}\ncwd: ${s().cwd}${sessionRuntimeHint(s()) ? `\n${sessionRuntimeHint(s())}` : ""}`}
                >
                  <span class={`activity-dot ${activityClass(s())}${belledSessions().has(s().id) ? " bell" : ""}`} title={activityLabel(s().activity, s().exit_code)} />
                  <div class="session-row-body">
                    <span class="name">
                      <Show when={row.tally()}>
                        <button
                          type="button"
                          class="session-caret"
                          aria-expanded={row.expanded() === true}
                          aria-label={`${row.expanded() ? "Fold" : "Show"} the sessions started by ${s().name}`}
                          onClick={(event) => {
                            event.stopPropagation();
                            toggleRailFolded(s().id);
                          }}
                          onKeyDown={(event) => event.stopPropagation()}
                        >{row.expanded() ? "▾" : "▸"}</button>
                      </Show>
                      <Show when={isOversight(s())}>
                        <span class="session-role-badge" title="Oversight session: supervises the others; pinned awake">oversight</span>
                      </Show>
                      <Show when={row.lifted()}>
                        {(parent) => (
                          <span class="session-lift" title={`Started by ${parent()}`}>↳ {parent()}</span>
                        )}
                      </Show>
                      {s().name}
                      <Show when={row.tally()}>
                        {(tally) => (
                          <span
                            class="session-tally"
                            title={`${tally().total} started by ${s().name}: ${tally().running} running, ${tally().needs} need you, ${tally().done} done`}
                          >
                            {tally().running}▶ {tally().needs}? {tally().done}✓
                          </span>
                        )}
                      </Show>
                      <span class="session-badges">
                        <For each={railBadges(s(), railNow())}>
                          {(badge) => (
                            <span class="session-badge" title={badge.label} aria-label={badge.label}>{badge.glyph}</span>
                          )}
                        </For>
                      </span>
                      {/* The work item it serves (WI-998): the engine's label,
                          named with the item's title and muted once the item
                          is finished. Opens the item, not the terminal. */}
                      <Show when={s().work_item}>
                        {(ref) => {
                          const facts = () => workItemFacts(ref());
                          const finished = () => {
                            const state = facts()?.state;
                            return state !== undefined && FINISHED_STATES.has(state);
                          };
                          return (
                            <a
                              class={`session-work-chip${finished() ? " session-work-chip--finished" : ""}`}
                              href={`#/w/${encodeURIComponent(ref())}`}
                              data-testid="session-work-chip"
                              title={
                                facts()
                                  ? `${ref()} — ${facts()!.title}${finished() ? ` (${facts()!.state})` : ""}`
                                  : ref()
                              }
                              onClick={(event) => {
                                event.stopPropagation();
                                setOpenMenuId(null);
                                openWorkItemTab(ref());
                              }}
                              onKeyDown={(event) => event.stopPropagation()}
                            >
                              ✦ {ref()}
                              {finished() ? ` · ${facts()!.state === "wont_do" ? "won't do" : facts()!.state}` : ""}
                            </a>
                          );
                        }}
                      </Show>
                      <Show when={permissionPostureLabel(s().permission_mode)}>
                        {(label) => (
                          <span
                            class={`session-posture${s().permission_mode === "bypass" ? " session-posture--bypass" : ""}`}
                            title={s().permission_mode === "bypass" ? "Started with no permission checks" : "Edits auto-accepted"}
                          >
                            {label()}
                          </span>
                        )}
                      </Show>
                    </span>
                    <span class={`state${s().activity === "waiting-for-input" ? " state--waiting" : ""}`}>
                      {sessionStateWord(s(), railNow(), sessionsStore.ready && !isConnected() ? sessionsStore.lastAnswerAt : null)}
                    </span>
                    <Show when={s().cwd}><span class="cwd">{s().cwd}</span></Show>
                  </div>
                  <button
                    type="button"
                    class="row-menu"
                    aria-haspopup="menu"
                    aria-expanded={openMenuId() === s().id}
                    aria-label={`More actions for ${s().name}`}
                    onClick={(e) => {
                      e.stopPropagation();
                      setOpenMenuId((current) => (current === s().id ? null : s().id));
                    }}
                  >···</button>
                </div>
                <div
                  class="row-menu-list"
                  role="menu"
                  aria-label={`Actions for ${s().name}`}
                  hidden={openMenuId() !== s().id}
                >
                  <button
                    type="button"
                    role="menuitem"
                    onClick={() => {
                      setOpenMenuId(null);
                      openTerminalTab(s().id, s().name);
                      navigate(`/t/${s().id}`);
                    }}
                  >Attach</button>
                  <button
                    type="button"
                    role="menuitem"
                    aria-label={`Open files at ${s().cwd || "the workspace"}`}
                    onClick={() => void onOpenFilesHere(s())}
                  >Open files here</button>
                  <button
                    type="button"
                    role="menuitem"
                    aria-label={`Open Git at ${s().cwd || "the workspace"}`}
                    onClick={() => onGitHere(s())}
                  >Git here</button>
                  <button
                    type="button"
                    role="menuitem"
                    aria-label={isBookmarked(s().id) ? `Remove bookmark from ${s().name}` : `Bookmark ${s().name}`}
                    onClick={() => {
                      setOpenMenuId(null);
                      toggleBookmark(s().id);
                    }}
                  >{isBookmarked(s().id) ? "Remove bookmark" : "Bookmark"}</button>
                  <button
                    type="button"
                    role="menuitem"
                    aria-label={`Duplicate ${s().name}`}
                    onClick={() => {
                      setOpenMenuId(null);
                      void onDuplicateSession(s());
                    }}
                  >Duplicate (same cwd)</button>
                  <button
                    type="button"
                    role="menuitem"
                    aria-label={`Add ${s().name} to the current split`}
                    onClick={() => onOpenBesideCurrent(s())}
                  >Add to current split</button>
                  <button
                    type="button"
                    role="menuitem"
                    onClick={() => {
                      setOpenMenuId(null);
                      void onRenameSession(s());
                    }}
                  >Rename</button>
                  <button
                    type="button"
                    role="menuitem"
                    aria-label={`Bind ${s().name} to a work item`}
                    title="Say which work item this session serves; the item then shows it as being worked by it"
                    onClick={() => onPickWorkItem(s())}
                  >{s().work_item ? "Bind to another work item…" : "Bind to work item…"}</button>
                  <Show when={s().work_item}>
                    {(ref) => (
                      <button
                        type="button"
                        role="menuitem"
                        aria-label={`Unbind ${s().name} from ${ref()}`}
                        onClick={() => {
                          setOpenMenuId(null);
                          void onBindWork(s(), null);
                        }}
                      >Unbind from {ref()}</button>
                    )}
                  </Show>
                  <Show when={s().activity === "hibernated"}>
                    <button
                      type="button"
                      role="menuitem"
                      aria-label={`Wake ${s().name}`}
                      onClick={() => {
                        setOpenMenuId(null);
                        void onHibernation(s(), "wake");
                      }}
                    >Wake</button>
                  </Show>
                  <Show when={s().conversation && s().exit_code === null && s().activity !== "hibernated"}>
                    <button
                      type="button"
                      role="menuitem"
                      aria-label={`Hibernate ${s().name}`}
                      title="Stop its processes to free memory; wake it later into the same conversation"
                      onClick={() => {
                        setOpenMenuId(null);
                        void onHibernation(s(), "hibernate");
                      }}
                    >Hibernate</button>
                  </Show>
                  <Show when={s().conversation && s().exit_code === null}>
                    <button
                      type="button"
                      role="menuitemcheckbox"
                      aria-checked={s().keep_awake === true}
                      aria-label={`Keep ${s().name} awake`}
                      title="Never hibernate it by policy, and wake it after a restart"
                      onClick={() => {
                        setOpenMenuId(null);
                        void onHibernation(s(), s().keep_awake ? "unpin" : "pin");
                      }}
                    >{s().keep_awake ? "✓ Keep awake" : "Keep awake"}</button>
                  </Show>
                  <Show when={sessionRoleAction(s())}>
                    {(action) => (
                      <button
                        type="button"
                        role="menuitem"
                        aria-label={`${action().label}: ${s().name}`}
                        title={action().title}
                        onClick={() => {
                          setOpenMenuId(null);
                          void onSetRole(s(), action().role);
                        }}
                      >{action().label}</button>
                    )}
                  </Show>
                  <div class="row-menu-list-sep" role="separator" />
                  <button
                    type="button"
                    role="menuitem"
                    class="danger"
                    aria-label={s().exit_code !== null ? `Remove ${s().name}` : `Close ${s().name}`}
                    onClick={() => {
                      setOpenMenuId(null);
                      void onCloseSession(s());
                    }}
                  >{s().exit_code !== null ? "Remove" : "Kill & remove"}</button>
                </div>
                </>
                );
              })())}
            </For>
            </div>
            <Show when={!shellNarrow()}>
              <span
                class="session-area-resize-handle"
                classList={{ dragging: sessionArea.dragging() }}
                role="separator"
                aria-orientation="horizontal"
                aria-label="Resize the running session list"
                aria-valuenow={Math.max(sessionArea.height(), SESSION_AREA_MIN_HEIGHT)}
                aria-valuemin={SESSION_AREA_MIN_HEIGHT}
                aria-valuemax={sessionAreaMax()}
                tabIndex={0}
                onPointerDown={(event) => {
                  const current = sessionAreaEl?.getBoundingClientRect().height ?? SESSION_AREA_MIN_HEIGHT;
                  sessionArea.beginResize(event, current, sessionAreaMax());
                }}
                onDblClick={() => sessionArea.reset()}
                onKeyDown={(event) => {
                  // Step from the value the handle reports. The drawn box can
                  // be shorter than that when the rail has no room left, and
                  // stepping from the box would never move.
                  const current = Math.max(sessionArea.height(), SESSION_AREA_MIN_HEIGHT);
                  const max = sessionAreaMax();
                  if (event.key === "ArrowUp") {
                    event.preventDefault();
                    sessionArea.setHeight(current - 24, max);
                  } else if (event.key === "ArrowDown") {
                    event.preventDefault();
                    sessionArea.setHeight(current + 24, max);
                  } else if (event.key === "Home") {
                    event.preventDefault();
                    sessionArea.reset();
                  }
                }}
              ></span>
            </Show>
          </div>
          <Show when={recentPlacesStore.places.length > 0}>
            <div class="places-recent" aria-label="Recent places">
              <button
                type="button"
                class="places-section-toggle places-section-label"
                aria-expanded={railSections.recent}
                onClick={() => setRailSection("recent", !railSections.recent)}
              >
                <span class="places-section-caret" aria-hidden="true">{railSections.recent ? "▾" : "▸"}</span>
                <span>Recent places</span>
              </button>
              <div hidden={!railSections.recent}>
              <For each={recentPlacesStore.places.filter((place) => place.path !== "/gui" || guiEnabled()).slice(0, 6)}>
                {(place) => <a href={`#${place.path}`}>{place.label}</a>}
              </For>
              </div>
            </div>
          </Show>
          <FileTree
            active={() => railSections.files}
            onOpen={() => navigate("/sessions")}
            promptPath={promptUser}
            confirmAction={confirmUser}
            onCreatePresetHere={(path) => { void onCreate(path); }}
            onError={(message) => showToast(message, { kind: "error" })}
            onNotify={(message) => showToast(message)}
          />
          <div class="places-rail-footer">
            <Show when={sessionsStore.hiddenCount > 0 || railSections.showHidden}>
              <button
                type="button"
                class="rail-hidden-toggle"
                aria-pressed={railSections.showHidden}
                onClick={() => {
                  setRailSection("showHidden", !railSections.showHidden);
                  void refreshSessions();
                }}
              >
                {railSections.showHidden
                  ? "Hide older sessions"
                  : `${sessionsStore.hiddenCount} older ${sessionsStore.hiddenCount === 1 ? "session" : "sessions"} hidden · Show`}
              </button>
            </Show>
            <button type="button" onClick={openSettings}>Settings</button>
            {/* Reachable from the failure state, which is the case it is for:
                a token that is wrong without being refused — pointed at the
                wrong base, or at an instance that answers 403 to everything —
                leaves the reader with panels full of errors and, before this,
                nothing to press. Goes out through `api.ts` so the transition
                is the same one a 401 takes. */}
            <button type="button" onClick={() => void signOutAndRevoke()}>Sign out</button>
            <span class={`rail-connection ${isConnected() ? "connected" : "offline"}`}>
              <span class="rail-connection-dot" aria-hidden="true" />
              {isConnected() ? "Connected" : "Offline"}
            </span>
          </div>
        </aside>
        {/* A sibling of the aside, not a child of it: the aside scrolls
            (`overflow-y: auto`), and per CSS an axis left at its initial
            `visible` while the other is scrolling computes to `auto` too —
            so a handle poking 4px past the aside's own right edge was being
            clipped by its parent's own scroll box, and every pointer event
            aimed at that sliver hit the aside underneath instead of the
            handle. Positioned here, against `.app`'s own `position:relative`,
            it is never inside anything that clips it. */}
        <Show when={!shellNarrow() && !placesRail.collapsed()}>
          <div
            class="rail-resize-handle"
            classList={{ dragging: placesRail.dragging() }}
            style={{ left: `${placesRail.width() - 4}px` }}
            role="separator"
            aria-orientation="vertical"
            aria-label="Resize the Places rail"
            aria-valuenow={placesRail.width()}
            aria-valuemin={180}
            aria-valuemax={420}
            tabIndex={0}
            onPointerDown={(event) => placesRail.beginResize(event)}
            onDblClick={() => placesRail.reset()}
            onKeyDown={(event) => {
              // The pointer drag has a keyboard equivalent, the same way a
              // Board card's Shift+Arrow move exists beside its drag: a
              // control reachable only by mouse is not reachable. Home is the
              // keyboard twin of the double-click that resets the width — the
              // escape hatch for a rail dragged somewhere the reader regrets.
              if (event.key === "ArrowLeft") {
                event.preventDefault();
                placesRail.setWidth(placesRail.width() - 16);
              } else if (event.key === "ArrowRight") {
                event.preventDefault();
                placesRail.setWidth(placesRail.width() + 16);
              } else if (event.key === "Home") {
                event.preventDefault();
                placesRail.reset();
              }
            }}
          />
        </Show>
        <main class="main">
          <Show when={demoManifest()}>
            {(manifest) => (
              <section class="demo-disclosure" aria-label="Public demo information">
                <div class="demo-disclosure-copy">
                  <strong>Demo data</strong>
                  <span>Writes stay in this browser tab and disappear when reset.</span>
                </div>
                <nav aria-label="Demo showcase links">
                  <a href="#/t/demo-build">Build + tests</a>
                  <a href="#/t/demo-agent">Agent review</a>
                  <a href="#/t/demo-logs">Incident view</a>
                  <a href="/mobile-demo.html" target="_blank" rel="noreferrer">Mobile app</a>
                  <a href="/demo-gui.html" target="_blank" rel="noreferrer">GUI stream</a>
                  <a
                    href={`https://github.com/TheDancingDeveloper-org/vogt/commit/${manifest().source_sha}`}
                    target="_blank"
                    rel="noreferrer"
                    title={`${manifest().source_ref}@${manifest().source_sha}`}
                  >
                    Source {manifest().source_sha.slice(0, 8)}
                  </a>
                </nav>
                <button type="button" onClick={() => resetDemoData()}>Reset demo</button>
              </section>
            )}
          </Show>
          {/* On a phone "Go to…" rides inline in each surface's own header
              row (SurfaceHeader, the terminal's phone header, the assistant's
              head). This standalone button is the fallback for the one screen
              with no header of its own: a route outcome (loading, not found,
              unavailable). */}
          <Show when={routeProblem()}>
            <button type="button" class="mobile-go-to" title="Go to… (Ctrl/Cmd+K)" onClick={() => setCommandPaletteOpen(true)}>
              Go to…
            </button>
          </Show>
          {/* The rail's own reopen affordance, in `main`'s own document flow
              rather than fixed to the viewport — fixed positioning put this
              on top of the connection-lost banner, which spans the same
              corner. A closed drawer has no width of its own to hold a
              button in, so this is the surface it gave the space back to. */}
          <Show when={!shellNarrow() && placesRail.collapsed()}>
            <button
              type="button"
              class="rail-reopen"
              aria-label="Show the Places rail"
              title="Show the Places rail (Ctrl/Cmd+B)"
              onClick={() => placesRail.setCollapsed(false)}
            >
              » Places
            </button>
          </Show>
          <Show when={!isConnected() && getToken()}>
            <div class="connection-banner">
              <div class="connection-banner-copy">
                <strong>Realtime connection lost</strong>
                <span>{sessionsError() || "Trying to reconnect to the session event stream."}</span>
              </div>
              <button type="button" onClick={() => void retryRealtimeConnection()}>
                Retry now
              </button>
            </div>
          </Show>
          {/* A place arrives over the network now. A chunk that fails
              to load costs *this* region and says so, rather than reaching the
              boundary at the root and replacing the whole product — the shell,
              the navigation and the places that did load are still usable, and
              the reader is told which part is missing. */}
          <ErrorBoundary
            fallback={(error) => (
              <div class="stable-place">
                <section class="route-outcome" role="alert">
                  <h1>This place could not be loaded</h1>
                  <p>
                    {error instanceof Error ? error.message : String(error)}
                  </p>
                  <p>
                    The rest of the app is still here. Reloading usually fixes
                    it — a deploy that swapped the files under an open tab is
                    the common cause.
                  </p>
                  <button type="button" onClick={() => window.location.reload()}>
                    Reload
                  </button>
                </section>
              </div>
            )}
          >
          <Show when={location.pathname === "/board"}>
            <div class="stable-place"><Board onError={(msg) => showToast(msg, { kind: "error" })} confirmAction={confirmUser} /></div>
          </Show>
          <Show when={location.pathname === "/backlog"}>
            <div class="stable-place"><Backlog onError={(msg) => showToast(msg, { kind: "error" })} /></div>
          </Show>
          <Show when={location.pathname === "/inbox"}>
            <div class="stable-place"><Inbox onError={(msg) => showToast(msg, { kind: "error" })} onNotice={(msg) => showToast(msg)} /></div>
          </Show>
          <Show when={location.pathname === "/projects"}>
            <div class="stable-place"><Projects onError={(msg) => showToast(msg, { kind: "error" })} /></div>
          </Show>
          <Show when={location.pathname === "/community"}>
            <div class="stable-place"><Community onError={(msg) => showToast(msg, { kind: "error" })} onNotice={(msg) => showToast(msg)} /></div>
          </Show>
          <Show when={location.pathname === "/audit"}>
            <div class="stable-place"><AuditBrowser onError={(msg) => showToast(msg, { kind: "error" })} /></div>
          </Show>
          <Show when={location.pathname.startsWith("/w/") && params.ref}>
            <div class="stable-place">
              <WorkItemDetail
                itemRef={decodeURIComponent(params.ref ?? "")}
                onError={(msg) => showToast(msg, { kind: "error" })}
              />
            </div>
          </Show>
          <Show when={location.pathname === "/setup"}>
            <div class="stable-place">
              <SetupSteps onError={(msg) => showToast(msg, { kind: "error" })} />
            </div>
          </Show>
          <Show when={routeProblem()} keyed>
            {(problem) => (
              <div class="stable-place">
                <RouteOutcomeView
                  title={problem.title}
                  message={problem.message}
                  onRecover={problem.kind === "loading" ? undefined : () => navigate("/sessions")}
                />
              </div>
            )}
          </Show>
          <div
            class="sessions-shell"
            style={{
              display:
                currentPlace("sessions") && !routeProblem() ? "flex" : "none",
            }}
          >
            <Sessions
              currentTool={currentTool()}
              guiEnabled={guiEnabled()}
              assistantEnabled={Boolean(publicCfg()?.assistant_enabled)}
              chatEnabled={Boolean(publicCfg()?.chat)}
              hasActiveWorkspace={sessionWorkspaceActive()}
              onCreateSession={(promptForName) =>
                void onCreate(undefined, undefined, promptForName)
              }
              sessionTemplates={allTemplates()}
              onLaunchTemplate={(template, promptForName) =>
                void launchTemplateDirect(template, promptForName)
              }
            >
              <div class="tab-view">
                {/* The terminal is xterm and the editor is Monaco; both are
                    fetched when a pane that needs one is opened. */}
                {/* Mount the editor workspace once and keep it in the DOM
                    behind display:none. Gating the mount on
                    `editorWorkspaceActive()` unmounted Monaco and the file tree
                    on every switch away, so their state (open folders, sidebar,
                    search) never actually retained. */}
                <Show when={isIDEMode}>
                  <div
                    class="retained-tab-pane"
                    data-tab-kind="editor-workspace"
                    style={{ display: editorWorkspaceActive() ? "flex" : "none" }}
                  >
                    <EditorWorkspace
                      promptPath={promptUser}
                      confirmAction={confirmUser}
                      onRequestCloseTab={(tabId) => void requestCloseTab(tabId)}
                      onNotify={(message, kind) => showToast(message, { kind })}
                    />
                  </div>
                </Show>
                <Show when={currentTool() === "files"}>
                  <div class="retained-tab-pane" data-tab-kind="files" style={{ display: "flex" }}>
                    <FilesPlace
                      promptPath={promptUser}
                      confirmAction={confirmUser}
                      onCreatePresetHere={(path) => { void onCreate(path); }}
                      onError={(msg) => showToast(msg, { kind: "error" })}
                      onNotify={(msg) => showToast(msg)}
                    />
                  </div>
                </Show>
                <For each={tabsStore.tabs.filter((tab) =>
                  tab.kind !== "workitem"
                    && !(isIDEMode && tab.kind === "editor")
                    && (tab.kind !== "terminal" || liveTerminals().includes(tab.id))
                    && shouldMountTab(
                      tab,
                      sessionWorkspaceActive() ? tabsStore.active : null,
                      shellNarrow(),
                    )
                )}>
                  {(t) => (
                    <div
                      class="retained-tab-pane"
                      data-tab-kind={t.kind}
                      data-tab-id={t.id}
                      style={{
                        display: tabsStore.active === t.id ? "flex" : "none",
                      }}
                    >
                  <Show when={t.kind === "terminal" && t}>
                    {(tab) => (
                      <TerminalWorkspace
                        tabId={tab().id}
                        sessionId={
                          (tab() as Extract<Tab, { kind: "terminal" }>).sessionId
                        }
                        parked={tabsStore.active !== t.id}
                        registerSend={(fn) => {
                          if (fn) senders.set(t.id, fn);
                          else senders.delete(t.id);
                        }}
                        registerActions={(a) => {
                          if (a) actions.set(t.id, a);
                          else actions.delete(t.id);
                        }}
                        confirmClosePane={(session) =>
                          confirmUser(
                            session
                              ? `Kill pane "${session.name}"?`
                              : "Kill pane?",
                            "The shell and its scrollback will be discarded.",
                          )
                        }
                        onError={(message) =>
                          showToast(message, { kind: "error" })
                        }
                        onNotify={(message, kind) =>
                          showToast(message, { kind })
                        }
                        onRestartExited={(session) =>
                          void onDuplicateSession(session)
                        }
                        onRemoveExited={(session) =>
                          void onCloseSession(session)
                        }
                        onTitle={(title) => renameTab(tab().id, title)}
                        onBell={(sessionId) => ringBell(sessionId)}
                        onMobileSessionChange={(sessionId) => {
                          openTerminalTab(sessionId, sessionsStore.sessions[sessionId]?.name ?? "terminal");
                          navigate(`/t/${sessionId}`, { replace: true });
                        }}
                        onMobileSessionUnavailable={() => {
                          showToast("That session is no longer available.", {
                            kind: "info",
                          });
                          navigate("/sessions", { replace: true });
                        }}
                      />
                    )}
                  </Show>
                  <Show when={t.kind === "editor" && !isIDEMode && t}>
                    {(tab) => (
                      <Editor
                        tabId={tab().id}
                        path={(tab() as Extract<Tab, { kind: "editor" }>).path}
                      />
                    )}
                  </Show>
                  <Show when={t.kind === "git" && t}>
                    {(tab) => (
                      <GitTab
                        repo={(tab() as Extract<Tab, { kind: "git" }>).repo}
                        confirmAction={confirmUser}
                      />
                    )}
                  </Show>
                  <Show when={t.kind === "gui"}>
                    <GuiTab
                      streamUrl={publicCfg()?.gui_stream_url ?? null}
                      onError={(msg) => showToast(msg, { kind: "error" })}
                    />
                  </Show>
                  <Show when={t.kind === "oversight"}>
                    <Oversight
                      onError={(msg) => showToast(msg, { kind: "error" })}
                      onOpenSession={(sessionId, label) => {
                        openTerminalTab(sessionId, label);
                        navigate(`/t/${sessionId}`);
                      }}
                    />
                  </Show>
                  <Show when={t.kind === "history"}>
                    <History
                      onError={(msg) => showToast(msg, { kind: "error" })}
                      confirmAction={confirmUser}
                      onOpenSession={(sessionId, label) => {
                        openTerminalTab(sessionId, label);
                        navigate(`/t/${sessionId}`);
                      }}
                    />
                  </Show>
                  <Show when={t.kind === "assistant"}>
                    <Assistant
                      assistantEnabled={Boolean(publicCfg()?.assistant_enabled)}
                      publicConfig={publicCfg()}
                      pendingHosted={!shellNarrow()}
                      onError={(msg) => showToast(msg, { kind: "error" })}
                      confirmAction={confirmUser}
                    />
                  </Show>
                  <Show when={t.kind === "chat" && publicCfg()?.chat}>
                    {(config) => (
                      <Chat
                        config={config()}
                        chatId={chatRouteId()}
                        onSelect={(id) => navigate(id ? `/chat/${id}` : "/chat")}
                        onOpenSession={(sessionId, label) => {
                          openTerminalTab(sessionId, label);
                          navigate(`/t/${sessionId}`);
                        }}
                        onError={(msg) => showToast(msg, { kind: "error" })}
                      />
                    )}
                  </Show>
                  <Show when={t.kind === "tasks"}>
                    <AgentTasks
                      onError={(msg) => showToast(msg, { kind: "error" })}
                      confirmAction={confirmUser}
                      registerDraftGuard={(guard) => {
                        taskDraftGuard = guard;
                      }}
                      onOpenSession={(sessionId, label) => {
                        openTerminalTab(sessionId, label);
                        navigate(`/t/${sessionId}`);
                      }}
                    />
                  </Show>
                    </div>
                  )}
                </For>
              </div>
            </Sessions>
          </div>
          </ErrorBoundary>
          <Show when={activeKind() === "terminal" && location.pathname.startsWith("/t/")}>
            <div class="app-modkey-row">
              <ModKeyRow
                send={(d) => activeSend(d)}
                onCopy={() => void activeCopy()}
                onPaste={() => void activePaste()}
                onSelectAll={() => activeSelectAll()}
                onFocusComposer={() => activeFocusComposer()}
              />
            </div>
          </Show>
        </main>
      </div>

      <nav class={`phone-bottom-nav${terminalScreenActive() ? " phone-bottom-nav--terminal" : ""}`} aria-label="Primary navigation">
        <a href="#/sessions" class={currentPlace("sessions") ? "active" : ""} aria-current={currentPlace("sessions") ? "page" : undefined} aria-label="Sessions"><span class="phone-nav-icon-slot"><svg class="phone-nav-icon" viewBox="0 0 24 24" aria-hidden="true"><rect x="3" y="4.5" width="18" height="15" rx="2.5" /><path d="M7.5 9.5l3 2.7-3 2.7M13.5 15h3.5" /></svg><PlaceCount metric={waitingSessionMetric()} label="sessions waiting for input" /></span><span class="phone-nav-label">Sessions</span></a>
        <a href="#/inbox" class={currentPlace("inbox") ? "active" : ""} aria-current={currentPlace("inbox") ? "page" : undefined} aria-label="Inbox"><span class="phone-nav-icon-slot"><svg class="phone-nav-icon" viewBox="0 0 24 24" aria-hidden="true"><path d="M3 13.5V7a2 2 0 012-2h14a2 2 0 012 2v6.5M3 13.5h5.2l1.6 2.5h4.4l1.6-2.5H21M3 13.5V17a2 2 0 002 2h14a2 2 0 002-2v-3.5" /></svg><PlaceCount metric={placeMetrics.metrics.inbox} label="active Inbox entries" tone="accent" filtered={placeMetrics.inboxFilter()} /></span><span class="phone-nav-label">Inbox</span></a>
        <a href={`#${surfaceHref(recentPlacesStore.places, "/board")}`} class={currentPlace("board") ? "active" : ""} aria-current={currentPlace("board") ? "page" : undefined} aria-label="Board"><span class="phone-nav-icon-slot"><svg class="phone-nav-icon" viewBox="0 0 24 24" aria-hidden="true"><rect x="3.5" y="4" width="4.6" height="11" rx="1.2" /><rect x="9.7" y="4" width="4.6" height="16" rx="1.2" /><rect x="15.9" y="4" width="4.6" height="7.5" rx="1.2" /></svg><PlaceCount metric={placeMetrics.metrics.board} label="Board work items" /></span><span class="phone-nav-label">Board</span></a>
        <a href={`#${surfaceHref(recentPlacesStore.places, "/backlog")}`} class={currentPlace("backlog") ? "active" : ""} aria-current={currentPlace("backlog") ? "page" : undefined} aria-label="Backlog"><span class="phone-nav-icon-slot"><svg class="phone-nav-icon" viewBox="0 0 24 24" aria-hidden="true"><path d="M8.5 6h12M8.5 12h12M8.5 18h12" /><circle cx="4.2" cy="6" r="1.1" /><circle cx="4.2" cy="12" r="1.1" /><circle cx="4.2" cy="18" r="1.1" /></svg><PlaceCount metric={placeMetrics.metrics.backlog} label="Backlog candidates" /></span><span class="phone-nav-label">Backlog</span></a>
        {/* The bar reaches four of eleven places; this fifth slot opens a sheet
            with the rest plus Settings and Sign out, so every place and both
            account actions are within two taps from any surface. */}
        <button
          type="button"
          class="phone-more-trigger"
          aria-haspopup="dialog"
          aria-expanded={moreSheetOpen()}
          onClick={() => setMoreSheetOpen(true)}
        ><span class="phone-nav-icon-slot"><svg class="phone-nav-icon phone-nav-icon--filled" viewBox="0 0 24 24" aria-hidden="true"><circle cx="5" cy="12" r="1.8" /><circle cx="12" cy="12" r="1.8" /><circle cx="19" cy="12" r="1.8" /></svg></span><span class="phone-nav-label">More</span></button>
      </nav>

      <Show when={moreSheetOpen()}>
        <Dialog
          label="More places and actions"
          dialogClass="phone-more-sheet"
          backdropClass="phone-more-sheet-backdrop"
          onClose={() => setMoreSheetOpen(false)}
          dismissOnBackdrop
        >
          <div class="phone-more-sheet-header">
            <h2>More</h2>
            <button
              type="button"
              class="phone-more-close"
              onClick={() => setMoreSheetOpen(false)}
            >Close</button>
          </div>
          <div class="phone-more-list">
            <For
              each={moreSheetItems({
                vogtConfigured: Boolean(publicCfg()?.vogt?.configured),
                guiEnabled: guiEnabled(),
                assistantEnabled: Boolean(publicCfg()?.assistant_enabled),
                chatEnabled: Boolean(publicCfg()?.chat),
              })}
            >
              {(item) =>
                item.kind === "place" ? (
                  <a href={item.href} onClick={() => setMoreSheetOpen(false)}>
                    {item.label}
                  </a>
                ) : (
                  <button
                    type="button"
                    onClick={() => {
                      setMoreSheetOpen(false);
                      if (item.id === "settings") openSettings();
                      else void signOutAndRevoke();
                    }}
                  >
                    {item.label}
                  </button>
                )
              }
            </For>
          </div>
        </Dialog>
      </Show>

      {/* A lazy component that is always mounted fetches its chunk at boot,
          which is no saving at all — and turns a flaky fetch of a dialog
          nobody opened into a failure of the whole shell (the first chunk split
          shipped exactly that: `Settings-*.js` failed to load on a phone and the top
          level error boundary replaced the product with its own message).
          These three mount when they open, which is what makes them lazy. */}
      <Show when={settingsOpen()}>
      <Settings
        open={settingsOpen()}
        onClose={() => {
          setSettingsOpen(false);
          if (location.pathname === "/settings") {
            settingsRouted = false;
            if (settingsHasHistoryReturn) {
              settingsHasHistoryReturn = false;
              navigate(-1);
            } else {
              navigate(settingsReturnUrl, { replace: true });
            }
          }
        }}
        onSaveWorkspaceLayout={() => onSaveWorkspaceLayout()}
        onRestoreWorkspaceLayout={(layoutId) => onRestoreWorkspaceLayout(layoutId)}
        onDeleteWorkspaceLayout={(layoutId) => onDeleteWorkspaceLayout(layoutId)}
        confirmAction={confirmUser}
        publicConfig={publicCfg()}
      />
      </Show>

      <Show when={promptReq()}>
        {(req) => (
          <Dialog
            title={req().title}
            onClose={() => {
              req().resolve(null);
              setPromptReq(null);
            }}
          >
            <input
              type="text"
              data-dialog-initial-focus
              value={promptDraft()}
              placeholder={req().placeholder ?? ""}
              onInput={(e) => setPromptDraft(e.currentTarget.value)}
              onKeyDown={(e) => {
                if (e.key === "Enter") {
                  req().resolve(promptDraft());
                  setPromptReq(null);
                }
              }}
            />
            <div class="modal-actions">
              <button
                type="button"
                onClick={() => {
                  req().resolve(null);
                  setPromptReq(null);
                }}
              >
                Cancel
              </button>
              <button
                type="button"
                onClick={() => {
                  req().resolve(promptDraft());
                  setPromptReq(null);
                }}
              >
                Save
              </button>
            </div>
          </Dialog>
        )}
      </Show>

      <Show when={confirmReq()}>
        {(req) => (
          <Dialog
            title={req().title}
            description={req().body}
            onClose={() => {
              req().resolve(false);
              setConfirmReq(null);
            }}
          >
            <div class="modal-actions">
              <button
                type="button"
                data-dialog-initial-focus
                onClick={() => {
                  req().resolve(false);
                  setConfirmReq(null);
                }}
              >
                Cancel
              </button>
              <button
                type="button"
                class="danger"
                onClick={() => {
                  req().resolve(true);
                  setConfirmReq(null);
                }}
              >
                Confirm
              </button>
            </div>
          </Dialog>
        )}
      </Show>

      <FeedbackCenter queue={feedback} />

      <CommandPalette
        open={commandPaletteOpen()}
        onClose={() => {
          setCommandPaletteOpen(false);
          setWorkItemPick(null);
        }}
        pickWorkItem={workItemPick()}
        onCreateSession={() => void onCreate()}
        onNewFile={() => setFileWorkflow("new")}
        onChooseFile={() => setFileWorkflow("open")}
        onOpenSettings={openSettings}
        guiEnabled={guiEnabled()}
        assistantEnabled={Boolean(publicCfg()?.assistant_enabled)}
        onShowShortcuts={() => setShortcutsOpen(true)}
        onError={(message) => showToast(message, { kind: "error" })}
        templates={availableTemplates()}
        onLaunchTemplate={(template) => void launchTemplateDirect(template)}
        onSaveWorkspaceLayout={() => onSaveWorkspaceLayout()}
        onRestoreWorkspaceLayout={(layoutId) => onRestoreWorkspaceLayout(layoutId)}
      />

      <Show when={fileWorkflow()} keyed>
        {(workflow) => (
          <FileWorkflowDialog
            workflow={workflow}
            onClose={() => setFileWorkflow(null)}
            onFileCreated={() => invalidateCommandPaletteProviders()}
            onOpenFile={(path) => {
              openEditorTab(path);
              navigate(`/e/${encodeURIComponent(path)}`);
            }}
          />
        )}
      </Show>

      <Show when={templateSelectorOpen()}>
        <TemplateSelector
          open={templateSelectorOpen()}
          onClose={() => {
            setTemplateSelectorOpen(false);
            setTemplateSelectorContext(null);
          }}
          onSelect={onTemplateSelect}
          templates={availableTemplates()}
          context={templateSelectorContext()}
        />
      </Show>

      <Show when={shortcutsOpen()}>
        <KeyboardShortcuts
          open={shortcutsOpen()}
          onClose={() => setShortcutsOpen(false)}
        />
      </Show>
      </Show>
    </ShellActionsContext.Provider>
  );
};

export default App;
