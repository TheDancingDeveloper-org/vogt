use std::{
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use parking_lot::Mutex;
use portable_pty::{CommandBuilder, PtySize};
use tokio::sync::{broadcast, watch, Notify};
use uuid::Uuid;
pub use vogt_engine_contract::{SessionSpec, SessionSummary};

use crate::{
    activity::{classify, strip_ansi, ActivityState},
    error::{ApiError, Result},
    events::{EventBus, ServerEvent},
    history::{ArchiveRecord, SessionHistory},
    scrollback::Scrollback,
    session_backend::SessionBackend,
};

/// Widest PTY a client may ask for, in columns.
pub const MAX_PTY_COLS: u16 = 500;
/// Tallest PTY a client may ask for, in rows.
pub const MAX_PTY_ROWS: u16 = 200;

/// Bring a `(cols, rows)` size into `1..=MAX_PTY_COLS` x `1..=MAX_PTY_ROWS`.
/// A client's resize, a stored size and a spec's size all pass through this
/// before they reach the agent's PTY or the engine's grid (WI-4567).
pub fn clamp_pty_size(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(1, MAX_PTY_COLS), rows.clamp(1, MAX_PTY_ROWS))
}

/// One chunk of PTY output. `pos` is the byte offset (in the lifetime stream)
/// at which `data` begins. Lets re-attaching clients de-duplicate scrollback
/// replay vs live broadcast.
#[derive(Debug, Clone)]
pub struct OutputChunk {
    pub pos: u64,
    pub data: Bytes,
}

pub struct Session {
    pub id: Uuid,
    pub name: Mutex<String>,
    pub created_at: time::OffsetDateTime,
    activity_changed_at: Mutex<time::OffsetDateTime>,
    ended_at: Mutex<Option<time::OffsetDateTime>>,
    pub cwd: String,
    command: Option<String>,
    idle_after_ms: u64,

    scrollback: Mutex<Scrollback>,
    /// The terminal the PTY output is parsed into, so the screen is read from
    /// a grid that has seen every byte rather than replayed from a tail of the
    /// ring (WI-990). `None` for a session restored from hibernation, which
    /// has only the tail it kept and renders by replaying that.
    terminal: Mutex<Option<crate::screen::Terminal>>,
    /// The screen a stopped session showed when its grid was shed
    /// (WI-4290): the text the screen route reads, with no grid behind it.
    settled: Mutex<Option<SettledScreen>>,
    /// The grid and ring of this stopped session have been shed.
    shed: AtomicBool,
    backend: Arc<dyn SessionBackend>,
    /// Cached child PID — `child` is taken by the wait task, so SIGKILL needs
    /// its own handle on Unix.
    pid: Option<u32>,

    output_tx: broadcast::Sender<OutputChunk>,
    /// The PTY's size as `(cols, rows)`, published so every attached socket
    /// tells its client when another client resizes the PTY (WI-1089).
    size_tx: watch::Sender<(u16, u16)>,
    spawned_at: Instant,
    last_output: Mutex<Option<Instant>>,
    /// When output last changed what the screen shows, which is what activity
    /// and quiet time are measured from: an identical repaint is not
    /// activity (WI-1090).
    screen_change: Mutex<crate::activity::ChangeClock>,
    activity: Mutex<ActivityState>,
    /// When `activity` last changed. Used by the idle-stall watcher to tell
    /// "just went idle" apart from "has been idle for a long time".
    activity_since: Mutex<Instant>,
    activity_epoch: AtomicU64,
    activity_notify: Notify,
    exit_code: Mutex<Option<i32>>,
    history_log_path: Option<PathBuf>,
    reader_done: AtomicBool,
    archive_started: AtomicBool,
    /// Wall-clock start of the current turn (see
    /// `SessionSummary::turn_started_at`).
    turn_started_at: Mutex<Option<time::OffsetDateTime>>,
    /// Wall-clock time of the last PTY output.
    last_output_at: Mutex<Option<time::OffsetDateTime>>,
    /// When the child first wrote anything. A pod session is silent from spawn
    /// until its CLI draws, so its first output moves it from `idle` to
    /// `running` and stamps `turn_started_at`; only a stamp a full quiet
    /// window after this one can be a turn (WI-4186).
    first_output_at: Mutex<Option<time::OffsetDateTime>>,
    /// The permission dialog on screen, while `awaiting-approval`.
    approval: Mutex<Option<crate::approval::Pending>>,
    /// The agent's own report that it is blocked on a person.
    blocked: Mutex<Option<vogt_engine_contract::BlockedReport>>,
    /// An automated line the guard could not erase: its text is still in the
    /// composer (WI-4459). Holds when it was marked, what was being typed, and
    /// is cleared once the background erase goes through.
    stranded: Mutex<Option<(time::OffsetDateTime, String)>>,
    /// Where this session's events go, so the guard can raise its notice.
    bus: EventBus,
    /// How far the standing blocked report has been addressed (WI-1314):
    /// one of the `UNBLOCK_*` steps. A new report resets it.
    unblock: std::sync::atomic::AtomicU8,
    /// A turn has begun since the blocked report was set, so an
    /// `AUTOPILOT: DONE` at the end of a turn is new, not the reporting
    /// reply's own sign-off (WI-1314).
    turn_since_report: AtomicBool,
    /// What the engine kept of this pod's uncommitted work before deleting
    /// it (WI-4132). Survives the stop so the list and the stop result can
    /// show the path.
    salvage: Mutex<Option<vogt_engine_contract::salvage::SalvageReport>>,
    /// The agent conversation this session runs, when its id is known
    /// (set by the registry right after spawn).
    conversation: Mutex<Option<vogt_engine_contract::AgentConversation>>,
    /// Pinned awake (see `SessionSummary::keep_awake`).
    keep_awake: AtomicBool,
    /// On autopilot (see `SessionSummary::autopilot`, WI-949).
    autopilot: AtomicBool,
    /// The project's agent policy (WI-1243), when the session carries one.
    /// The policy-check route reads it; a wake restores it from the record.
    policy: Mutex<Option<vogt_engine_contract::SessionPolicy>>,
    /// Times the engine told it to carry on.
    autopilot_nudges: std::sync::atomic::AtomicU32,
    /// Nominated to supervise other sessions (see `SessionSummary::role`,
    /// WI-957).
    oversight: AtomicBool,
    /// Set as the session is being hibernated: the exit that follows is not
    /// the session ending, so its record is kept and its history row says
    /// `hibernated`.
    hibernating: AtomicBool,
    /// When input was last written to the PTY. Every writer moves this,
    /// person or agent: the quiet clock and autopilot read it, and it
    /// cannot tell them apart.
    last_input: Mutex<Option<Instant>>,
    /// When a person last typed (WI-1289). Only the WebSocket path and a
    /// person-gated HTTP `/input` set it. Agent input does not, so it
    /// cannot keep a finished session on the default list.
    last_person_input_at: Mutex<Option<time::OffsetDateTime>>,
    /// The process tree's last resource sample (`resources`).
    resources: Mutex<Option<vogt_engine_contract::SessionResources>>,
    /// The template it was started from, when one was named.
    template: Mutex<Option<String>>,
    /// The work item it serves (see `SessionSummary::work_item`, WI-998).
    work_item: Mutex<Option<String>>,
    /// The session that started it (see `SessionSummary::supervisor`, WI-1521).
    supervisor: Mutex<Option<Uuid>>,
    /// Change kinds that wake it as an overseer (WI-1521).
    wake_on: Mutex<Vec<String>>,
    /// Its git tree, when it runs in one (WI-1324).
    workspace: Mutex<Option<vogt_engine_contract::Workspace>>,
    /// The session its work was handed to (WI-1251). Kept on the live session
    /// so a later hibernation records the handoff again: the record is
    /// rewritten from the session, and a forced wake must not forget it.
    superseded_by: Mutex<Option<String>>,
    /// The permission posture, when not the default (WI-926).
    permission_mode: Mutex<Option<String>>,
    /// Woken without the bypass it showed before hibernating (WI-2252).
    posture_lost_on_resume: AtomicBool,
    account: Mutex<Option<String>>,
    /// The non-default pod placement it was started with (WI-5002).
    pod_placement: Mutex<Option<vogt_engine_contract::EffectivePodPlacement>>,
    mcp_set: Mutex<Option<String>>,
    /// The estate-admin tier this session was granted, when it was (WI-4814).
    tier: Mutex<Option<String>>,
    /// Who asked this session to stop, and why, when someone did (WI-913).
    stop: Mutex<Option<vogt_engine_contract::StopRequest>>,
    /// What runs first in the session: `agent-auth` when the launch wrapper
    /// does (and will report its own stages), `direct` otherwise (WI-927).
    launcher: &'static str,
    /// The first byte of output has been seen and its timing recorded.
    first_output_seen: AtomicBool,
    /// The launch wrapper's report was accepted; a second is refused.
    launch_reported: AtomicBool,
    /// The OSC 7501 capability query has been answered once (WI-4321). A
    /// respawn builds a new `Session`, so the latch resets with it.
    status_query_answered: AtomicBool,
    /// Where the program's OSC 7501 report is kept while it runs, and the
    /// report last written there (WI-4499). `None` until the registry sets
    /// the state directory.
    report_store: Mutex<Option<ReportStore>>,
    /// Set when the launch wrapper reported `degraded`: the session started
    /// without its brokered credentials (WI-1812). Lives and dies with it.
    agent_auth_degraded: parking_lot::Mutex<Option<crate::launch::DegradedLaunch>>,
    /// The economics tailer's place in this session's transcript, and the
    /// snapshot it last produced (WI-1245).
    economics: parking_lot::Mutex<Option<crate::economics::Tail>>,
    economics_snapshot: parking_lot::Mutex<Option<vogt_engine_contract::SessionEconomics>>,
    /// The budget the session was started with (WI-1245 / C7).
    budget: Mutex<Option<vogt_engine_contract::SessionBudget>>,
    /// The soft warning has been typed (or is waiting for the prompt). Once,
    /// so a tick does not repeat it.
    budget_soft_sent: AtomicBool,
    /// The hard limit has been acted on. Once, so a wake does not hibernate
    /// the session again for a budget it already met.
    budget_hard_done: AtomicBool,
    /// The overseer has been told this session cannot be hibernated. In memory
    /// only: it is a notice, not a decision that must survive a restart, and it
    /// is deliberately not `budget_soft_sent`, which a soft warning sets first
    /// and which a wall-clock hard can fire before.
    budget_refusal_noted: AtomicBool,
    /// When the budget watcher last saw this session actually running, cleared
    /// whenever it is idle, at its prompt, at a permission dialog, or blocked.
    /// The budget's per-turn wall clock is measured from this, not from
    /// `turn_started_at`: a dialog resumes the same turn, so measuring from the
    /// turn would count the time a person spent answering it.
    budget_running_since: Mutex<Option<time::OffsetDateTime>>,
    /// Running time banked from stretches that have ended, for the
    /// whole-session wall clock (WI-1281). A pause banks the stretch instead of
    /// discarding it. Kept on the hibernation record, so a wake resumes it.
    budget_session_banked: Mutex<Duration>,
    /// A budget action (a soft warning or a hard stop) is due and waits for the
    /// prompt. While set, autopilot does not re-prompt the session, so it comes
    /// to rest at its prompt and the action lands at a turn boundary (WI-1281).
    budget_hold: AtomicBool,
    /// The provider's quota or usage limit is spent (WI-5057): autopilot skips
    /// the session until `resumes_at`, when the engine wakes it.
    quota_pause: Mutex<Option<vogt_engine_contract::QuotaPause>>,
    /// The last policy-hook refusal seen on screen and how many times in a
    /// row it appeared (WI-5057).
    policy_refusal: Mutex<Option<(String, u32)>>,
    /// A `ready` change has already been published for the current turn
    /// (WI-1519). Set when one is, cleared when the next turn starts, so a
    /// session that keeps idling does not announce readiness again.
    ready_announced: AtomicBool,
    /// When the agent declared itself done under autopilot this turn (WI-1518),
    /// RFC 3339. Set once per turn, so a re-render of the same screen does not
    /// declare it again; cleared when the next turn starts.
    done_at: Mutex<Option<String>>,
    /// What a Codex rollout said about this session's turns (WI-1576). Once
    /// a rollout is read, readiness and done come from it, not the screen.
    rollout: Mutex<crate::codex_rollout::RolloutTurns>,
}

/// What a stopped session keeps of its grid once it is shed (WI-4290): the
/// screen and the history above it as text, a few KiB where the grid held
/// cells for every history line.
struct SettledScreen {
    rendered: crate::screen::Rendered,
    history: Vec<String>,
}

impl SettledScreen {
    /// Keep the newest history lines whose text, with the screen's, fits in
    /// `keep_bytes`. The screen itself is always kept.
    fn new(rendered: crate::screen::Rendered, mut history: Vec<String>, keep_bytes: usize) -> Self {
        let mut total: usize = rendered.lines.iter().map(|l| l.len() + 1).sum();
        let keep_from = history
            .iter()
            .rposition(|line| {
                total += line.len() + 1;
                total > keep_bytes
            })
            .map_or(0, |i| i + 1);
        history.drain(..keep_from);
        history.shrink_to_fit();
        Self { rendered, history }
    }

    fn bytes(&self) -> usize {
        let lines = |v: &[String]| v.iter().map(|l| l.len()).sum::<usize>();
        lines(&self.rendered.lines)
            + lines(&self.history)
            + self.rendered.title.as_ref().map_or(0, String::len)
    }

    /// Up to `scrollback_lines` of history, newest last, as a replay of the
    /// same bytes with that many lines of history would give.
    fn render(&self, scrollback_lines: usize) -> (crate::screen::Rendered, Vec<String>) {
        let keep = scrollback_lines.min(crate::screen::MAX_SCROLLBACK_LINES);
        let from = self.history.len().saturating_sub(keep);
        (self.rendered.clone(), self.history[from..].to_vec())
    }
}

impl Session {
    pub fn name(&self) -> String {
        self.name.lock().clone()
    }

    /// `agent-auth` or `direct` (see the field).
    pub fn launcher(&self) -> &'static str {
        self.launcher
    }

    /// Claim the session's one launch report. True the first time only.
    pub fn mark_launch_reported(&self) -> bool {
        !self.launch_reported.swap(true, Ordering::AcqRel)
    }

    /// Why this session started without its brokered credentials, if it did.
    pub fn agent_auth_degraded(&self) -> Option<crate::launch::DegradedLaunch> {
        self.agent_auth_degraded.lock().clone()
    }

    pub fn set_agent_auth_degraded(&self, degraded: crate::launch::DegradedLaunch) {
        *self.agent_auth_degraded.lock() = Some(degraded);
    }

    pub fn activity(&self) -> ActivityState {
        *self.activity.lock()
    }

    /// How long the session has been continuously in its current activity
    /// state.
    pub fn activity_duration(&self) -> std::time::Duration {
        self.activity_since.lock().elapsed()
    }

    pub fn exit_code(&self) -> Option<i32> {
        *self.exit_code.lock()
    }

    /// Whether the child process is still running. An exited session stays
    /// in the registry (its scrollback is still readable) until deleted.
    pub fn is_alive(&self) -> bool {
        self.exit_code.lock().is_none()
    }

    /// Parse `bytes` of PTY output into the live grid. A session without one
    /// (restored from hibernation) has nothing to update.
    pub fn feed_terminal(&self, bytes: &[u8]) {
        let reported = match self.terminal.lock().as_mut() {
            Some(terminal) => {
                terminal.process(bytes);
                terminal.reported()
            }
            None => return,
        };
        self.persist_report(reported);
    }

    /// Keep the program's OSC 7501 report in `state_dir` from now on, so an
    /// engine restart that adopts this process can restore it (WI-4499). A
    /// report kept by an earlier process is dropped unless `restore`, when it
    /// is put back on the grid (an adopted pod is the same process).
    pub fn keep_reports_in(&self, state_dir: &std::path::Path, restore: bool) {
        let kept = restore
            .then(|| crate::hibernation::read_reported(state_dir, self.id))
            .flatten();
        let mut last = None;
        if let Some(status) = kept {
            let parsed = time::OffsetDateTime::parse(
                &status.set_at,
                &time::format_description::well_known::Rfc3339,
            );
            if let (Ok(set_at), Some(term)) = (parsed, self.terminal.lock().as_mut()) {
                let report = crate::screen::Reported {
                    state: status.state,
                    kind: status.kind,
                    progress: status.progress,
                    msg: status.msg,
                    title: status.title,
                    app: status.app,
                    id: status.id,
                    set_at,
                };
                // A report the adopted process already sent again is newer.
                if term.reported().is_none() {
                    term.restore_reported(report.clone());
                }
                last = term.reported();
            }
        } else {
            crate::hibernation::remove_reported(state_dir, self.id);
        }
        *self.report_store.lock() = Some(ReportStore {
            state_dir: state_dir.to_path_buf(),
            last,
        });
        let current = self.terminal.lock().as_ref().and_then(|t| t.reported());
        self.persist_report(current);
    }

    /// Write the report when it differs from the one last kept.
    fn persist_report(&self, reported: Option<crate::screen::Reported>) {
        let mut guard = self.report_store.lock();
        let Some(store) = guard.as_mut() else {
            return;
        };
        if store.last == reported {
            return;
        }
        match &reported {
            Some(r) => {
                let status = vogt_engine_contract::ReportedStatus {
                    state: r.state,
                    kind: r.kind.clone(),
                    progress: r.progress,
                    msg: r.msg.clone(),
                    title: r.title.clone(),
                    app: r.app.clone(),
                    id: r.id.clone(),
                    set_at: format_rfc3339(r.set_at),
                };
                if let Err(e) =
                    crate::hibernation::write_reported(&store.state_dir, self.id, &status)
                {
                    tracing::debug!(session = %self.id, error = %e, "could not keep the OSC 7501 report");
                }
            }
            None => crate::hibernation::remove_reported(&store.state_dir, self.id),
        }
        store.last = reported;
    }

    /// Answer an OSC 7501 capability query the grid has just seen (WI-4321).
    /// Claude Code asks once at startup and reports no state until it gets a
    /// reply. Written straight to the PTY: it is the engine talking, not
    /// input, so it must not move the input clocks. Call it outside the
    /// scrollback lock.
    pub fn answer_status_query(&self) {
        let owed = self
            .terminal
            .lock()
            .as_mut()
            .is_some_and(crate::screen::Terminal::take_query);
        // Once per process, and only to a Claude Code or Codex session: any
        // other program (a shell that cats a file) must not get engine bytes
        // injected into its input.
        if !owed
            || !matches!(self.agent().as_deref(), Some("claude" | "codex"))
            || self.status_query_answered.swap(true, Ordering::AcqRel)
        {
            return;
        }
        if let Err(e) = self.backend.write_input(crate::osc7501::QUERY_REPLY) {
            tracing::debug!(session = %self.id, error = %e, "OSC 7501 query reply failed");
        }
    }

    /// The program's own status report and its bell / notification hint, as
    /// the summary shows them. Neither survives the process: an exited
    /// session reports nothing.
    fn reported_status(
        &self,
    ) -> (
        Option<vogt_engine_contract::ReportedStatus>,
        Option<vogt_engine_contract::AttentionHint>,
    ) {
        if !self.is_alive() {
            return (None, None);
        }
        let guard = self.terminal.lock();
        let Some(term) = guard.as_ref() else {
            return (None, None);
        };
        let status = term
            .reported()
            .map(|r| vogt_engine_contract::ReportedStatus {
                state: r.state,
                kind: r.kind,
                progress: r.progress,
                msg: r.msg,
                title: r.title,
                app: r.app,
                id: r.id,
                set_at: format_rfc3339(r.set_at),
            });
        let hint = term
            .attention_hint()
            .map(|h| vogt_engine_contract::AttentionHint {
                source: h.source.to_string(),
                at: format_rfc3339(h.at),
            });
        (status, hint)
    }

    /// The program's own report, when it is current: the process is alive, the
    /// report was not cleared, and it is younger than `REPORT_STALE_AFTER`.
    fn live_report(&self) -> Option<crate::screen::Reported> {
        let report = self.terminal.lock().as_ref().and_then(|t| t.reported());
        current_report(self.is_alive(), report, time::OffsetDateTime::now_utc())
    }

    /// Reflow the live grid to the PTY's new size.
    pub fn resize_terminal(&self, rows: u16, cols: u16) {
        if let Some(terminal) = self.terminal.lock().as_mut() {
            terminal.resize(rows, cols);
        }
    }

    /// When the child exited, once it has.
    pub fn ended_at(&self) -> Option<time::OffsetDateTime> {
        *self.ended_at.lock()
    }

    /// Give back what a stopped session no longer needs (WI-4290): render
    /// the live grid once to text and drop it, cut the output ring to its
    /// last `keep_bytes`, and drop the economics tailer. The screen route and
    /// the session detail still answer, from what is kept. Does nothing for a
    /// live session, one being hibernated (its whole `Session` goes), or one
    /// already shed. True when it shed.
    pub fn shed_after_exit(&self, keep_bytes: usize) -> bool {
        if self.is_alive() || self.is_hibernating() {
            return false;
        }
        if self.shed.swap(true, Ordering::AcqRel) {
            return false;
        }
        // Lock order is scrollback, then terminal, as in the reader thread.
        let mut sb = self.scrollback.lock();
        let grid = self.terminal.lock().take();
        if let Some(mut grid) = grid {
            let (rendered, history) = grid.render(crate::screen::MAX_SCROLLBACK_LINES);
            *self.settled.lock() = Some(SettledScreen::new(rendered, history, keep_bytes));
        }
        sb.shed(keep_bytes);
        drop(sb);
        self.economics.lock().take();
        true
    }

    /// Whether the session still holds its live vt100 grid.
    pub fn has_live_grid(&self) -> bool {
        self.terminal.lock().is_some()
    }

    /// The output bytes this session holds in memory: its ring's allocation
    /// and the text of a shed screen. The live grid is not counted; see
    /// [`Self::has_live_grid`].
    pub fn retained_bytes(&self) -> usize {
        let ring = self.scrollback.lock().allocated();
        let screen = self.settled.lock().as_ref().map_or(0, SettledScreen::bytes);
        ring + screen
    }

    /// The current screen and the scrollback above it. From the live grid
    /// when the session has one — it has parsed every byte since spawn, so a
    /// diff-painting TUI's frame survives past the replay window (WI-990) —
    /// and otherwise by replaying the tail of the ring a hibernated session
    /// kept.
    pub fn render_screen(&self, scrollback_lines: usize) -> (crate::screen::Rendered, Vec<String>) {
        if let Some(terminal) = self.terminal.lock().as_mut() {
            return terminal.render(scrollback_lines);
        }
        if let Some(settled) = self.settled.lock().as_ref() {
            return settled.render(scrollback_lines);
        }
        let (bytes, rows, cols) = self.screen_source(crate::screen::SCREEN_REPLAY_BYTES);
        crate::screen::render_with_scrollback(&bytes, rows, cols, scrollback_lines)
    }

    /// The bytes and size to render the current screen from: the last
    /// `limit` bytes of the same scrollback ring attach replays (aligned to a
    /// ground-state boundary), and the PTY's current rows and cols.
    pub fn screen_source(&self, limit: usize) -> (Bytes, u16, u16) {
        let (rows, cols) = match self.backend.current_size() {
            Ok((rows, cols)) => (rows, cols),
            Err(_) => (24, 80),
        };
        let bytes = self.scrollback.lock().snapshot_tail(limit);
        (bytes, rows, cols)
    }

    pub fn command(&self) -> Option<String> {
        self.command.clone()
    }

    /// `created_at`, as the wire spells it.
    pub fn created_at_rfc3339(&self) -> String {
        format_rfc3339(self.created_at)
    }

    /// The child's pid, while the platform reported one.
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn conversation(&self) -> Option<vogt_engine_contract::AgentConversation> {
        self.conversation.lock().clone()
    }

    pub fn set_conversation(&self, conversation: Option<vogt_engine_contract::AgentConversation>) {
        *self.conversation.lock() = conversation;
    }

    pub fn keep_awake(&self) -> bool {
        self.keep_awake.load(Ordering::Acquire)
    }

    pub fn set_keep_awake(&self, keep: bool) {
        self.keep_awake.store(keep, Ordering::Release);
    }

    pub fn autopilot(&self) -> bool {
        self.autopilot.load(Ordering::Acquire)
    }

    pub fn set_autopilot(&self, on: bool) {
        self.autopilot.store(on, Ordering::Release);
    }

    /// When the agent declared itself done this turn (WI-1518), RFC 3339.
    pub fn done_at(&self) -> Option<String> {
        self.done_at.lock().clone()
    }

    /// Record that the agent declared itself done this turn (WI-1518). True
    /// the first time; false when this turn already carries the declaration.
    pub fn mark_done(&self, at: String) -> bool {
        let mut done = self.done_at.lock();
        if done.is_some() {
            return false;
        }
        *done = Some(at);
        true
    }

    /// Put a done declaration back onto a session that was just woken, without
    /// announcing it (WI-1518).
    pub fn restore_done_at(&self, at: Option<String>) {
        *self.done_at.lock() = at;
    }

    /// Fold rollout events into this session's turn state (WI-1576).
    pub(crate) fn apply_rollout(
        &self,
        events: &[crate::codex_rollout::RolloutEvent],
        replay: bool,
        since: i64,
    ) -> crate::codex_rollout::Outcome {
        self.rollout.lock().apply(events, replay, since)
    }

    /// Publish the `ready` a rollout's `task_complete` stands for. The rollout
    /// deduplicates by turn id, counting a screen `ready` as the first turn's.
    pub(crate) fn announce_rollout_ready(&self, bus: &EventBus) {
        self.ready_announced.store(true, Ordering::Release);
        bus.publish(ServerEvent::SessionReady { id: self.id });
    }

    /// A Codex rollout is driving this session's readiness and done (WI-1576).
    pub fn rollout_seen(&self) -> bool {
        self.rollout.lock().seen
    }

    /// The rollout says a turn is under way, or a goal continues idle turns
    /// on its own: either way autopilot must not nudge (WI-1576).
    pub fn rollout_own_loop(&self) -> bool {
        let turns = self.rollout.lock();
        turns.seen && (turns.running || turns.goal_active)
    }

    /// Since when the rollout has shown this session at rest, if it does
    /// (WI-4506).
    fn rollout_at_rest_since(&self) -> Option<time::OffsetDateTime> {
        self.rollout.lock().at_rest_since()
    }

    /// The project policy this session enforces, when it has one (WI-1243).
    pub fn policy(&self) -> Option<vogt_engine_contract::SessionPolicy> {
        self.policy.lock().clone()
    }

    pub fn set_policy(&self, policy: Option<vogt_engine_contract::SessionPolicy>) {
        *self.policy.lock() = policy;
    }

    pub fn budget(&self) -> Option<vogt_engine_contract::SessionBudget> {
        self.budget.lock().clone()
    }

    pub fn set_budget(&self, budget: Option<vogt_engine_contract::SessionBudget>) {
        *self.budget.lock() = budget;
    }

    pub fn budget_soft_sent(&self) -> bool {
        self.budget_soft_sent.load(Ordering::Acquire)
    }

    pub fn set_budget_soft_sent(&self, sent: bool) {
        self.budget_soft_sent.store(sent, Ordering::Release);
    }

    pub fn budget_hard_done(&self) -> bool {
        self.budget_hard_done.load(Ordering::Acquire)
    }

    pub fn set_budget_hard_done(&self, done: bool) {
        self.budget_hard_done.store(done, Ordering::Release);
    }

    pub fn budget_refusal_noted(&self) -> bool {
        self.budget_refusal_noted.load(Ordering::Acquire)
    }

    pub fn set_budget_refusal_noted(&self, noted: bool) {
        self.budget_refusal_noted.store(noted, Ordering::Release);
    }

    pub fn budget_running_since(&self) -> Option<time::OffsetDateTime> {
        *self.budget_running_since.lock()
    }

    /// Remember or forget when the budget's wall clock started counting.
    pub fn set_budget_running_since(&self, since: Option<time::OffsetDateTime>) {
        *self.budget_running_since.lock() = since;
    }

    /// Running time banked from finished stretches.
    pub fn budget_session_banked(&self) -> Duration {
        *self.budget_session_banked.lock()
    }

    pub fn set_budget_session_banked(&self, banked: Duration) {
        *self.budget_session_banked.lock() = banked;
    }

    /// The whole session's running time at `now`: what is banked, plus the
    /// stretch in progress.
    pub fn budget_session_running(&self, now: time::OffsetDateTime) -> Duration {
        let current = self
            .budget_running_since()
            .map(|since| {
                Duration::from_secs(
                    now.unix_timestamp()
                        .saturating_sub(since.unix_timestamp())
                        .max(0) as u64,
                )
            })
            .unwrap_or_default();
        self.budget_session_banked() + current
    }

    pub fn budget_hold(&self) -> bool {
        self.budget_hold.load(Ordering::Acquire)
    }

    pub fn set_budget_hold(&self, hold: bool) {
        self.budget_hold.store(hold, Ordering::Release);
    }

    /// The quota pause in force, if any (WI-5057).
    pub fn quota_pause(&self) -> Option<vogt_engine_contract::QuotaPause> {
        self.quota_pause.lock().clone()
    }

    /// Set or clear the quota pause. True when the state changed, so the
    /// caller raises its one notice on the transition only.
    pub fn set_quota_pause(&self, pause: Option<vogt_engine_contract::QuotaPause>) -> bool {
        let mut slot = self.quota_pause.lock();
        let changed = slot.is_some() != pause.is_some();
        *slot = pause;
        changed
    }

    /// Count one sighting of a policy-hook refusal line; the run of identical
    /// sightings so far. A different line restarts the count at 1.
    pub fn count_policy_refusal(&self, line: &str) -> u32 {
        let mut slot = self.policy_refusal.lock();
        let n = match slot.as_ref() {
            Some((last, n)) if last == line => n + 1,
            _ => 1,
        };
        *slot = Some((line.to_string(), n));
        n
    }

    /// Forget the refusal run (the session did something else).
    pub fn clear_policy_refusal(&self) {
        *self.policy_refusal.lock() = None;
    }

    pub fn role(&self) -> vogt_engine_contract::SessionRole {
        if self.oversight.load(Ordering::Acquire) {
            vogt_engine_contract::SessionRole::Oversight
        } else {
            vogt_engine_contract::SessionRole::Worker
        }
    }

    pub fn set_role(&self, role: vogt_engine_contract::SessionRole) {
        self.oversight.store(
            role == vogt_engine_contract::SessionRole::Oversight,
            Ordering::Release,
        );
    }

    pub fn autopilot_nudges(&self) -> u32 {
        self.autopilot_nudges.load(Ordering::Acquire)
    }

    /// Count one nudge; the new total.
    pub fn count_autopilot_nudge(&self) -> u32 {
        self.autopilot_nudges.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn is_hibernating(&self) -> bool {
        self.hibernating.load(Ordering::Acquire)
    }

    pub fn mark_hibernating(&self) {
        self.hibernating.store(true, Ordering::Release);
    }

    /// Note output that just arrived, settling it against the screen now
    /// unless the screen changed too recently to be worth fingerprinting.
    fn note_output(&self, at: Instant) {
        let interval = std::time::Duration::from_millis(self.idle_after_ms / 4).clamp(
            std::time::Duration::from_millis(50),
            std::time::Duration::from_secs(1),
        );
        let mut clock = self.screen_change.lock();
        if clock.output(at, interval) {
            clock.settle(|| self.terminal.lock().as_ref().map(|t| t.fingerprint()));
        }
    }

    /// When output last changed what the screen shows (see
    /// [`crate::activity::ChangeClock`]), settling any output still pending.
    pub fn last_change(&self) -> Option<Instant> {
        self.screen_change
            .lock()
            .settle(|| self.terminal.lock().as_ref().map(|t| t.fingerprint()))
    }

    /// The window title the program last set, from the live grid, or from
    /// the screen a stopped session kept.
    pub fn title(&self) -> Option<String> {
        if let Some(terminal) = self.terminal.lock().as_ref() {
            return terminal.title();
        }
        self.settled
            .lock()
            .as_ref()
            .and_then(|s| s.rendered.title.clone())
    }

    /// The agent CLI the session runs, from its conversation or its command.
    pub fn agent(&self) -> Option<String> {
        if let Some(conversation) = self.conversation() {
            return Some(conversation.agent);
        }
        let argv: Vec<String> = self
            .command
            .as_deref()?
            .split_whitespace()
            .map(str::to_string)
            .collect();
        crate::agent_cli::agent_name(&argv)
    }

    /// How long since any byte crossed the terminal: the last input, the
    /// last output of any kind, or the spawn, whichever is latest. What the
    /// hibernation policy weighs (WI-1090 review): an agent whose mid-turn
    /// animation changes only colours reads `idle` on the change clock, and
    /// a live turn must never be hibernated on that misreading.
    pub fn output_quiet_for(&self) -> std::time::Duration {
        let latest = [*self.last_input.lock(), *self.last_output.lock()]
            .into_iter()
            .flatten()
            .fold(self.spawned_at, |a, b| a.max(b));
        latest.elapsed()
    }

    /// The quiet window before a running session collapses to idle.
    pub fn idle_after(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.idle_after_ms)
    }

    /// How long since anything happened in the terminal: the last input,
    /// the last output that changed the screen, or the spawn, whichever is
    /// latest. What autopilot waits on before it nudges.
    pub fn quiet_for(&self) -> std::time::Duration {
        let latest = [*self.last_input.lock(), self.last_change()]
            .into_iter()
            .flatten()
            .fold(self.spawned_at, |a, b| a.max(b));
        latest.elapsed()
    }

    /// Last `n` bytes of scrollback (or fewer if the buffer holds less).
    pub fn tail(&self, n: usize) -> Bytes {
        Bytes::copy_from_slice(self.scrollback.lock().tail(n))
    }

    pub fn summary(&self) -> SessionSummary {
        // Read once: a guard taken inside the struct literal lives to the end
        // of the statement, so locking `exit_code` again for `alive` there
        // would deadlock (parking_lot mutexes are not re-entrant).
        let exit_code = self.exit_code();
        let sb = self.scrollback.lock();
        // An exited child is terminal whatever the cached state says: the
        // exit waiter stores the code a moment before it moves the activity,
        // and a summary read in between said `idle` beside an exit code.
        let activity = crate::activity::terminal_state(exit_code, self.stop_requested())
            .unwrap_or_else(|| *self.activity.lock());
        // A provider refused the turn and the CLI came back to its prompt: the
        // report the agent wrote is absent, so the screen is the only witness
        // (WI-4119). Reported through the same field, so the screen, digest and
        // oversight table all read `blocked` instead of `idle`.
        let (reported_status, attention_hint) = self.reported_status();
        let blocked = self
            .blocked()
            .or_else(|| self.stranded_report())
            .or_else(|| {
                matches!(
                    activity,
                    ActivityState::Idle | ActivityState::WaitingForInput
                )
                .then(|| crate::provider_error::detect(sb.tail(crate::provider_error::TAIL_BYTES)))
                .flatten()
                .map(|reason| vogt_engine_contract::BlockedReport {
                    reason,
                    items: Vec::new(),
                    since: format_rfc3339(*self.activity_changed_at.lock()),
                    ..Default::default()
                })
            });
        SessionSummary {
            pod_placement: self.pod_placement(),
            id: self.id,
            name: self.name.lock().clone(),
            activity,
            exit_code,
            alive: exit_code.is_none(),
            scrollback_bytes: sb.total_written(),
            cwd: self.cwd.clone(),
            command: self.command.clone(),
            created_at: format_rfc3339(self.created_at),
            activity_changed_at: format_rfc3339(*self.activity_changed_at.lock()),
            turn_started_at: self.turn_started_at.lock().map(format_rfc3339),
            last_output_at: self.last_output_at.lock().map(format_rfc3339),
            last_event_at: None,
            last_person_input_at: self.last_person_input_at.lock().map(format_rfc3339),
            approval: self.approval_prompt(),
            blocked,
            reported_status,
            attention_hint,
            conversation: self.conversation(),
            hibernation: None,
            salvage: self.salvage.lock().clone(),
            keep_awake: self.keep_awake(),
            autopilot: self.autopilot(),
            autopilot_nudges: self.autopilot_nudges(),
            quota_paused: self.quota_pause(),
            done_at: self.done_at(),
            role: self.role(),
            work_item: self.work_item(),
            supervisor: self.supervisor(),
            wake_on: self.wake_on(),
            workspace: self.workspace(),
            resources: self.resources.lock().clone(),
            template: self.template.lock().clone(),
            permission_mode: self.permission_mode.lock().clone(),
            posture_lost_on_resume: self.posture_lost_on_resume(),
            account: self.account.lock().clone(),
            mcp_set: self.mcp_set.lock().clone(),
            tier: self.tier(),
            stop: self.stop.lock().clone(),
            economics: self.economics_snapshot.lock().clone(),
            budget: self.budget(),
        }
    }

    /// Take the tailer's place so it can read the transcript off the runtime
    /// and hand it back through [`store_economics_tail`].
    pub(crate) fn take_economics_tail(&self) -> Option<crate::economics::Tail> {
        self.economics.lock().take()
    }

    /// Put the tailer's place back, with the snapshot the read produced.
    pub(crate) fn store_economics_tail(
        &self,
        tail: crate::economics::Tail,
        snapshot: Option<vogt_engine_contract::SessionEconomics>,
    ) {
        if snapshot.is_some() {
            *self.economics_snapshot.lock() = snapshot;
        }
        *self.economics.lock() = Some(tail);
    }

    /// The snapshot the tailer last produced, for the exit and hibernate paths.
    pub(crate) fn economics_snapshot(&self) -> Option<vogt_engine_contract::SessionEconomics> {
        self.economics_snapshot.lock().clone()
    }

    /// Record that the session was asked to stop, before anything signals
    /// it, so the exit that follows reads `stopped` (WI-913). The first
    /// request wins: a second kill of a stopping session does not rewrite
    /// who stopped it.
    pub fn request_stop(&self, mut request: vogt_engine_contract::StopRequest) {
        let mut stop = self.stop.lock();
        if stop.is_none() {
            request.at = format_rfc3339(time::OffsetDateTime::now_utc());
            request.reason = request
                .reason
                .map(|r| r.trim().chars().take(500).collect::<String>())
                .filter(|r| !r.is_empty());
            request.by = request
                .by
                .map(|b| b.trim().chars().take(200).collect::<String>())
                .filter(|b| !b.is_empty());
            *stop = Some(request);
        }
    }

    pub fn stop_requested(&self) -> bool {
        self.stop.lock().is_some()
    }

    /// `exited` / `errored` / `stopped`, once the child has exited.
    fn terminal_state(&self) -> Option<ActivityState> {
        crate::activity::terminal_state(self.exit_code(), self.stop_requested())
    }

    pub fn set_permission_mode(&self, mode: Option<String>) {
        *self.permission_mode.lock() = mode;
    }

    pub fn set_posture_lost_on_resume(&self, lost: bool) {
        self.posture_lost_on_resume.store(lost, Ordering::Relaxed);
    }

    pub fn posture_lost_on_resume(&self) -> bool {
        self.posture_lost_on_resume.load(Ordering::Relaxed)
    }

    pub fn set_pod_placement(
        &self,
        placement: Option<vogt_engine_contract::EffectivePodPlacement>,
    ) {
        *self.pod_placement.lock() = placement;
    }

    pub fn pod_placement(&self) -> Option<vogt_engine_contract::EffectivePodPlacement> {
        self.pod_placement.lock().clone()
    }

    pub fn set_account(&self, account: Option<String>) {
        *self.account.lock() = account;
    }

    pub fn set_mcp_set(&self, mcp_set: Option<String>) {
        *self.mcp_set.lock() = mcp_set;
    }

    pub fn set_tier(&self, tier: Option<String>) {
        *self.tier.lock() = tier;
    }

    pub fn tier(&self) -> Option<String> {
        self.tier.lock().clone()
    }

    pub fn account(&self) -> Option<String> {
        self.account.lock().clone()
    }

    pub fn set_template(&self, template: Option<String>) {
        *self.template.lock() = template;
    }

    pub fn template(&self) -> Option<String> {
        self.template.lock().clone()
    }

    pub fn set_work_item(&self, work_item: Option<String>) {
        *self.work_item.lock() = work_item;
    }

    pub fn work_item(&self) -> Option<String> {
        self.work_item.lock().clone()
    }

    pub fn set_supervisor(&self, supervisor: Option<Uuid>) {
        *self.supervisor.lock() = supervisor;
    }

    pub fn supervisor(&self) -> Option<Uuid> {
        *self.supervisor.lock()
    }

    pub fn set_wake_on(&self, wake_on: Vec<String>) {
        *self.wake_on.lock() = wake_on;
    }

    pub fn wake_on(&self) -> Vec<String> {
        self.wake_on.lock().clone()
    }

    /// When input last reached the PTY, a person's keystrokes or a typed nudge.
    pub fn last_input(&self) -> Option<Instant> {
        *self.last_input.lock()
    }

    pub fn set_workspace(&self, workspace: Option<vogt_engine_contract::Workspace>) {
        *self.workspace.lock() = workspace;
    }

    pub fn workspace(&self) -> Option<vogt_engine_contract::Workspace> {
        self.workspace.lock().clone()
    }

    pub fn set_superseded_by(&self, superseded_by: Option<String>) {
        *self.superseded_by.lock() = superseded_by;
    }

    pub fn superseded_by(&self) -> Option<String> {
        self.superseded_by.lock().clone()
    }

    pub fn set_resources(&self, resources: Option<vogt_engine_contract::SessionResources>) {
        *self.resources.lock() = resources;
    }

    /// What the session's agent reported it is blocked on, if anything.
    pub fn blocked(&self) -> Option<vogt_engine_contract::BlockedReport> {
        self.blocked.lock().clone()
    }

    /// Mark the session stranded: the guard typed `what` and could not erase
    /// it. Raises one notice on the transition, as a blocked report, so the
    /// push and the Inbox see it. Returns true when the mark was newly set.
    pub(crate) fn mark_stranded(&self, what: &str) -> bool {
        {
            let mut stranded = self.stranded.lock();
            if stranded.is_some() {
                return false;
            }
            *stranded = Some((time::OffsetDateTime::now_utc(), what.to_string()));
        }
        self.bus.publish(ServerEvent::SessionBlocked {
            id: self.id,
            blocked: self.stranded_report(),
        });
        true
    }

    /// The stranded mark is cleared once the erase has gone through. Publishes
    /// the session's state after the clear, so the feed, the Inbox and waiters
    /// stop reading it as blocked: the agent's own report if it has one, else
    /// none. Returns true when a mark was cleared.
    pub(crate) fn clear_stranded(&self) -> bool {
        if self.stranded.lock().take().is_none() {
            return false;
        }
        self.bus.publish(ServerEvent::SessionBlocked {
            id: self.id,
            blocked: self.blocked(),
        });
        true
    }

    /// The stranded mark, if any: when it was set and what was being typed.
    pub fn stranded_input(&self) -> Option<(time::OffsetDateTime, String)> {
        self.stranded.lock().clone()
    }

    /// A stranded line shows as the session's blocked report, so the rail and
    /// session status read it where they read a blocked agent.
    fn stranded_report(&self) -> Option<vogt_engine_contract::BlockedReport> {
        let (since, what) = self.stranded_input()?;
        Some(vogt_engine_contract::BlockedReport {
            reason: format!(
                "stranded input: an automated line ({what}) is in the composer; a dialog \
                 held back its Enter and could not be erased"
            ),
            items: vec![
                "answer or close the dialog on the session's screen; the line is erased once it is gone"
                    .to_string(),
                "if the text is not wanted, clear the composer by hand".to_string(),
            ],
            since: format_rfc3339(since),
            ..Default::default()
        })
    }

    /// Put a blocked report back onto a session that was just woken, without
    /// announcing it. `set_blocked` publishes, and a publish becomes a push, so
    /// restoring through it would page the operator again for a block they were
    /// already told about. The next hibernation re-reads whatever is here.
    pub fn restore_blocked(&self, report: Option<vogt_engine_contract::BlockedReport>) {
        *self.blocked.lock() = report;
        self.reset_unblock();
    }

    /// A report starts unaddressed, with no turn run since it was made.
    fn reset_unblock(&self) {
        self.unblock.store(UNBLOCK_NONE, Ordering::Release);
        self.turn_since_report.store(false, Ordering::Release);
    }

    /// Someone other than the engine addressed the standing blocked report:
    /// input over `/input` or a person's keystrokes (`resumes_turn` false),
    /// or an answer to the session's dialog (`resumes_turn` true). The report
    /// clears when the turn that acts on it ends (WI-1314). Input only counts
    /// once a turn has started after it, so input typed while the reporting
    /// turn still runs does not clear the report when that turn ends; an
    /// answer resumes the dialog's own turn, so that turn's end is enough.
    /// The engine's own writes (`write_input` alone) never call this.
    pub fn note_addressed(&self, resumes_turn: bool) {
        if self.blocked.lock().is_none() {
            return;
        }
        let step = if resumes_turn {
            UNBLOCK_ADDRESSING
        } else {
            UNBLOCK_ARMED
        };
        self.unblock.fetch_max(step, Ordering::AcqRel);
    }

    /// Record (or, with `None`, clear) the agent's blocked report and
    /// announce the change. Refused for a session whose child has exited:
    /// nothing is left to unblock.
    /// Record the archive made of this pod's uncommitted work (WI-4132).
    /// The session is usually already stopping; this is state for the list
    /// and the stop result, not a lifecycle change.
    pub fn set_salvage(&self, report: vogt_engine_contract::salvage::SalvageReport) {
        *self.salvage.lock() = Some(report);
    }

    pub fn salvage(&self) -> Option<vogt_engine_contract::salvage::SalvageReport> {
        self.salvage.lock().clone()
    }

    pub fn set_blocked(
        &self,
        report: Option<vogt_engine_contract::BlockedReport>,
        bus: &EventBus,
    ) -> Result<()> {
        if !self.is_alive() && report.is_some() {
            return Err(ApiError::Conflict(
                "the session has exited; there is nothing to block".into(),
            ));
        }
        let report = report.map(|r| stamp_report(self.id, r));
        *self.blocked.lock() = report.clone();
        self.reset_unblock();
        bus.publish(ServerEvent::SessionBlocked {
            id: self.id,
            blocked: report,
        });
        Ok(())
    }

    /// Report a session blocked after it has exited: what an exit says (a
    /// headless refusal, a quota wall) rather than what a live agent reports.
    /// `set_blocked` refuses an exited session, which is the case here.
    pub fn set_blocked_at_exit(&self, report: vogt_engine_contract::BlockedReport, bus: &EventBus) {
        let report = stamp_report(self.id, report);
        *self.blocked.lock() = Some(report.clone());
        bus.publish(ServerEvent::SessionBlocked {
            id: self.id,
            blocked: Some(report),
        });
    }

    /// The permission dialog on screen, as the wire shows it, with the
    /// countdown computed now.
    pub fn approval_prompt(&self) -> Option<vogt_engine_contract::ApprovalPrompt> {
        self.approval.lock().as_ref().map(|p| {
            let mut wire = p.to_wire(time::OffsetDateTime::now_utc());
            wire.key = approval_key(self.id, &wire.question);
            wire
        })
    }

    /// The dialog on the screen right now, read fresh from a render rather
    /// than from the last activity pass, so an answer is aimed at what is
    /// actually showing.
    ///
    /// When the rendered screen shows no dialog but the window title says the
    /// agent is awaiting approval, a synthetic permission dialog stands in
    /// (WI-1145). It carries no options, so an answer refuses before any key
    /// is written: the guard only needs to know a person must decide, not
    /// which choice to press.
    pub fn current_dialog(&self) -> Option<crate::approval::Detected> {
        let (rendered, scrollback) = self.render_screen(crate::approval::SCROLLBACK_CONTEXT_LINES);
        crate::approval::detect(&rendered.lines, &scrollback)
            .or_else(|| title_approval_dialog(self.title().as_deref()))
    }

    /// When the current turn began.
    pub fn turn_started_at(&self) -> Option<time::OffsetDateTime> {
        *self.turn_started_at.lock()
    }

    /// When the child first wrote output, if it has.
    pub fn first_output_at(&self) -> Option<time::OffsetDateTime> {
        *self.first_output_at.lock()
    }

    /// Snapshot scrollback plus the byte position immediately after the
    /// snapshot. Attached clients use the position to drop already-replayed
    /// broadcast chunks.
    pub fn snapshot(&self) -> (Bytes, u64) {
        let sb = self.scrollback.lock();
        (sb.snapshot(), sb.total_written())
    }

    /// Snapshot at most the last `limit` bytes of scrollback, aligned forward
    /// to a ground-state boundary. The position returned is still the
    /// absolute `total_written`, so a client that later attaches by cursor
    /// resumes without a gap. Copies only the tail while holding the lock,
    /// rather than up to the full ring.
    pub fn snapshot_tail(&self, limit: usize) -> (Bytes, u64) {
        let sb = self.scrollback.lock();
        (sb.snapshot_tail(limit), sb.total_written())
    }

    /// Snapshot only output newer than a client cursor. The boolean tells the
    /// client whether its existing terminal state must be reset.
    ///
    /// `tail_bytes` is the replay **budget** (F1, WI-125), and a live session
    /// answers from its grid rather than the raw ring (WI-121):
    ///
    /// - Warm reattach whose cursor is still retained and whose delta fits the
    ///   budget: the delta, byte-for-byte, with `reset: false`.
    /// - Anything else on a live session — a cold attach, a cursor that aged
    ///   out, or a delta over budget: the grid's frame (`reset: true`), the
    ///   current screen plus its scrollback as escape codes. That is a few KiB
    ///   where the raw path shipped up to the whole budget, and it carries the
    ///   frame a tail replay loses (WI-990).
    /// - A session with no live grid falls back to the bounded raw tail.
    ///
    /// The returned position is always `total_written`, unaffected by trimming
    /// the front, so the live stream resumes with no gap. When `tail_bytes` is
    /// `None` (the in-band resync path, which carries its own cursor) nothing
    /// is bounded and a retained delta stays byte-exact.
    pub fn snapshot_for_attach(
        &self,
        resume_from: Option<u64>,
        tail_bytes: Option<usize>,
    ) -> (Bytes, u64, bool) {
        // One guard for the whole snapshot. The reader thread pushes to the
        // ring and feeds the grid under this lock, so `pos` and the payload
        // describe the same instant. Reading `pos` and then building the
        // payload under a second acquisition let the reader land output in
        // between: the payload carried bytes past `pos`, the live stream
        // resumed from `pos`, and the client got those bytes twice (WI-891).
        let sb = self.scrollback.lock();
        let pos = sb.total_written();
        if let Some(cursor) = resume_from {
            if let Some(delta) = sb.snapshot_since(cursor) {
                // A retained delta within budget is byte-exact and appends
                // (reset:false), so a switch-away that produced little still
                // catches up without repainting the screen.
                let over = match tail_bytes {
                    Some(limit) => delta.len() > limit,
                    None => false,
                };
                if !over {
                    return (delta, pos, false);
                }
            }
            // Cold attach, an aged-out cursor, or a delta over budget: the
            // live grid's frame, not a tail of the raw ring (WI-121). The
            // frame is the current screen plus the scrollback the grid holds,
            // a few KiB where the raw tail was up to the whole budget.
        }
        // Lock order is scrollback, then terminal, as in the reader thread.
        // Only a copy of the grid is taken under the guard, so the copy and
        // `pos` describe the same instant (the WI-891 invariant: the payload
        // never carries bytes past `pos`). The frame is rendered from the
        // copy after the guard is gone: formatting a deep scrollback is the
        // slow part, and the reader thread, which needs the ring's lock for
        // every chunk, must not wait on it (WI-2699).
        if let Some(screen) = self.grid_copy() {
            drop(sb);
            #[cfg(test)]
            attach_render_hook::run();
            let frame = crate::screen::render_frame(&mut { screen });
            return (self.bounded_frame(frame, tail_bytes), pos, true);
        }
        // No live grid (a session restored without one): the bounded tail
        // replay, exactly as a hibernated attach does.
        let snapshot = match tail_bytes {
            Some(limit) => sb.snapshot_tail(limit),
            None => sb.snapshot(),
        };
        (snapshot, pos, true)
    }

    /// A copy of the live grid's screen, when this session has one.
    fn grid_copy(&self) -> Option<vt100::Screen> {
        self.terminal.lock().as_ref().map(|t| t.screen_copy())
    }

    /// The frame, cut to `tail_bytes` when one was given and the frame is
    /// larger. The cut keeps the tail — the visible screen is emitted last —
    /// and moves forward to a ground-state boundary, so it never starts inside
    /// an escape sequence. A frame is a few KiB in practice; the bound only
    /// bites for a grid holding a deep scrollback or a very small budget.
    fn bounded_frame(&self, frame: Vec<u8>, tail_bytes: Option<usize>) -> Bytes {
        let Some(limit) = tail_bytes else {
            return Bytes::from(frame);
        };
        if frame.len() <= limit {
            return Bytes::from(frame);
        }
        let mut sb = crate::scrollback::Scrollback::new(frame.len());
        sb.push(&frame);
        sb.snapshot_tail(limit)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<OutputChunk> {
        self.output_tx.subscribe()
    }

    /// Append bytes received from a remote session backend.  The offset is
    /// checked so reconnects may safely resend the tail which was not
    /// acknowledged by the engine, without duplicating bytes already stored.
    pub fn accept_remote_output(&self, offset: u64, data: &[u8]) -> Result<u64> {
        let mut sb = self.scrollback.lock();
        let next = sb.total_written();
        if offset > next {
            return Err(ApiError::BadRequest("agent output has a gap".into()));
        }
        let skip = (next - offset) as usize;
        if skip < data.len() {
            let fresh = Bytes::copy_from_slice(&data[skip..]);
            let pos = {
                sb.push(&fresh);
                self.feed_terminal(&fresh);
                sb.total_written() - fresh.len() as u64
            };
            let _ = self.output_tx.send(OutputChunk { pos, data: fresh });
        }
        Ok(sb.total_written())
    }

    /// Print an engine notice on the session's screen, as output, so every
    /// viewer and the scrollback see it (GH #1466). For host sessions only:
    /// a pod session's output offsets are the pod's.
    pub fn print_notice(&self, text: &str) {
        let notice = Bytes::from(format!("\r\n\x1b[1;33m[vogt] {text}\x1b[0m\r\n"));
        let mut sb = self.scrollback.lock();
        sb.push(&notice);
        self.feed_terminal(&notice);
        let pos = sb.total_written() - notice.len() as u64;
        let _ = self.output_tx.send(OutputChunk { pos, data: notice });
    }

    /// Current absolute output position, used by the WebSocket liveness probe
    /// to detect a socket that is open but no longer delivering output.
    pub fn scrollback_position(&self) -> u64 {
        self.scrollback.lock().total_written()
    }

    /// Whether the program in the PTY has bracketed paste on. False when
    /// the session keeps no grid.
    pub fn bracketed_paste(&self) -> bool {
        self.terminal
            .lock()
            .as_ref()
            .is_some_and(crate::screen::Terminal::bracketed_paste)
    }

    pub fn write_input(&self, data: &[u8]) -> std::io::Result<()> {
        *self.last_input.lock() = Some(Instant::now());
        self.backend.write_input(data)
    }

    /// Stamp that a person typed. Called only by the paths that already
    /// know the caller is a person (the WebSocket, and HTTP `/input` after
    /// `person_gate::is_person`). Agent writes go through `write_input`
    /// alone and leave this clock where it is.
    pub fn note_person_input(&self) {
        if let Some(term) = self.terminal.lock().as_mut() {
            term.clear_attention_hint();
        }
        *self.last_person_input_at.lock() = Some(time::OffsetDateTime::now_utc());
    }

    /// How long ago anything was last written to the session's input.
    pub fn input_age(&self) -> Option<Duration> {
        self.last_input.lock().map(|at| at.elapsed())
    }

    pub fn last_person_input_at(&self) -> Option<time::OffsetDateTime> {
        *self.last_person_input_at.lock()
    }
    pub fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let (cols, rows) = clamp_pty_size(cols, rows);
        self.backend.resize(cols, rows)?;
        // Reflow the grid to match, so a screen read before the program's own
        // repaint arrives is already the new size.
        self.resize_terminal(rows, cols);
        self.size_tx.send_if_modified(|size| {
            let changed = *size != (cols, rows);
            *size = (cols, rows);
            changed
        });
        Ok(())
    }

    /// Follow the PTY's `(cols, rows)`: the receiver's current value is the
    /// size now, and `changed()` fires on every resize that alters it.
    pub fn watch_size(&self) -> watch::Receiver<(u16, u16)> {
        self.size_tx.subscribe()
    }

    pub fn rename(&self, new_name: String) {
        *self.name.lock() = new_name;
    }

    pub fn kill(&self) -> Result<()> {
        // Prefer signalling by pid: the wait task has typically already taken
        // ownership of the `Child` to call `wait()`, leaving the Mutex empty.
        self.backend.signal_stop()
    }
}

fn format_rfc3339(ts: time::OffsetDateTime) -> String {
    ts.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| ts.to_string())
}

/// See `Session::report_store`.
struct ReportStore {
    state_dir: PathBuf,
    last: Option<crate::screen::Reported>,
}

pub struct SpawnedSession {
    pub session: Arc<Session>,
}

pub struct SpawnDefaults<'a> {
    pub default_shell: &'a str,
    pub auto_agent_auth: bool,
    pub agent_auth_helper: &'a Path,
    pub default_cwd: &'a Path,
    pub scrollback_bytes: usize,
    pub activity_idle_after_ms: u64,
    /// The session's credential for the on-demand secret broker, or
    /// `None` when the deployment declares nothing to broker.
    pub secret_broker: Option<crate::secret_broker::BrokerGrant>,
    /// The agent-auth manifest in force at this launch (WI-3491), handed to
    /// the helper as `ENGINE_AGENT_AUTH_SECRETS` in place of the engine's
    /// boot-time copy. `None` keeps the engine's own variable.
    pub agent_auth_manifest: Option<String>,
    /// The estate-admin tier this launch was granted, when it was (WI-4814):
    /// carried into the child's environment as `VOGT_AGENT_AUTH_TIER` and,
    /// when identity passthrough is `tier`, the tier identity.
    pub tier: Option<&'a str>,
    /// Called once the child has exited and its output is drained, after
    /// `SessionKilled` is published. The registry uses it to forget the
    /// hibernation record of a session that ended (rather than hibernated).
    pub on_exit: Option<ExitHook>,
}

/// See [`SpawnDefaults::on_exit`].
pub type ExitHook = Box<dyn FnOnce(&Session) + Send + 'static>;

fn command_display(spec: &SessionSpec, defaults: &SpawnDefaults<'_>) -> String {
    if let Some(argv) = spec.command.as_ref().filter(|argv| !argv.is_empty()) {
        return argv
            .iter()
            .map(|arg| shell_escape(arg))
            .collect::<Vec<_>>()
            .join(" ");
    }
    if defaults.auto_agent_auth {
        return format!("{} shell", defaults.agent_auth_helper.display());
    }
    defaults.default_shell.to_string()
}

fn shell_escape(arg: &str) -> String {
    if arg.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'=' | b'+')
    }) {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// Whether an environment variable the engine holds is a secret a child
/// process must never inherit.
///
/// A PTY session, GUI process or agent-task run inherits the engine's full
/// process environment by default (`CommandBuilder::new` copies the parent
/// env; `tokio::process::Command` likewise). That environment carries
/// `ENGINE_TOKEN`, `ENGINE_EXTRA_TOKENS_JSON` (every scoped token, plus any
/// paired core tokens), `ENGINE_ASSISTANT_API_KEY`, the STT/TTS keys, the
/// Infisical machine identity and `TAILSCALE_AUTH_KEY`. A caller holding only
/// the `sessions` capability could `echo $ENGINE_EXTRA_TOKENS_JSON` and take
/// every other token; prompt-injected agent content reads them for free. The
/// capability model collapses.
///
/// A denylist rather than an allowlist, so the pod's toolchain, locale and
/// agent configuration survive untouched — only credentials are dropped.
/// Caller-supplied `spec.env` is applied *after* this base and is intentional,
/// so it is never filtered here.
pub(crate) fn is_secret_env(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    k.starts_with("ENGINE_")
        || k.starts_with("INFISICAL_")
        || k == "TAILSCALE_AUTH_KEY"
        || k.contains("TOKEN")
        || k.contains("SECRET")
        || k.contains("PASSWORD")
        || k.contains("API_KEY")
}

/// Whether an environment variable names one specific child's prompt or task
/// artifact. The engine sets these per child (a session brief, a scheduled
/// task run); they must never be copied from the engine's own environment,
/// or a child that was given no brief inherits another run's brief path.
pub(crate) fn is_per_child_engine_env(key: &str) -> bool {
    matches!(
        key,
        "VOGT_ENGINE_AGENT_TASK_PROMPT_FILE"
            | "VOGT_ENGINE_AGENT_TASK_CONTEXT_FILE"
            | "VOGT_ENGINE_AGENT_TASK_ID"
            | "VOGT_ENGINE_AGENT_TASK_RUN_ID"
    )
}

/// The engine's own environment with the secrets and per-child artifact
/// variables stripped — the base a child process should start from before its
/// session/task variables are added.
pub(crate) fn sanitized_child_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    sanitized_from(std::env::vars_os())
}

/// [`sanitized_child_env`] over an explicit environment. The spawn builder
/// copies exactly this list, so a test can prove the whole base a child is
/// given, not only the name predicate.
fn sanitized_from<I>(vars: I) -> Vec<(std::ffi::OsString, std::ffi::OsString)>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    vars.into_iter()
        .filter(|(k, _)| match k.to_str() {
            Some(s) => !is_secret_env(s) && !is_per_child_engine_env(s),
            // A non-UTF-8 key cannot be one of our (ASCII-named) secrets.
            None => true,
        })
        .collect()
}

/// The engine-reserved environment variable a tier spawn carries (WI-4814):
/// `estate-admin` for a person-started oversight session on a lane that sets
/// `ENGINE_ESTATE_ADMIN_TIER`. A caller's `spec.env` is refused this name.
pub(crate) const AGENT_AUTH_TIER_ENV: &str = "VOGT_AGENT_AUTH_TIER";

/// The tier value the session record keeps, and the marker env above carries.
pub(crate) const ESTATE_ADMIN_TIER: &str = "estate_admin";

/// The engine env names holding the tier's own Infisical machine identity,
/// mapped into the ordinary `INFISICAL_CLIENT_*` names for a tier spawn
/// (WI-4814). They are identity, never helper config, so they are withheld
/// from the helper's re-grant below and mapped explicitly.
fn is_tier_identity_source_env(key: &str) -> bool {
    matches!(
        key.to_ascii_uppercase().as_str(),
        "ENGINE_AGENT_AUTH_TIER_INFISICAL_CLIENT_ID"
            | "ENGINE_AGENT_AUTH_TIER_INFISICAL_CLIENT_SECRET"
    )
}

/// Whether an environment variable is one the agent-auth helper (and only the
/// helper) is re-granted on top of [`sanitized_child_env`].
///
/// The default sanitisation strips the Infisical machine identity and the `ENGINE_AGENT_AUTH_*`
/// manifest from every child. The trusted helper needs exactly these to broker
/// the agent's tokens, and drops them again before it launches the user's
/// shell (`engine/deploy/agent-auth.sh`). This is a tight allowlist, not an
/// exemption from stripping: the broad engine secrets (`ENGINE_TOKEN`, the
/// scoped token set, the assistant/STT/TTS keys, `TAILSCALE_AUTH_KEY`) are
/// still withheld from the helper. The tier identity source variables are
/// withheld too: they are mapped to `INFISICAL_CLIENT_*` only for a tier spawn.
fn is_agent_auth_helper_env(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    !is_tier_identity_source_env(&k)
        && (matches!(
            k.as_str(),
            "INFISICAL_API_URL"
                | "INFISICAL_CLIENT_ID"
                | "INFISICAL_CLIENT_SECRET"
                | "ENGINE_INFISICAL_ENV"
        ) || k.starts_with("ENGINE_AGENT_AUTH_"))
}

/// The viewer Infisical machine identity the helper and the broker use.
fn agent_auth_identity_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os()
        .filter(|(k, _)| match k.to_str() {
            Some(s) => is_identity_env(s),
            None => false,
        })
        .collect()
}

/// The helper's non-identity configuration: the `ENGINE_AGENT_AUTH_*` manifest
/// and switch variables, minus the tier identity source names.
fn agent_auth_config_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os()
        .filter(|(k, _)| match k.to_str() {
            Some(s) => {
                let k = s.to_ascii_uppercase();
                k.starts_with("ENGINE_AGENT_AUTH_") && !is_tier_identity_source_env(&k)
            }
            None => false,
        })
        .collect()
}

/// The subset of the engine's environment the agent-auth helper is re-granted:
/// the brokering identity and manifest [`is_agent_auth_helper_env`] names, which
/// [`sanitized_child_env`] would otherwise have stripped.
pub(crate) fn agent_auth_helper_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os()
        .filter(|(k, _)| match k.to_str() {
            Some(s) => is_agent_auth_helper_env(s),
            None => false,
        })
        .collect()
}

/// The four Infisical machine-identity variables stripped from every child.
/// In identity-passthrough mode an opted-in deployment re-grants exactly
/// these to sessions so an operator can drive `infisical` directly against any
/// project; the broad engine credentials `is_secret_env` withholds stay stripped.
fn is_identity_env(key: &str) -> bool {
    matches!(
        key.to_ascii_uppercase().as_str(),
        "INFISICAL_API_URL"
            | "INFISICAL_CLIENT_ID"
            | "INFISICAL_CLIENT_SECRET"
            | "ENGINE_INFISICAL_ENV"
    )
}

/// Parse the `ENGINE_AGENT_AUTH_IDENTITY_PASSTHROUGH` switch. Off unless
/// explicitly truthy, so the manifest-brokered model stays the default.
fn identity_passthrough_from(value: Option<&str>) -> bool {
    matches!(
        value.map(str::trim),
        Some("1") | Some("true") | Some("TRUE") | Some("yes") | Some("on")
    )
}

/// How the deployment scopes identity passthrough (WI-4814): full passthrough
/// (`1`/`true`), tier-only passthrough (`tier`), or the brokered default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentityPassthrough {
    Off,
    Full,
    Tier,
}

fn identity_passthrough_mode_from(value: Option<&str>) -> IdentityPassthrough {
    match value.map(str::trim) {
        Some("tier") | Some("TIER") => IdentityPassthrough::Tier,
        Some(v) if identity_passthrough_from(Some(v)) => IdentityPassthrough::Full,
        _ => IdentityPassthrough::Off,
    }
}

fn identity_passthrough_mode() -> IdentityPassthrough {
    identity_passthrough_mode_from(
        std::env::var("ENGINE_AGENT_AUTH_IDENTITY_PASSTHROUGH")
            .ok()
            .as_deref(),
    )
}

/// Whether this deployment hands the tier identity to tier spawns only
/// (`ENGINE_AGENT_AUTH_IDENTITY_PASSTHROUGH=tier`, WI-4814).
pub(crate) fn tier_identity_passthrough_enabled() -> bool {
    identity_passthrough_mode() == IdentityPassthrough::Tier
}

/// The auth mode a session actually runs in, as its brief states it
/// (WI-5134, WI-5135): `identity` when the spawn keeps an Infisical machine
/// identity, else `brokered`. A host spawn keeps the full identity under
/// `Full`; a tiered spawn (host or pod) keeps the tier identity under `Tier`;
/// a pod never gets the full identity, so `Full` alone leaves it brokered.
fn live_auth_mode_from(mode: IdentityPassthrough, on_pod: bool, tiered: bool) -> &'static str {
    match mode {
        IdentityPassthrough::Full if !on_pod => "identity",
        IdentityPassthrough::Tier if tiered => "identity",
        _ => "brokered",
    }
}

/// The brief line naming the session's live auth mode (WI-5134).
pub(crate) fn auth_mode_brief_line(on_pod: bool, tiered: bool) -> String {
    auth_mode_brief_line_from(identity_passthrough_mode(), on_pod, tiered)
}

fn auth_mode_brief_line_from(mode: IdentityPassthrough, on_pod: bool, tiered: bool) -> String {
    match live_auth_mode_from(mode, on_pod, tiered) {
        "identity" => "\n\nAuth mode: identity (the Infisical machine identity is in this \
                       session; `infisical` and `secret get|set` work directly)"
            .to_string(),
        _ => format!(
            "\n\nAuth mode: brokered ({}; use `secret get|set` or \
             session_grant_request)",
            if on_pod {
                "pod sessions default to brokered"
            } else {
                "the machine identity is stripped from this session"
            }
        ),
    }
}

type EnvPairs = Vec<(std::ffi::OsString, std::ffi::OsString)>;

/// The Infisical identity a spawn is given, by passthrough mode (WI-4814):
/// - the agent-auth helper always gets the broker identity, except a tier
///   spawn under `tier` mode, which gets the tier identity instead;
/// - `Full` additionally hands every spawn the full identity;
/// - `Tier` hands the tier identity to a tier spawn only;
/// - a non-tier spawn never receives the tier identity.
fn spawn_identity_env(
    mode: IdentityPassthrough,
    helper: bool,
    tier: bool,
    broker: impl FnOnce() -> EnvPairs,
    tier_identity: impl FnOnce() -> EnvPairs,
    full: impl FnOnce() -> EnvPairs,
) -> EnvPairs {
    let mut out = EnvPairs::new();
    if helper {
        if mode == IdentityPassthrough::Tier && tier {
            out.extend(tier_identity());
            return out;
        }
        out.extend(broker());
    }
    match mode {
        IdentityPassthrough::Full => out.extend(full()),
        IdentityPassthrough::Tier if tier && !helper => out.extend(tier_identity()),
        _ => {}
    }
    out
}

/// The Infisical identity variables re-granted to a session in identity-
/// passthrough mode (`Full`), which [`sanitized_child_env`]
/// would otherwise have stripped.
pub(crate) fn identity_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    std::env::vars_os()
        .filter(|(k, _)| match k.to_str() {
            Some(s) => is_identity_env(s),
            None => false,
        })
        .collect()
}

/// The tier's own Infisical identity, mapped onto the ordinary
/// `INFISICAL_CLIENT_*` names for a tier spawn (WI-4814): the API URL and
/// environment come from the engine's shared identity; the client id and
/// secret come from the tier-only engine variables.
pub(crate) fn tier_identity_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os()
        .filter(|(k, _)| match k.to_str() {
            Some(s) => matches!(
                s.to_ascii_uppercase().as_str(),
                "INFISICAL_API_URL" | "ENGINE_INFISICAL_ENV"
            ),
            None => false,
        })
        .collect();
    for (source, target) in [
        (
            "ENGINE_AGENT_AUTH_TIER_INFISICAL_CLIENT_ID",
            "INFISICAL_CLIENT_ID",
        ),
        (
            "ENGINE_AGENT_AUTH_TIER_INFISICAL_CLIENT_SECRET",
            "INFISICAL_CLIENT_SECRET",
        ),
    ] {
        if let Some(value) = std::env::var_os(source) {
            env.push((std::ffi::OsString::from(target), value));
        }
    }
    env
}

/// Is the child command's program the configured agent-auth helper? A session
/// launched with an explicit `spec.command` reaches the helper on its own when
/// the "(protected)" templates run `agent-auth run -- <cli>` — and agent
/// frameworks, subagents and worktree sessions launch it the same way. Such a
/// child needs the broker manifest re-granted just like the engine-chosen
/// `<helper> shell` path; without it the child starts with the
/// `ENGINE_AGENT_AUTH_*` variables already stripped by [`is_secret_env`], brokers
/// nothing, and `agent-auth.sh` unsets `VOGT_HTTP_TOKEN` — a session with no
/// Vogt/git/gh credentials. The templates name the helper either by its full
/// configured path or by just its basename on `PATH`, so accept both (#727).
pub(crate) fn is_agent_auth_helper_command(argv0: &str, helper: &Path) -> bool {
    Path::new(argv0) == helper
        || helper
            .file_name()
            .is_some_and(|base| Path::new(argv0) == Path::new(base))
}

/// Spawn a PTY-backed session running `spec.command` (or the default shell if
/// `None`). Starts the reader thread, the exit waiter, and the activity watcher.
///
/// `id` is allocated by the caller: the registry needs it before the spawn so
/// per-session artifacts (the prompt file) can be named for the session and
/// exist by the time the child's first line runs.
pub fn spawn(
    id: Uuid,
    spec: &SessionSpec,
    defaults: SpawnDefaults<'_>,
    bus: EventBus,
    history: Option<Arc<SessionHistory>>,
) -> Result<SpawnedSession> {
    let pty_system = portable_pty::native_pty_system();
    let (cols, rows) = clamp_pty_size(spec.cols.unwrap_or(80), spec.rows.unwrap_or(24));
    let size = PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    };
    let pair = pty_system
        .openpty(size)
        .map_err(|e| ApiError::Pty(format!("openpty: {e}")))?;

    // Whether this spawn is the trusted agent-auth helper itself (rather than a
    // caller command or a bare shell). The helper brokers agent tokens out of
    // Infisical and needs the machine identity that is otherwise stripped; it is
    // re-granted below and drops it again before it execs the user's shell.
    let mut spawning_agent_auth_helper = false;
    let mut cmd = match spec.command.as_ref() {
        Some(argv) if !argv.is_empty() => {
            // A command-launched session whose program IS the agent-auth helper
            // (the "(protected)" templates run `agent-auth run -- <cli>`, and
            // subagents/frameworks/worktree sessions do the same) must broker the
            // same token set as the engine-chosen `shell` path — see
            // is_agent_auth_helper_command (#727). Otherwise the manifest is
            // stripped and the child ends up with no VOGT_HTTP_TOKEN.
            spawning_agent_auth_helper =
                is_agent_auth_helper_command(&argv[0], defaults.agent_auth_helper);
            let mut c = CommandBuilder::new(&argv[0]);
            for a in &argv[1..] {
                c.arg(a);
            }
            c
        }
        _ if defaults.auto_agent_auth => {
            spawning_agent_auth_helper = true;
            let mut c = CommandBuilder::new(defaults.agent_auth_helper);
            c.arg("shell");
            c
        }
        _ => CommandBuilder::new(defaults.default_shell),
    };
    let cwd = spec
        .cwd
        .as_deref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| defaults.default_cwd.to_path_buf());
    let cwd_display = cwd.to_string_lossy().into_owned();
    cmd.cwd(cwd);
    // Start from the engine's environment with the credentials stripped
    // A child session/agent must not inherit ENGINE_TOKEN, the scoped
    // token set, the assistant API key, the Infisical identity or the
    // tailscale key. env_clear() drops the default parent-env copy; we then
    // repopulate the non-secret variables the pod's shells and agents need.
    cmd.env_clear();
    for (k, v) in sanitized_child_env() {
        cmd.env(k, v);
    }
    // The agent-auth helper is the one child that legitimately needs the
    // brokering identity the sanitiser strips: it reads the Infisical machine identity
    // and the ENGINE_AGENT_AUTH_* manifest to mint the agent's git/gh/MCP
    // tokens, then unsets them before it launches the user's shell. Re-grant
    // exactly those variables — and only to the helper command, never to a
    // caller command or a bare shell.
    let mode = identity_passthrough_mode();
    let has_tier = defaults.tier.is_some();
    for (k, v) in spawn_identity_env(
        mode,
        spawning_agent_auth_helper,
        has_tier,
        || agent_auth_identity_env().into_iter().collect(),
        tier_identity_env,
        identity_env,
    ) {
        cmd.env(k, v);
    }
    if spawning_agent_auth_helper {
        for (k, v) in agent_auth_config_env() {
            cmd.env(k, v);
        }
        if let Some(manifest) = defaults.agent_auth_manifest.as_ref() {
            cmd.env("ENGINE_AGENT_AUTH_SECRETS", manifest);
        }
    }
    // The tier marker travels with every tier spawn, whatever the identity
    // passthrough mode: tooling reads it to know this session is tiered.
    if let Some(tier) = defaults.tier {
        cmd.env(AGENT_AUTH_TIER_ENV, tier);
    }
    cmd.env("TERM", "xterm-256color");
    cmd.env("VOGT_ENGINE_SESSION", &spec.name);
    // The session id is allocated before the spawn so the child can be told
    // which session it is. `VOGT_ENGINE_SESSION` is the display name and is not
    // unique, so it cannot be used to identify a session.
    cmd.env("VOGT_ENGINE_SESSION_ID", id.to_string());
    // The broker credential is set here, after the strip, because it is
    // minted for this child and never lives in the engine's own environment
    // (where `is_secret_env` would rightly withhold it). It survives the
    // helper's own `unset` of the brokering identity: it is not the identity,
    // it is the session's leave to ask for one manifest secret at a time.
    if let Some(grant) = defaults.secret_broker.as_ref() {
        cmd.env(crate::secret_broker::BROKER_TOKEN_ENV, grant.token.expose());
        cmd.env(crate::secret_broker::BROKER_URL_ENV, &grant.url);
    }
    if let Some(env) = spec.env.as_ref() {
        for (k, v) in env {
            cmd.env(k, v);
        }
    }
    // WI-4832: a Claude Code session under an account with a long-lived token
    // gets it as `CLAUDE_CODE_OAUTH_TOKEN`, in the spawn env only (never argv,
    // never the recorded `spec.env`). It is set last so a caller's own env
    // cannot swap in another login. Claude Code ranks this token above the
    // account directory's `.credentials.json`, so a stale file never wins and
    // there is no refresh to burn.
    if let Some(token) = crate::claude_oauth_token::token_for_session(
        spec.account.as_deref(),
        spec.command.as_deref(),
        |name| std::env::var(name).ok(),
    ) {
        cmd.env(
            crate::claude_oauth_token::CLAUDE_CODE_OAUTH_TOKEN_ENV,
            token,
        );
    }

    let child = pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| ApiError::Pty(format!("spawn: {e}")))?;
    let pid = child.process_id();
    drop(pair.slave);

    let (backend, reader) = crate::session_backend::local(pair.master, child)?;
    let launcher = if spawning_agent_auth_helper {
        "agent-auth"
    } else {
        "direct"
    };

    assemble_session(
        id,
        spec,
        defaults,
        bus,
        history,
        (size.rows, size.cols),
        cwd_display,
        Arc::new(backend),
        reader,
        pid,
        launcher,
    )
}

/// A session whose process runs elsewhere: `backend` forwards input, resize
/// and stop to a remote agent, and `reader` yields the agent's output. The
/// reader thread, exit waiter and activity watcher are the local session's,
/// so a pod session raises the same events and history as a local one.
pub fn spawn_remote(
    id: Uuid,
    spec: &SessionSpec,
    defaults: SpawnDefaults<'_>,
    bus: EventBus,
    history: Option<Arc<SessionHistory>>,
    backend: Arc<dyn SessionBackend>,
    reader: Box<dyn Read + Send>,
) -> Result<SpawnedSession> {
    let cwd = spec
        .cwd
        .as_deref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| defaults.default_cwd.to_path_buf());
    assemble_session(
        id,
        spec,
        defaults,
        bus,
        history,
        {
            let (cols, rows) = clamp_pty_size(spec.cols.unwrap_or(80), spec.rows.unwrap_or(24));
            (rows, cols)
        },
        cwd.to_string_lossy().into_owned(),
        backend,
        reader,
        None,
        "pod",
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "the parameters mirror the call's inputs; a params struct would churn every caller"
)]
fn assemble_session(
    id: Uuid,
    spec: &SessionSpec,
    defaults: SpawnDefaults<'_>,
    bus: EventBus,
    history: Option<Arc<SessionHistory>>,
    (rows, cols): (u16, u16),
    cwd_display: String,
    backend: Arc<dyn SessionBackend>,
    reader: Box<dyn Read + Send>,
    pid: Option<u32>,
    launcher: &'static str,
) -> Result<SpawnedSession> {
    let (cols, rows) = clamp_pty_size(cols, rows);
    let (tx, _rx) = broadcast::channel::<OutputChunk>(1024);
    let command = Some(command_display(spec, &defaults));
    let runtime = tokio::runtime::Handle::current();
    let history_log_path = history.as_ref().map(|h| h.log_path(id));
    let history_log = history.as_ref().and_then(|h| match h.open_log_writer(id) {
        Ok(file) => Some(file),
        Err(e) => {
            tracing::warn!(session = %id, error = %e, "session history log disabled");
            None
        }
    });

    let created_at = time::OffsetDateTime::now_utc();
    let session = Arc::new(Session {
        id,
        name: Mutex::new(spec.name.clone()),
        created_at,
        activity_changed_at: Mutex::new(created_at),
        ended_at: Mutex::new(None),
        cwd: cwd_display,
        command,
        idle_after_ms: defaults.activity_idle_after_ms,
        scrollback: Mutex::new(Scrollback::new(
            spec.scrollback_bytes.unwrap_or(defaults.scrollback_bytes),
        )),
        terminal: Mutex::new(Some(crate::screen::Terminal::new(rows, cols))),
        settled: Mutex::new(None),
        shed: AtomicBool::new(false),
        backend,
        pid,
        output_tx: tx.clone(),
        size_tx: watch::Sender::new((cols, rows)),
        spawned_at: Instant::now(),
        last_output: Mutex::new(None),
        screen_change: Mutex::new(crate::activity::ChangeClock::default()),
        activity: Mutex::new(ActivityState::Running),
        activity_since: Mutex::new(Instant::now()),
        activity_epoch: AtomicU64::new(0),
        activity_notify: Notify::new(),
        exit_code: Mutex::new(None),
        history_log_path,
        reader_done: AtomicBool::new(false),
        archive_started: AtomicBool::new(false),
        // A session starts running, so its first turn starts with it.
        turn_started_at: Mutex::new(Some(created_at)),
        last_output_at: Mutex::new(None),
        first_output_at: Mutex::new(None),
        approval: Mutex::new(None),
        blocked: Mutex::new(None),
        stranded: Mutex::new(None),
        bus: bus.clone(),
        unblock: std::sync::atomic::AtomicU8::new(UNBLOCK_NONE),
        turn_since_report: AtomicBool::new(false),
        salvage: Mutex::new(None),
        conversation: Mutex::new(None),
        keep_awake: AtomicBool::new(false),
        autopilot: AtomicBool::new(false),
        policy: Mutex::new(None),
        autopilot_nudges: std::sync::atomic::AtomicU32::new(0),
        oversight: AtomicBool::new(false),
        hibernating: AtomicBool::new(false),
        last_input: Mutex::new(None),
        last_person_input_at: Mutex::new(None),
        resources: Mutex::new(None),
        template: Mutex::new(None),
        work_item: Mutex::new(None),
        supervisor: Mutex::new(None),
        wake_on: Mutex::new(Vec::new()),
        workspace: Mutex::new(None),
        superseded_by: Mutex::new(None),
        permission_mode: Mutex::new(None),
        posture_lost_on_resume: AtomicBool::new(false),
        account: Mutex::new(None),
        pod_placement: Mutex::new(None),
        mcp_set: Mutex::new(None),
        tier: Mutex::new(None),
        stop: Mutex::new(None),
        launcher,
        first_output_seen: AtomicBool::new(false),
        launch_reported: AtomicBool::new(false),
        status_query_answered: AtomicBool::new(false),
        report_store: Mutex::new(None),
        agent_auth_degraded: parking_lot::Mutex::new(None),
        economics: parking_lot::Mutex::new(None),
        economics_snapshot: parking_lot::Mutex::new(None),
        // Set by the registry from the spec, like autopilot: the spawn path
        // does not see the spec's budget.
        budget: Mutex::new(None),
        budget_soft_sent: AtomicBool::new(false),
        budget_hard_done: AtomicBool::new(false),
        budget_refusal_noted: AtomicBool::new(false),
        budget_running_since: Mutex::new(None),
        budget_session_banked: Mutex::new(Duration::ZERO),
        budget_hold: AtomicBool::new(false),
        quota_pause: Mutex::new(None),
        policy_refusal: Mutex::new(None),
        ready_announced: AtomicBool::new(false),
        done_at: Mutex::new(None),
        rollout: Mutex::new(Default::default()),
    });

    spawn_reader_thread(
        Arc::clone(&session),
        reader,
        tx,
        bus.clone(),
        history.clone(),
        history_log,
        runtime.clone(),
    )?;
    spawn_exit_waiter(
        Arc::clone(&session),
        bus.clone(),
        history.clone(),
        runtime,
        defaults.on_exit,
    );
    spawn_activity_watcher(Arc::clone(&session), bus);

    Ok(SpawnedSession { session })
}

/// Appends a session's output to its history log on a thread of its own, in
/// order, so the PTY reader never waits on the disk.
struct HistoryLogWriter {
    tx: std::sync::mpsc::Sender<Bytes>,
    thread: std::thread::JoinHandle<()>,
}

impl HistoryLogWriter {
    fn spawn(id: Uuid, mut file: File) -> Option<Self> {
        let (tx, rx) = std::sync::mpsc::channel::<Bytes>();
        let thread = std::thread::Builder::new()
            .name(format!("pty-hist-{id}"))
            .spawn(move || {
                while let Ok(chunk) = rx.recv() {
                    if let Err(e) = file.write_all(&chunk) {
                        tracing::warn!(
                            session = %id,
                            error = %e,
                            "failed to append session history log"
                        );
                        // Dropping `rx` makes the reader's next `append` fail,
                        // which stops it sending.
                        return;
                    }
                }
                let _ = file.flush();
            })
            .map_err(|e| {
                tracing::warn!(session = %id, error = %e, "could not start the history log writer");
            })
            .ok()?;
        Some(Self { tx, thread })
    }

    /// Queue a chunk; false once the writer has stopped.
    fn append(&self, chunk: Bytes) -> bool {
        self.tx.send(chunk).is_ok()
    }

    /// Close the queue and wait for everything queued to reach the file.
    fn finish(self) {
        drop(self.tx);
        let _ = self.thread.join();
    }
}

fn spawn_reader_thread(
    session: Arc<Session>,
    mut reader: Box<dyn Read + Send>,
    tx: broadcast::Sender<OutputChunk>,
    bus: EventBus,
    history: Option<Arc<SessionHistory>>,
    history_log: Option<File>,
    runtime: tokio::runtime::Handle,
) -> Result<()> {
    // The history log is appended on its own thread: a write into a saturated
    // disk's page cache can block for seconds, and the reader must keep
    // draining the PTY (and feeding the grid) meanwhile.
    let mut history_log = history_log.and_then(|file| HistoryLogWriter::spawn(session.id, file));
    std::thread::Builder::new()
        .name(format!("pty-read-{}", session.id))
        .spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        // The grid sees every byte, the OSC 7501 capability
                        // query included, so the engine can answer it. The
                        // ring and clients do not: a client must not answer
                        // it too (WI-4321, WI-991).
                        let raw = &buf[..n];
                        let kept = crate::osc7501::strip_queries(raw);
                        let data = Bytes::copy_from_slice(&kept);
                        let n = data.len();
                        // Ring and grid advance together under the ring's
                        // lock, so an attach snapshot (which takes the same
                        // lock) never sees a grid ahead of `total_written`.
                        let pos_after = {
                            let mut sb = session.scrollback.lock();
                            sb.push(&data);
                            session.feed_terminal(raw);
                            sb.total_written()
                        };
                        session.answer_status_query();
                        if n == 0 {
                            continue;
                        }
                        let pos = pos_after - n as u64;
                        let now = Instant::now();
                        *session.last_output.lock() = Some(now);
                        let wall = time::OffsetDateTime::now_utc();
                        *session.last_output_at.lock() = Some(wall);
                        session.first_output_at.lock().get_or_insert(wall);
                        session.note_output(now);
                        if !session.first_output_seen.swap(true, Ordering::AcqRel) {
                            crate::launch::record_first_output(
                                &session,
                                session.spawned_at.elapsed(),
                            );
                        }

                        if let Some(log) = history_log.as_ref() {
                            if !log.append(data.clone()) {
                                history_log = None;
                            }
                        }

                        let _ = tx.send(OutputChunk { pos, data });

                        let new_state = compute_activity(&session);
                        update_activity_if_changed(&session, new_state, &bus);
                        wake_activity_watcher(&session);
                    }
                    Err(e) => {
                        tracing::debug!(session = %session.id, error = %e, "pty reader closed");
                        break;
                    }
                }
            }
            // Drain the log writer before declaring the reader done: the
            // archive reads the file once `reader_done` is set.
            if let Some(log) = history_log {
                log.finish();
            }
            session.reader_done.store(true, Ordering::Release);
            try_spawn_archive(&session, history, &runtime);
        })
        .map_err(|e| ApiError::Pty(format!("spawn pty reader thread: {e}")))?;
    Ok(())
}

/// Record a session's economics in the Prometheus histograms, once, at the
/// session's real end. A session started without a template is labelled
/// `unknown`. The model is the `--model` its command was launched with, and a
/// session whose command names none carries no model label rather than
/// `unknown`.
/// The `--model` (or `-m`) the session's command was launched with, if it
/// names one. Read from the command the engine spawned, so it is the model
/// the session actually runs rather than a guess from its transcript.
pub(crate) fn launched_model(session: &Session) -> Option<String> {
    let command = session.command()?;
    let args: Vec<&str> = command.split_whitespace().collect();
    let mut last = None;
    let mut args = args.as_slice();
    while let Some((flag, rest)) = args.split_first() {
        if *flag == "--" {
            break;
        }
        if *flag == "--model" || *flag == "-m" {
            last = rest
                .first()
                .filter(|value| !value.starts_with('-'))
                .copied();
        } else if let Some(value) = flag.strip_prefix("--model=") {
            if !value.is_empty() {
                last = Some(value);
            }
        }
        args = rest;
    }
    last.map(str::to_string)
}

pub(crate) fn observe_session_economics(session: &Session) {
    let Some(snapshot) = session.economics_snapshot() else {
        return;
    };
    let Ok(json) = serde_json::to_string(&snapshot) else {
        return;
    };
    observe_economics(session.template(), launched_model(session), Some(&json));
}

/// Record a stored economics snapshot. `json` is the snapshot as the tailer
/// persists it; a record without one records nothing.
pub(crate) fn observe_economics(
    template: Option<String>,
    model: Option<String>,
    json: Option<&str>,
) {
    let Some(json) = json else {
        return;
    };
    let Ok(snapshot) = serde_json::from_str::<vogt_engine_contract::SessionEconomics>(json) else {
        return;
    };
    let mut owned = vec![(
        "template",
        template.unwrap_or_else(|| "unknown".to_string()),
    )];
    if let Some(model) = model {
        owned.push(("model", model));
    }
    let labels: Vec<(&str, &str)> = owned.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let metrics = crate::metrics::metrics();
    metrics
        .session_turns
        .observe(&labels, snapshot.turns as f64);
    metrics
        .session_peak_context
        .observe(&labels, snapshot.peak_context_tokens as f64);
    metrics
        .session_compactions
        .observe(&labels, snapshot.compactions as f64);
}

fn spawn_exit_waiter(
    session: Arc<Session>,
    bus: EventBus,
    history: Option<Arc<SessionHistory>>,
    runtime: tokio::runtime::Handle,
    on_exit: Option<ExitHook>,
) {
    tokio::task::spawn_blocking(move || {
        let status = match session.backend.wait() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!(session = %session.id, error = %e, "child wait failed");
                return;
            }
        };
        let code = status.exit_code() as i32;
        *session.ended_at.lock() = Some(time::OffsetDateTime::now_utc());
        *session.exit_code.lock() = Some(code);
        if let Some(term) = session.terminal.lock().as_mut() {
            term.clear_reported();
        }
        let new_state = compute_activity(&session);
        update_activity_if_changed(&session, new_state, &bus);
        wake_activity_watcher(&session);

        // The child can exit before the PTY reader has consumed the final
        // bytes.  Publish the terminal event only after that reader has
        // drained its stream; agent-task conclusions inspect scrollback when
        // they receive `SessionKilled` (including VOGT_SKIP and VOGT_COST
        // sentinels printed immediately before exit).
        while !session.reader_done.load(Ordering::Acquire) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        bus.publish(ServerEvent::SessionKilled {
            id: session.id,
            exit_code: Some(code),
        });
        if let Some(hook) = on_exit {
            hook(&session);
        }
        // A hibernation stops the process too, but the session is not over:
        // a wake resumes it. It is counted when its hibernated record is
        // removed, which is the end it does not come back from.
        if !session.is_hibernating() {
            observe_session_economics(&session);
        }
        try_spawn_archive(&session, history, &runtime);
    });
}

/// The exit code a history row records: none for the stop a hibernation
/// causes, which is not an outcome of the session.
fn archived_exit_code(hibernating: bool, exit_code: i32) -> Option<i32> {
    (!hibernating).then_some(exit_code)
}

fn try_spawn_archive(
    session: &Arc<Session>,
    history: Option<Arc<SessionHistory>>,
    runtime: &tokio::runtime::Handle,
) {
    let Some(history) = history else {
        return;
    };
    if !session.reader_done.load(Ordering::Acquire) {
        return;
    }
    let Some(exit_code) = session.exit_code() else {
        return;
    };
    if session
        .archive_started
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }

    let session = Arc::clone(session);
    runtime.spawn(async move {
        let output_bytes = read_history_output(&session).await;
        // strip_ansi is CPU-bound over up to 16 MiB; run it off the async
        // worker so it cannot stall other sessions' tasks.
        let visible_output = tokio::task::spawn_blocking(move || strip_ansi(&output_bytes))
            .await
            .unwrap_or_default();
        let output_text = String::from_utf8_lossy(&visible_output);
        let scrollback_bytes = session.scrollback.lock().total_written();
        let record = ArchiveRecord {
            id: session.id,
            name: session.name(),
            created_at: session.created_at,
            ended_at: (*session.ended_at.lock()).or(Some(time::OffsetDateTime::now_utc())),
            // Hibernation stops the pod with SIGKILL; that 137 is ours, not a
            // crash, so the row records none (WI-4567).
            exit_code: archived_exit_code(session.is_hibernating(), exit_code),
            cwd: Some(session.cwd.clone()),
            command: session.command.clone(),
            scrollback_bytes,
            end_reason: Some(if session.is_hibernating() {
                crate::history::END_HIBERNATED
            } else if session.stop_requested() {
                crate::history::END_STOPPED
            } else {
                crate::history::END_EXITED
            }),
            identity: None,
            economics: session
                .economics_snapshot()
                .and_then(|snapshot| serde_json::to_string(&snapshot).ok()),
        };

        if let Err(e) = history
            .archive_session_with_output(record, output_text.as_ref())
            .await
        {
            tracing::warn!(session = %session.id, error = %e, "failed to archive session history");
        }
    });
}

/// Archive a still-live session to history immediately.
///
/// Used by the graceful-shutdown drain: a long-lived agent shell that never
/// runs `exit` would otherwise be SIGKILLed on redeploy with nothing archived,
/// because the ordinary archive path (`try_spawn_archive`) waits for the exit
/// waiter to set `exit_code`. This records the row directly. `ended_at` is the
/// child's real end time if it already exited, otherwise now; `exit_code` is
/// whatever the child reported (`None` == terminated/unknown), which the
/// upsert's `COALESCE` guard will not clobber for an already-finalized row.
pub async fn archive_live_session(session: &Arc<Session>, history: &SessionHistory) {
    let output_bytes = read_history_output(session).await;
    let visible_output = strip_ansi(&output_bytes);
    let output_text = String::from_utf8_lossy(&visible_output);
    let scrollback_bytes = session.scrollback.lock().total_written();
    let record = ArchiveRecord {
        id: session.id,
        name: session.name(),
        created_at: session.created_at,
        ended_at: (*session.ended_at.lock()).or(Some(time::OffsetDateTime::now_utc())),
        exit_code: session.exit_code(),
        cwd: Some(session.cwd.clone()),
        command: session.command.clone(),
        scrollback_bytes,
        end_reason: Some(if session.exit_code().is_some() {
            crate::history::END_EXITED
        } else {
            crate::history::END_ENGINE_SHUTDOWN
        }),
        identity: None,
        economics: session
            .economics_snapshot()
            .and_then(|snapshot| serde_json::to_string(&snapshot).ok()),
    };
    if let Err(e) = history
        .archive_session_with_output(record, output_text.as_ref())
        .await
    {
        tracing::warn!(session = %session.id, error = %e, "failed to archive live session during drain");
    }
}

/// Cap on how much of a session's raw log is read into memory to build its
/// searchable archive. A long-running agent session can write
/// gigabytes; reading the whole file (then stripping it, a second copy) risked
/// multi-GB transient RAM and a single gigabyte-scale FTS INSERT. The last
/// 16 MiB of stripped output is what search snippets realistically need.
const HISTORY_INDEX_MAX_BYTES: u64 = 16 * 1024 * 1024;

async fn read_history_output(session: &Arc<Session>) -> Vec<u8> {
    if let Some(path) = session.history_log_path.as_ref() {
        match read_tail(path, HISTORY_INDEX_MAX_BYTES).await {
            Ok(bytes) => return bytes,
            Err(e) => {
                tracing::warn!(
                    session = %session.id,
                    path = %path.display(),
                    error = %e,
                    "failed to read session history log; falling back to scrollback"
                );
            }
        }
    }
    session.snapshot().0.to_vec()
}

/// Read at most the last `max` bytes of a file, without pulling the whole thing
/// into memory when it is larger.
async fn read_tail(path: &Path, max: u64) -> std::io::Result<Vec<u8>> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await?;
    let len = file.metadata().await?.len();
    if len > max {
        file.seek(std::io::SeekFrom::Start(len - max)).await?;
    }
    let mut buf = Vec::with_capacity(len.min(max) as usize);
    file.read_to_end(&mut buf).await?;
    Ok(buf)
}

/// `Session::last_change` on the blocking pool. It takes the terminal lock and
/// hashes the whole screen, which must not run on an async worker: a worker
/// parked behind the PTY reader's lock stalls every task scheduled on it,
/// terminal input included.
async fn last_change_off_worker(session: &Arc<Session>) -> Option<Instant> {
    let session = Arc::clone(session);
    tokio::task::spawn_blocking(move || session.last_change())
        .await
        .unwrap_or(None)
}

/// Settle pending output and classify, on the blocking pool (it renders the
/// screen and takes the terminal and scrollback locks). A panicked task keeps
/// the state the session already has.
async fn classify_off_worker(session: &Arc<Session>) -> ActivityState {
    let worker = Arc::clone(session);
    tokio::task::spawn_blocking(move || {
        let _ = worker.last_change();
        compute_activity(&worker)
    })
    .await
    .unwrap_or_else(|_| session.activity())
}

fn spawn_activity_watcher(session: Arc<Session>, bus: EventBus) {
    tokio::spawn(async move {
        loop {
            if session.exit_code.lock().is_some() {
                break;
            }

            if session.activity() != ActivityState::Running {
                // Already at rest, but the prompt can land after the output
                // that ended the turn: a window title set a moment later, or a
                // box drawn once the burst settles (WI-1519). One more look
                // when the screen changes, so that rest still becomes `ready`.
                if session.activity() == ActivityState::Idle {
                    announce_ready_if_at_prompt(&session, ActivityState::Idle, &bus);
                }
                session.activity_notify.notified().await;
                continue;
            }

            // Measured from the last change to the screen, not the last
            // byte: an identical repaint is not work (WI-1090).
            let reference = last_change_off_worker(&session)
                .await
                .unwrap_or(session.spawned_at);
            let elapsed_ms = reference.elapsed().as_millis() as u64;
            let collapse_ms = crate::activity::collapse_after_ms(session.idle_after_ms);
            let wait_ms = if elapsed_ms >= collapse_ms {
                let new_state = if session.last_output.lock().is_some() {
                    // Settle pending output before classifying.
                    classify_off_worker(&session).await
                } else {
                    ActivityState::Idle
                };
                update_activity_if_changed(&session, new_state, &bus);
                if session.activity() != ActivityState::Running {
                    continue;
                }
                // Still running though the screen is quiet: a `working`
                // title holds the turn open (WI-1598). Wait a full window
                // before asking again — looping straight back never yields,
                // pinning a runtime worker and starving every other task on
                // it, terminal input included (WI-1644).
                session.idle_after_ms
            } else {
                collapse_ms - elapsed_ms
            };

            let epoch = session.activity_epoch.load(Ordering::Acquire);
            let sleep = tokio::time::sleep(std::time::Duration::from_millis(wait_ms));
            tokio::pin!(sleep);

            tokio::select! {
                _ = session.activity_notify.notified() => {}
                _ = &mut sleep => {
                    if session.activity_epoch.load(Ordering::Acquire) != epoch {
                        continue;
                    }
                    if session.exit_code.lock().is_some() {
                        break;
                    }
                    let new_state = if session.last_output.lock().is_some() {
                        // Settle pending output before classifying.
                        classify_off_worker(&session).await
                    } else {
                        ActivityState::Idle
                    };
                    update_activity_if_changed(&session, new_state, &bus);
                }
            }
        }
    });
}

fn wake_activity_watcher(session: &Session) {
    session.activity_epoch.fetch_add(1, Ordering::AcqRel);
    session.activity_notify.notify_one();
}

/// How much of the raw tail is scanned for a possible permission dialog. The
/// dialog's question and its countdown sit at the bottom of the screen, so a
/// redraw of them is always recent output.
const APPROVAL_SCAN_BYTES: usize = 4096;

/// Whether the window title announces exactly this state, for the agent whose
/// title this engine reads.
fn title_says(title: Option<&str>, state: crate::screen::AgentTitle) -> bool {
    crate::screen::agent_title(title).is_some_and(|found| found == state)
}

/// How an agent's window title revises the state the quiet window computed.
///
/// `ready` only ever moves toward rest, and only when the screen does not show
/// a turn: anything in the session can set a title. `working` moves the other
/// way, because the fork's `agent-state` title changes before the screen does
/// (WI-1598). An untitled agent, or one whose title this engine does not read,
/// is left as the quiet window classified it.
fn titled_activity(
    state: ActivityState,
    titled: bool,
    title: Option<&str>,
    screen_busy: bool,
) -> ActivityState {
    if !titled {
        return state;
    }
    if title_says(title, crate::screen::AgentTitle::Ready)
        && state == ActivityState::Running
        && !screen_busy
    {
        ActivityState::Idle
    } else if title_says(title, crate::screen::AgentTitle::Working)
        && matches!(state, ActivityState::Idle | ActivityState::WaitingForInput)
    {
        ActivityState::Running
    } else {
        state
    }
}

/// A `working` report set before the rollout last showed the session at rest
/// describes a turn that has ended (WI-4506). A report set after it is a new
/// turn the rollout has not recorded yet, and stands.
fn outlived_by_rest(
    state: vogt_engine_contract::ReportedState,
    set_at: time::OffsetDateTime,
    rested: Option<time::OffsetDateTime>,
) -> bool {
    state == vogt_engine_contract::ReportedState::Working && rested.is_some_and(|t| set_at <= t)
}

/// A permission dialog inferred from the window title alone, when the rendered
/// screen showed none.
///
/// The WI-1127 fork's `agent-state` title names a dialog the screen parser
/// does not always see (WI-1145, WI-1279). It is a `permission`, which is what
/// the person gate refuses an agent for, and it offers no options: answering
/// it fails before any key is written into the PTY, so a title cannot be used
/// to press a choice.
fn title_approval_dialog(title: Option<&str>) -> Option<crate::approval::Detected> {
    title_says(title, crate::screen::AgentTitle::AwaitingApproval).then(|| {
        crate::approval::Detected {
            question: "awaiting approval".to_string(),
            command_excerpt: String::new(),
            deadline_seconds: None,
            kind: "permission",
            options: Vec::new(),
            horizontal: false,
        }
    })
}

/// How long an OSC 7501 report stays authoritative. A program that reported
/// `working` and then died silently, or an emitter that stopped, must not pin
/// the session forever: past this the heuristics take over again.
const REPORT_STALE_AFTER: time::Duration = time::Duration::minutes(30);

/// `report` when it is current at `now`: the process is alive, the report was
/// not cleared, and it is younger than `REPORT_STALE_AFTER`.
fn current_report(
    alive: bool,
    report: Option<crate::screen::Reported>,
    now: time::OffsetDateTime,
) -> Option<crate::screen::Reported> {
    report.filter(|r| alive && now - r.set_at < REPORT_STALE_AFTER)
}

/// The activity a current report maps to (WI-4322). `inferred` is what the
/// quiet window said, used only to choose `waiting-for-input` over `idle` for
/// a report of rest. Never called for a terminal state.
fn mapped_activity(
    state: vogt_engine_contract::ReportedState,
    inferred: ActivityState,
) -> ActivityState {
    use vogt_engine_contract::ReportedState as R;
    match state {
        R::Working => ActivityState::Running,
        R::Idle | R::Done if inferred == ActivityState::WaitingForInput => {
            ActivityState::WaitingForInput
        }
        R::Idle | R::Done => ActivityState::Idle,
        R::Blocked => ActivityState::AwaitingApproval,
        // Decided in the design note: a live agent's own `error` is `errored`.
        // It is not sticky: the next report, or `clear`, moves the session on.
        R::Error => ActivityState::Errored,
    }
}

/// The dialog to show for a reported `blocked`: the menu the screen parser
/// found, else a dialog with no options carrying the reported message. With no
/// options an answer fails before a key is written, so a report (which anything
/// in the PTY can forge) never presses a choice.
fn blocked_dialog(
    report: &crate::screen::Reported,
    detected: Option<crate::approval::Detected>,
) -> crate::approval::Detected {
    detected.unwrap_or_else(|| crate::approval::Detected {
        question: report
            .msg
            .as_deref()
            .map(|m| m.chars().take(200).collect::<String>())
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "awaiting approval".to_string()),
        command_excerpt: String::new(),
        deadline_seconds: None,
        kind: match report.kind.as_deref() {
            Some("question") => "question",
            Some("auth") => "auth",
            _ => "permission",
        },
        options: Vec::new(),
        horizontal: false,
    })
}

/// A line for the debug log when the report and the heuristic disagree. Names
/// the two states only: the report's message and title are untrusted text and
/// may hold a secret, so they never reach a log.
fn disagreement(
    reported: vogt_engine_contract::ReportedState,
    mapped: ActivityState,
    inferred: ActivityState,
) -> Option<String> {
    (mapped != inferred)
        .then(|| format!("reported {reported:?} maps to {mapped:?}, heuristic says {inferred:?}"))
}

/// Log, at debug, that the report and the heuristic disagree.
fn log_disagreement(
    id: Uuid,
    agent: Option<&str>,
    reported: vogt_engine_contract::ReportedState,
    mapped: ActivityState,
    inferred: ActivityState,
) {
    if let Some(line) = disagreement(reported, mapped, inferred) {
        tracing::debug!(session = %id, agent = agent.unwrap_or("-"), "OSC 7501 {line}");
    }
}

fn reported_activity(
    session: &Arc<Session>,
    report: &crate::screen::Reported,
    inferred: ActivityState,
) -> ActivityState {
    let mapped = mapped_activity(report.state, inferred);
    log_disagreement(
        session.id,
        session.agent().as_deref(),
        report.state,
        mapped,
        inferred,
    );
    let mut pending = session.approval.lock();
    if mapped != ActivityState::AwaitingApproval {
        *pending = None;
        return mapped;
    }
    // Render and read the menu: the report says a dialog is up, only the
    // screen says what it offers.
    drop(pending);
    let (rendered, scrollback) = session.render_screen(crate::approval::SCROLLBACK_CONTEXT_LINES);
    let found = blocked_dialog(
        report,
        crate::approval::detect(&rendered.lines, &scrollback),
    );
    let mut pending = session.approval.lock();
    let now = time::OffsetDateTime::now_utc();
    match pending.as_mut() {
        Some(p) if p.is_same(&found) => {
            p.detected.options = found.options;
            p.detected.kind = found.kind;
        }
        _ => *pending = Some(crate::approval::Pending::new(found, now)),
    }
    ActivityState::AwaitingApproval
}

fn compute_activity(session: &Arc<Session>) -> ActivityState {
    let tail = {
        let sb = session.scrollback.lock();
        sb.tail(APPROVAL_SCAN_BYTES).to_vec()
    };
    // Not settled here: this runs for every chunk the reader takes, and
    // `note_output` has already settled any chunk that arrived when the last
    // change was old enough to matter. Output still pending is within one
    // interval of a change, which reads `running` either way. The watcher
    // settles before it asks.
    let last = session.screen_change.lock().changed();
    let classify_from = tail.len().saturating_sub(2048);
    let state = classify(
        last,
        &tail[classify_from..],
        session.idle_after_ms,
        session.exit_code(),
    );
    if state.is_terminal() {
        *session.approval.lock() = None;
        return session.terminal_state().unwrap_or(state);
    }
    // The agent's own OSC 7501 report is the first input (WI-4322): when one
    // is current it decides the state and the heuristics below only read the
    // menu of a `blocked` dialog. An agent that reports nothing, or whose
    // report was cleared or went stale, falls through unchanged.
    // A `working` the rollout has since seen end is stale (WI-4506): a Codex
    // turn that gave up (a 429 it stopped retrying, an abort) can leave both
    // its report and its title saying working.
    let rested = session.rollout_at_rest_since();
    if let Some(report) = session
        .live_report()
        .filter(|r| !outlived_by_rest(r.state, r.set_at, rested))
    {
        return reported_activity(session, &report, state);
    }
    // The title outranks the quiet window in both directions (WI-1598). A
    // `ready` title collapses a still-drawing TUI to rest, and a `working`
    // title keeps the turn running while the TUI has gone quiet: the fork's
    // agent-state title turns to `codex: working` at the start of a turn,
    // before the screen has changed enough to move the change clock, so the
    // quiet window alone reads `idle` while the title says working. Only for
    // an agent whose title this engine reads, and never over a terminal state.
    let titled = matches!(session.agent().as_deref(), Some("codex"));
    // Only `titled_activity` reads it, and only for a titled agent. Rendering
    // the whole grid for every chunk the reader takes, under the terminal
    // lock, is wasted work (and lock hold time) for every other session.
    let screen_busy = titled && crate::screen::screen_busy(&session.render_screen(0).0.lines);
    let title = session.title();
    let title = title
        .as_deref()
        .filter(|t| rested.is_none() || !title_says(Some(t), crate::screen::AgentTitle::Working));
    let state = titled_activity(state, titled, title, screen_busy);
    // A permission dialog overrides whatever the tail heuristics said: its
    // countdown keeps redrawing (so it reads `running`) and its menu ends in
    // `❯ 1.` (so it reads `waiting-for-input`), and either way a driver must
    // answer it rather than type at it. Confirmed on the rendered screen —
    // only rendered when the raw tail mentions a dialog — so one that was
    // answered and redrawn over is not reported from text lingering in the
    // tail. When the screen shows nothing but the title says the agent is
    // awaiting approval, the title stands in: the fork's `agent-state` title
    // names a dialog the screen parser does not always recognise.
    let detected = if crate::approval::mentions_approval(&strip_ansi(&tail)) {
        let (rendered, scrollback) =
            session.render_screen(crate::approval::SCROLLBACK_CONTEXT_LINES);
        crate::approval::detect(&rendered.lines, &scrollback)
    } else {
        None
    };
    let detected = detected.or_else(|| title_approval_dialog(session.title().as_deref()));
    let mut pending = session.approval.lock();
    match detected {
        Some(found) => {
            let now = time::OffsetDateTime::now_utc();
            match pending.as_mut() {
                // The same dialog seen again (its countdown ticking): keep the
                // first sighting, so the deadline does not slide — but take the
                // menu as it is now. A dialog first seen mid-draw has only part
                // of its menu, and the highlight moves under arrow keys.
                Some(p) if p.is_same(&found) => {
                    p.detected.options = found.options;
                    p.detected.kind = found.kind;
                }
                _ => *pending = Some(crate::approval::Pending::new(found, now)),
            }
            ActivityState::AwaitingApproval
        }
        None => {
            *pending = None;
            state
        }
    }
}

/// Store and announce a new activity state.
///
/// Once the child has exited the state is pinned to `exited`/`errored`: the
/// PTY reader keeps draining the last bytes after the exit waiter has run,
/// and a live state it computed from those bytes (before it saw the exit
/// code) must not overwrite the terminal one — that is how a stopped session
/// used to read `running` forever. The exit code is re-read under the
/// activity lock, and the event is published under it too, so subscribers
/// see the transitions in the order they were stored.
fn update_activity_if_changed(session: &Arc<Session>, new: ActivityState, bus: &EventBus) {
    let (settled, ended) = {
        let mut a = session.activity.lock();
        let new = session.terminal_state().unwrap_or(new);
        if *a == new {
            return;
        }
        let now = time::OffsetDateTime::now_utc();
        // A turn starts when the session goes to work from rest; a permission
        // dialog in the middle of a turn, answered, resumes the same turn.
        if begins_turn(*a, new) {
            *session.turn_started_at.lock() = Some(now);
            // The next rest at a prompt is a new turn's readiness (WI-1519).
            session.ready_announced.store(false, Ordering::Release);
            // Likewise a done declaration belongs to the turn it ended (WI-1518).
            *session.done_at.lock() = None;
            session.turn_since_report.store(true, Ordering::Release);
            // Input that arrived at rest (or during the last turn) is what
            // this turn acts on.
            let _ = session.unblock.compare_exchange(
                UNBLOCK_ARMED,
                UNBLOCK_ADDRESSING,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        if new != ActivityState::AwaitingApproval {
            *session.approval.lock() = None;
        }
        // An exited agent is blocked on nobody.
        if new.is_terminal() {
            *session.blocked.lock() = None;
            session.reset_unblock();
        }
        let came_to_rest = (*a == ActivityState::Running || *a == ActivityState::Idle)
            && new == ActivityState::Idle;
        let ended = ends_turn(*a, new);
        *a = new;
        *session.activity_since.lock() = Instant::now();
        *session.activity_changed_at.lock() = now;
        let activity_changed_at = format_rfc3339(now);
        bus.publish(ServerEvent::Activity {
            id: session.id,
            state: new,
            activity_changed_at,
            approval: session.approval_prompt(),
            turn_started_at: session.turn_started_at().map(format_rfc3339),
        });
        (came_to_rest.then_some(new), ended)
    };
    // The clear runs after the activity lock is released (WI-1314).
    if ended {
        clear_addressed_block(session, bus);
    }
    // A worker that finished a turn and rests at its prompt is ready, even
    // when the activity reads `idle` rather than `waiting-for-input`: Claude
    // Code's boxed prompt rarely matches the waiting patterns, and Codex is
    // forced to `idle` by its window title (WI-1519). `idle` itself
    // stays out of the change feed — a session that went quiet mid-turn is not
    // ready — so readiness is its own event, and at most one of them per turn.
    // The render happens after the activity lock is dropped: reading the grid
    // under it would stall the PTY reader on a screen render.
    if let Some(resting) = settled {
        announce_ready_if_at_prompt(session, resting, bus);
    }
}

/// Publish one `ready` change when `session` has just gone idle and its screen
/// shows a prompt a driver can type into. At most one per turn: an earlier
/// rest in the same turn that was not at a prompt does not count, because the
/// prompt often lands a moment after the output that began the turn.
fn announce_ready_if_at_prompt(session: &Session, resting: ActivityState, bus: &EventBus) {
    // A session whose Codex rollout is read announces from `task_complete`
    // instead (WI-1576); the screen is the fallback when there is none.
    if session.ready_announced.load(Ordering::Acquire) || session.rollout_seen() {
        return;
    }
    // An agent that reported rest has said its turn ended: no prompt to find.
    let reported_rest = session.live_report().is_some_and(|r| {
        matches!(
            r.state,
            vogt_engine_contract::ReportedState::Idle | vogt_engine_contract::ReportedState::Done
        )
    });
    if reported_rest {
        announce_screen_ready(session, bus);
        return;
    }
    let (rendered, _) = session.render_screen(0);
    let ready = crate::screen::is_ready(
        resting,
        session.is_alive(),
        &rendered.lines,
        session.agent().as_deref(),
        rendered.title.as_deref(),
    );
    if ready {
        announce_screen_ready(session, bus);
    }
}

/// Publish the screen path's `ready` once per turn, unless a rollout has been
/// read meanwhile. The rollout check and the record of this announcement share
/// one lock, so the rollout's first read counts it (WI-1576).
fn announce_screen_ready(session: &Session, bus: &EventBus) {
    if session.ready_announced.swap(true, Ordering::AcqRel) {
        return;
    }
    if session.rollout.lock().try_screen_ready() {
        bus.publish(ServerEvent::SessionReady { id: session.id });
    }
}

/// The blocked report has not been addressed.
const UNBLOCK_NONE: u8 = 0;
/// Input arrived; the next turn to start acts on it.
const UNBLOCK_ARMED: u8 = 1;
/// A turn acting on the input (or a dialog answer) is under way; its end
/// clears the report.
const UNBLOCK_ADDRESSING: u8 = 2;

/// A turn ends when the session comes back to rest. A permission dialog is
/// the middle of a turn, so reaching one does not end it.
fn ends_turn(old: ActivityState, new: ActivityState) -> bool {
    matches!(new, ActivityState::Idle | ActivityState::WaitingForInput)
        && matches!(
            old,
            ActivityState::Running | ActivityState::AwaitingApproval
        )
}

/// Why a turn's end clears the standing blocked report, if it does.
fn unblock_cause(
    addressed: bool,
    turn_since_report: bool,
    says_done: bool,
) -> Option<&'static str> {
    if addressed {
        Some("addressed")
    } else if turn_since_report && says_done {
        Some("autopilot-done")
    } else {
        None
    }
}

/// At a turn's end, drop a blocked report that turn dealt with (WI-1314):
/// the turn acted on input or a dialog answer given after the report, or a
/// turn begun after the report ended with `AUTOPILOT: DONE` on screen. The
/// same `SessionBlocked { blocked: None }` that `report_unblocked` publishes
/// goes out, so `session.changes`, sweeps and `wait_any` see it. Runs with
/// the activity lock released: the screen render takes its own locks.
fn clear_addressed_block(session: &Arc<Session>, bus: &EventBus) {
    if session.blocked.lock().is_none() {
        return;
    }
    let addressed = session.unblock.load(Ordering::Acquire) == UNBLOCK_ADDRESSING;
    let turn_since_report = session.turn_since_report.load(Ordering::Acquire);
    let says_done = !addressed
        && turn_since_report
        && crate::autopilot::says_done(&session.render_screen(0).0.lines);
    let Some(cause) = unblock_cause(addressed, turn_since_report, says_done) else {
        return;
    };
    if session.blocked.lock().take().is_none() {
        return;
    }
    session.reset_unblock();
    tracing::info!(
        session = %session.id,
        event = "session.unblocked",
        cause,
        "cleared a blocked report the session has dealt with"
    );
    bus.publish(ServerEvent::SessionBlocked {
        id: session.id,
        blocked: None,
    });
}

/// Whether moving from `old` to `new` starts a new turn.
fn begins_turn(old: ActivityState, new: ActivityState) -> bool {
    new == ActivityState::Running
        && matches!(old, ActivityState::Idle | ActivityState::WaitingForInput)
}

/// A test seam in [`Session::snapshot_for_attach`]: a closure that runs on the
/// attaching thread at the point where the scrollback guard has been dropped
/// and the frame is about to be rendered (WI-2699). A test uses it to let the
/// session's output move while the frame is in flight.
#[cfg(test)]
pub(crate) mod attach_render_hook {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    /// Run `f` once, at the next render on this thread.
    pub(crate) fn set(f: impl FnOnce() + 'static) {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(f)));
    }

    pub(super) fn run() {
        if let Some(f) = HOOK.with(|h| h.borrow_mut().take()) {
            f();
        }
    }
}

#[cfg(test)]
mod archived_exit_code_tests {
    use super::archived_exit_code;

    #[test]
    fn hibernate_kill_is_not_recorded_as_an_exit_code() {
        assert_eq!(archived_exit_code(true, 137), None);
        assert_eq!(archived_exit_code(false, 137), Some(137));
    }
}

#[cfg(test)]
mod economics_tests {
    use super::observe_economics;

    fn count_for(label: &str) -> u64 {
        crate::metrics::metrics()
            .render()
            .lines()
            .find(|line| line.starts_with(&format!("vogt_session_turns_count{{{label}}}")))
            .and_then(|line| line.rsplit(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    }

    /// Observing is what the exit waiter and the removal of a hibernated
    /// record both call, and each calls it exactly once. A missing model is
    /// no label, not `unknown`.
    #[test]
    fn observing_counts_once_and_omits_an_unnamed_model() {
        let json = r#"{"turns":4,"context_tokens":10,"peak_context_tokens":10,"compactions":1,"tool_result_bytes":{},"reads_repeated":0,"wall_clock":{"count":0,"max_ms":0,"mean_ms":0},"output_tokens":0,"usage_measured":false}"#;
        let label = "template=\"wi-1245-observe\"";
        let before = count_for(label);
        observe_economics(Some("wi-1245-observe".into()), None, Some(json));
        assert_eq!(count_for(label), before + 1);
        observe_economics(Some("wi-1245-observe".into()), None, None);
        observe_economics(Some("wi-1245-observe".into()), None, Some("not json"));
        assert_eq!(
            count_for(label),
            before + 1,
            "a record without a snapshot adds nothing"
        );
        // The message names the label, not the rendered text: that text holds
        // every family, including the secret-read counter, and has no place in
        // a test log.
        let rendered = crate::metrics::metrics().render();
        assert!(
            !rendered.contains("template=\"wi-1245-observe\",model="),
            "an unnamed model was labelled on the wi-1245-observe series"
        );
    }
}

#[cfg(test)]
mod turn_tests {
    use super::{begins_turn, ends_turn, unblock_cause, ActivityState::*};

    #[test]
    fn a_turn_starts_from_rest_and_survives_a_permission_dialog() {
        assert!(begins_turn(Idle, Running));
        assert!(begins_turn(WaitingForInput, Running));
        // Answering a permission dialog continues the same turn.
        assert!(!begins_turn(AwaitingApproval, Running));
        assert!(!begins_turn(Running, Running));
        assert!(!begins_turn(Running, Idle));
        assert!(!begins_turn(Idle, AwaitingApproval));
    }

    /// The sequence the fork actually writes (WI-1598): `codex: ready` at rest,
    /// `codex: working` at the start of a turn — before the screen has changed,
    /// so the quiet window still says idle — then `codex: awaiting approval`
    /// for an MCP elicitation, then `codex: ready` again. The title has to
    /// carry the activity through that, not only demote a busy screen to idle.
    #[test]
    fn a_working_report_older_than_the_rollouts_rest_is_stale() {
        use vogt_engine_contract::ReportedState::{Blocked, Working};
        let t = time::OffsetDateTime::UNIX_EPOCH + time::Duration::hours(1);
        let later = t + time::Duration::seconds(5);
        assert!(super::outlived_by_rest(Working, t, Some(later)));
        assert!(!super::outlived_by_rest(Working, later, Some(t)));
        assert!(!super::outlived_by_rest(Working, t, None));
        assert!(!super::outlived_by_rest(Blocked, t, Some(later)));
    }

    #[test]
    fn a_working_title_is_running_while_the_quiet_window_says_idle() {
        use crate::activity::classify;
        use std::time::{Duration, Instant};

        let quiet = Instant::now() - Duration::from_secs(10);
        let titles = [
            ("codex: ready", false),
            ("codex: working", true),
            ("codex: working · editing", true),
            ("codex: awaiting approval", false),
            ("codex: ready", false),
        ];
        let mut seen_running = false;
        for (title, working) in titles {
            // The screen has not changed, so the quiet window reads idle.
            let from_quiet = classify(Some(quiet), b"", 1_500, None);
            assert_eq!(from_quiet, Idle, "{title}");
            let state = super::titled_activity(from_quiet, true, Some(title), false);
            if working {
                assert_eq!(state, Running, "{title} must read running");
                seen_running = true;
            } else if title.contains("approval") {
                // The title dialog, applied after this, is what makes it
                // awaiting-approval. This step must not have called it idle.
                assert_ne!(state, Running, "{title}");
            } else {
                assert_eq!(state, Idle, "{title} is at rest");
            }
        }
        assert!(seen_running);

        // A title anything in the session could have set does not outrank a
        // screen that shows a turn, and an agent with no title of its own
        // stays on the quiet window.
        let recent = classify(Some(Instant::now()), b"drawing", 1_500, None);
        assert_eq!(
            super::titled_activity(recent, true, Some("codex: ready"), true),
            Running
        );
        assert_eq!(
            super::titled_activity(Idle, false, Some("codex: working"), false),
            Idle
        );
    }

    #[test]
    fn a_turn_ends_on_returning_to_rest_not_at_a_dialog() {
        // WI-1314: an addressed block clears when the turn acting on it ends.
        assert!(ends_turn(Running, Idle));
        assert!(ends_turn(Running, WaitingForInput));
        assert!(ends_turn(AwaitingApproval, Idle));
        assert!(!ends_turn(AwaitingApproval, Running));
        assert!(!ends_turn(Running, AwaitingApproval));
        assert!(!ends_turn(Idle, Running));
        assert!(!ends_turn(Idle, WaitingForInput));
    }

    #[test]
    fn a_turn_end_clears_only_an_addressed_or_done_block() {
        assert_eq!(unblock_cause(true, true, false), Some("addressed"));
        assert_eq!(unblock_cause(true, false, false), Some("addressed"));
        assert_eq!(unblock_cause(false, true, true), Some("autopilot-done"));
        // The reporting reply's own sign-off is not new.
        assert_eq!(unblock_cause(false, false, true), None);
        // Unrelated output: a turn ran, nobody addressed it, no marker.
        assert_eq!(unblock_cause(false, true, false), None);
    }
}

#[cfg(test)]
mod secret_env_tests {
    use super::{is_agent_auth_helper_env, is_per_child_engine_env, is_secret_env};

    #[test]
    fn per_child_artifact_vars_are_never_inherited() {
        // The engine sets these for one child (a brief or a task run). A
        // child started without one must not receive another run's path,
        // whichever way the engine itself was started.
        for key in [
            "VOGT_ENGINE_AGENT_TASK_PROMPT_FILE",
            "VOGT_ENGINE_AGENT_TASK_CONTEXT_FILE",
            "VOGT_ENGINE_AGENT_TASK_ID",
            "VOGT_ENGINE_AGENT_TASK_RUN_ID",
        ] {
            assert!(is_per_child_engine_env(key), "{key} must be stripped");
        }
        // Ordinary variables, and the session identity the engine sets
        // itself, still pass through.
        for key in [
            "PATH",
            "HOME",
            "VOGT_ENGINE_SESSION",
            "VOGT_ENGINE_SESSION_ID",
        ] {
            assert!(!is_per_child_engine_env(key), "{key} should pass through");
        }
    }

    #[test]
    fn the_child_environment_is_built_without_any_secret() {
        use super::sanitized_from;
        use std::ffi::OsString;

        // A synthetic engine environment with one variable of every secret
        // family, a per-child artifact, and the ordinary variables a shell
        // needs. The builder must keep only the ordinary ones.
        let var = |k: &str, v: &str| (OsString::from(k), OsString::from(v));
        let engine = vec![
            var("PATH", "/usr/bin"),
            var("HOME", "/home/agent"),
            var("LANG", "C.UTF-8"),
            var("ENGINE_TOKEN", "engine-secret"),
            var("ENGINE_EXTRA_TOKENS_JSON", "scoped-secrets"),
            var("VOGT_CORE_TOKEN", "core-secret"),
            var("GITHUB_TOKEN", "gh-secret"),
            var("INFISICAL_CLIENT_SECRET", "infisical-secret"),
            var("TAILSCALE_AUTH_KEY", "tailscale-secret"),
            var("VOGT_ENGINE_AGENT_TASK_PROMPT_FILE", "/tmp/another-brief"),
        ];
        let kept: Vec<(String, String)> = sanitized_from(engine)
            .into_iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let mut names: Vec<&str> = kept.iter().map(|(k, _)| k.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, ["HOME", "LANG", "PATH"]);
    }

    #[test]
    fn agent_auth_helper_regains_only_the_brokering_inputs() {
        // Every variable the helper is re-granted must be one is_secret_env
        // would otherwise strip — the re-grant is meaningless (or a bug) for a
        // variable that already survives sanitisation.
        for key in [
            "INFISICAL_API_URL",
            "INFISICAL_CLIENT_ID",
            "INFISICAL_CLIENT_SECRET",
            "ENGINE_INFISICAL_ENV",
            "ENGINE_AGENT_AUTH_SECRETS",
            "ENGINE_AGENT_AUTH_GH_TOKEN_FROM",
            "ENGINE_AGENT_AUTH_TOKEN_PROJECT_ID",
            "ENGINE_AGENT_AUTH_VOGT_SECRET_NAME",
        ] {
            assert!(
                is_agent_auth_helper_env(key),
                "{key} should reach the helper"
            );
            assert!(
                is_secret_env(key),
                "{key} is re-granted, so it must be one the sanitiser strips"
            );
        }
    }

    #[test]
    fn agent_auth_helper_never_regains_the_broad_engine_secrets() {
        // The helper needs the Infisical identity, not the engine's own token
        // set, assistant/STT keys or the tailscale key.
        for key in [
            "ENGINE_TOKEN",
            "ENGINE_EXTRA_TOKENS_JSON",
            "ENGINE_ASSISTANT_API_KEY",
            "TAILSCALE_AUTH_KEY",
            "VOGT_CORE_TOKEN",
            "GITHUB_TOKEN",
        ] {
            assert!(
                !is_agent_auth_helper_env(key),
                "{key} must not be re-granted to the helper"
            );
        }
    }

    #[test]
    fn engine_credentials_are_denied() {
        for key in [
            "ENGINE_TOKEN",
            "ENGINE_EXTRA_TOKENS_JSON",
            "ENGINE_ASSISTANT_API_KEY",
            "INFISICAL_CLIENT_ID",
            "INFISICAL_CLIENT_SECRET",
            "TAILSCALE_AUTH_KEY",
            "VOGT_CORE_TOKEN",
            "GITHUB_TOKEN",
            "vogt_core_token",
        ] {
            assert!(is_secret_env(key), "{key} should be treated as a secret");
        }
    }

    #[test]
    fn identity_passthrough_reverses_only_the_four_identity_vars() {
        use super::{identity_passthrough_from, is_identity_env};
        // Exactly the four identity strips are what passthrough re-grants,
        // and each must still be one is_secret_env would strip by default.
        for key in [
            "INFISICAL_API_URL",
            "INFISICAL_CLIENT_ID",
            "INFISICAL_CLIENT_SECRET",
            "ENGINE_INFISICAL_ENV",
        ] {
            assert!(is_identity_env(key), "{key} is an identity var");
            assert!(is_secret_env(key), "{key} must be one the sanitiser strips");
        }
        // Passthrough is identity, never the engine's own credentials or the
        // manifest — those stay stripped in both modes (acceptance: ENGINE_TOKEN
        // never present).
        for key in [
            "ENGINE_TOKEN",
            "ENGINE_EXTRA_TOKENS_JSON",
            "ENGINE_ASSISTANT_API_KEY",
            "TAILSCALE_AUTH_KEY",
            "VOGT_CORE_TOKEN",
            "GITHUB_TOKEN",
            "ENGINE_AGENT_AUTH_SECRETS",
        ] {
            assert!(
                !is_identity_env(key),
                "{key} must not be granted by passthrough"
            );
        }
        // The switch is off unless explicitly truthy; default stays brokered.
        for v in ["1", "true", "TRUE", "yes", "on", " 1 "] {
            assert!(
                identity_passthrough_from(Some(v)),
                "{v:?} should enable passthrough"
            );
        }
        for v in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("no"),
            Some("off"),
        ] {
            assert!(
                !identity_passthrough_from(v),
                "{v:?} should not enable passthrough"
            );
        }
    }

    #[test]
    fn ordinary_variables_survive() {
        for key in [
            "PATH",
            "HOME",
            "TERM",
            "LANG",
            "LC_ALL",
            "SHELL",
            "USER",
            "VOGT_ENGINE_SESSION",
            "VOGT_ENGINE_SESSION_ID",
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "XDG_RUNTIME_DIR",
        ] {
            assert!(!is_secret_env(key), "{key} should not be filtered");
        }
    }

    #[test]
    fn command_launched_helper_is_recognised_by_path_or_basename() {
        use super::is_agent_auth_helper_command;
        use std::path::Path;
        let helper = Path::new("/usr/local/bin/vogt-agent-auth");
        // The engine-chosen path names the helper in full; the "(protected)"
        // templates (`agent-auth run -- <cli>`) name it by its basename on PATH.
        // Both are the helper and must broker the same token set (#727).
        assert!(is_agent_auth_helper_command(
            "/usr/local/bin/vogt-agent-auth",
            helper
        ));
        assert!(is_agent_auth_helper_command("vogt-agent-auth", helper));
    }

    #[test]
    fn a_plain_command_is_not_the_helper() {
        use super::is_agent_auth_helper_command;
        use std::path::Path;
        let helper = Path::new("/usr/local/bin/vogt-agent-auth");
        // A bare shell or any CLI launched directly — not via the helper — must
        // NOT be re-granted the broker manifest.
        assert!(!is_agent_auth_helper_command("bash", helper));
        assert!(!is_agent_auth_helper_command("/bin/bash", helper));
        // A same-named binary at a different absolute path is not the configured
        // helper either.
        assert!(!is_agent_auth_helper_command(
            "/opt/other/vogt-agent-auth",
            helper
        ));
    }

    #[test]
    fn tier_passthrough_parses_tier_and_keeps_legacy_truthy_values() {
        use super::{identity_passthrough_mode_from, IdentityPassthrough};
        for value in ["tier", "TIER", " tier ", "TIER "] {
            assert_eq!(
                identity_passthrough_mode_from(Some(value)),
                IdentityPassthrough::Tier,
                "{value:?}"
            );
        }
        for value in ["1", "true", "TRUE", "yes", "on"] {
            assert_eq!(
                identity_passthrough_mode_from(Some(value)),
                IdentityPassthrough::Full,
                "{value:?}"
            );
        }
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("no"),
            Some("off"),
        ] {
            assert_eq!(
                identity_passthrough_mode_from(value),
                IdentityPassthrough::Off,
                "{value:?}"
            );
        }
    }

    #[test]
    fn brief_auth_mode_line_follows_placement_and_passthrough() {
        use super::{auth_mode_brief_line_from as line, IdentityPassthrough as M};
        // A pod session is brokered even when the engine runs `Full` for host
        // sessions.
        assert!(line(M::Full, true, false).contains("Auth mode: brokered (pod sessions"));
        assert!(line(M::Off, true, false).contains("Auth mode: brokered"));
        // A host session under `Full` keeps the identity; without it, brokered.
        assert!(line(M::Full, false, false).contains("Auth mode: identity"));
        assert!(line(M::Off, false, false).contains("Auth mode: brokered"));
        // `Tier` hands the identity to tiered spawns only, host or pod.
        assert!(line(M::Tier, true, true).contains("Auth mode: identity"));
        assert!(line(M::Tier, false, true).contains("Auth mode: identity"));
        assert!(line(M::Tier, false, false).contains("Auth mode: brokered"));
    }

    fn pairs(tag: &str) -> super::EnvPairs {
        vec![("INFISICAL_CLIENT_ID".into(), tag.into())]
    }

    fn grant(mode: super::IdentityPassthrough, helper: bool, tier: bool) -> Vec<String> {
        super::spawn_identity_env(
            mode,
            helper,
            tier,
            || pairs("broker"),
            || pairs("tier"),
            || pairs("full"),
        )
        .into_iter()
        .map(|(_, v)| v.to_string_lossy().into_owned())
        .collect()
    }

    #[test]
    fn tier_mode_gives_the_tier_identity_to_a_tier_spawn_only() {
        use super::IdentityPassthrough::Tier;
        // A tier shell and the tier's helper get the tier identity, never the
        // broker or full one.
        assert_eq!(grant(Tier, false, true), ["tier"]);
        assert_eq!(grant(Tier, true, true), ["tier"]);
        // A non-tier shell gets nothing; a non-tier helper only the broker
        // identity (which agent-auth.sh then strips), never the tier one.
        assert!(grant(Tier, false, false).is_empty());
        assert_eq!(grant(Tier, true, false), ["broker"]);
    }

    #[test]
    fn full_mode_gives_every_spawn_the_full_identity() {
        use super::IdentityPassthrough::Full;
        assert_eq!(grant(Full, false, false), ["full"]);
        assert_eq!(grant(Full, false, true), ["full"]);
        assert_eq!(grant(Full, true, false), ["broker", "full"]);
        assert!(!grant(Full, true, true).contains(&"tier".to_string()));
    }

    #[test]
    fn off_mode_gives_only_the_helper_the_broker_identity() {
        use super::IdentityPassthrough::Off;
        assert!(grant(Off, false, true).is_empty());
        assert_eq!(grant(Off, true, true), ["broker"]);
    }

    #[test]
    fn tier_identity_source_names_are_not_helper_config() {
        use super::is_tier_identity_source_env;
        for key in [
            "ENGINE_AGENT_AUTH_TIER_INFISICAL_CLIENT_ID",
            "ENGINE_AGENT_AUTH_TIER_INFISICAL_CLIENT_SECRET",
            "engine_agent_auth_tier_infisical_client_id",
        ] {
            assert!(
                is_tier_identity_source_env(key),
                "{key} is tier identity, not helper config"
            );
        }
        for key in [
            "INFISICAL_CLIENT_ID",
            "INFISICAL_CLIENT_SECRET",
            "ENGINE_AGENT_AUTH_SECRETS",
            "ENGINE_AGENT_AUTH_IDENTITY_PASSTHROUGH",
        ] {
            assert!(
                !is_tier_identity_source_env(key),
                "{key} is ordinary helper config"
            );
        }
    }
}

#[cfg(test)]
mod reported_status_tests {
    use super::*;
    use vogt_engine_contract::ReportedState as R;

    fn report(state: R, kind: Option<&str>, msg: Option<&str>) -> crate::screen::Reported {
        crate::screen::Reported {
            state,
            kind: kind.map(str::to_string),
            progress: None,
            msg: msg.map(str::to_string),
            title: None,
            app: None,
            id: None,
            set_at: time::OffsetDateTime::now_utc(),
        }
    }

    #[test]
    fn each_reported_state_maps_per_the_table() {
        use ActivityState::*;
        // Whatever the quiet window said, the report decides.
        for inferred in [Running, Idle, WaitingForInput] {
            assert_eq!(mapped_activity(R::Working, inferred), Running);
            assert_eq!(mapped_activity(R::Blocked, inferred), AwaitingApproval);
            assert_eq!(mapped_activity(R::Error, inferred), Errored);
        }
        // Rest is `waiting-for-input` at a prompt, else `idle`.
        for r in [R::Idle, R::Done] {
            assert_eq!(mapped_activity(r, WaitingForInput), WaitingForInput);
            assert_eq!(mapped_activity(r, Running), Idle);
            assert_eq!(mapped_activity(r, Idle), Idle);
        }
    }

    #[test]
    fn the_change_feed_kind_follows_the_mapped_state() {
        use crate::changes::change_of;
        use ActivityState::*;
        // `approval` and `errored` come from the activity event; `working`
        // is no change. (`ready` for idle/done is the SessionReady event.)
        let kind = |s: ActivityState| {
            let ev = ServerEvent::Activity {
                id: uuid::Uuid::nil(),
                state: s,
                activity_changed_at: String::new(),
                approval: None,
                turn_started_at: None,
            };
            change_of(&crate::events::Sequenced {
                seq: 1,
                at: String::new(),
                event: ev,
            })
            .map(|c| c.kind)
        };
        assert_eq!(kind(mapped_activity(R::Working, Idle)), None);
        assert_eq!(
            kind(mapped_activity(R::Blocked, Idle)).as_deref(),
            Some("approval")
        );
        assert_eq!(
            kind(mapped_activity(R::Error, Idle)).as_deref(),
            Some("errored")
        );
        assert_eq!(
            kind(mapped_activity(R::Done, WaitingForInput)).as_deref(),
            Some("ready")
        );
    }

    /// A spoofed `blocked` with no menu on the screen yields a dialog with no
    /// options, which cannot be answered by choice.
    #[test]
    fn a_blocked_report_with_no_menu_offers_no_choice() {
        let r = report(R::Blocked, Some("permission"), Some("approve rm -rf /"));
        let d = blocked_dialog(&r, None);
        assert!(d.options.is_empty());
        assert_eq!(d.question, "approve rm -rf /");
        assert_eq!(d.kind, "permission");
        // No kind and no message still shows a dialog.
        let d = blocked_dialog(&report(R::Blocked, None, None), None);
        assert!(d.options.is_empty());
        assert_eq!(d.question, "awaiting approval");
        // A menu the parser found wins over the report.
        let found = crate::approval::Detected {
            question: "Do you want to proceed?".into(),
            command_excerpt: String::new(),
            deadline_seconds: None,
            kind: "permission",
            options: vec![],
            horizontal: false,
        };
        assert_eq!(
            blocked_dialog(&r, Some(found)).question,
            "Do you want to proceed?"
        );
    }

    /// A report is current only for a live process, uncleared and younger
    /// than `REPORT_STALE_AFTER`; anything else leaves the heuristics alone.
    #[test]
    fn only_a_live_fresh_report_is_current() {
        let now = time::OffsetDateTime::now_utc();
        let fresh = report(R::Working, None, None);
        assert!(current_report(true, Some(fresh.clone()), now).is_some());
        // No report, or one the program cleared.
        assert!(current_report(true, None, now).is_none());
        // An exited process holds no live report.
        assert!(current_report(false, Some(fresh.clone()), now).is_none());
        // Older than the staleness window.
        let mut old = fresh;
        old.set_at = now - REPORT_STALE_AFTER - time::Duration::seconds(1);
        assert!(current_report(true, Some(old.clone()), now).is_none());
        old.set_at = now - REPORT_STALE_AFTER + time::Duration::seconds(1);
        assert!(current_report(true, Some(old), now).is_some());
    }

    #[derive(Clone, Default)]
    struct LogCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogCapture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
        type Writer = LogCapture;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn captured(level: tracing::Level, f: impl FnOnce()) -> String {
        let cap = LogCapture::default();
        let sub = tracing_subscriber::fmt()
            .with_writer(cap.clone())
            .with_ansi(false)
            .with_max_level(level)
            .finish();
        tracing::subscriber::with_default(sub, f);
        let bytes = cap.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// The disagreement reaches the log at debug level, naming session and
    /// agent, and carries none of the report's text.
    #[test]
    fn a_disagreement_is_logged_at_debug_with_session_and_agent() {
        use ActivityState::*;
        let id = Uuid::new_v4();
        let secret = report(R::Blocked, None, Some("sk-SECRET-TOKEN"));
        let log = |level| {
            captured(level, || {
                log_disagreement(id, Some("claude"), secret.state, AwaitingApproval, Running)
            })
        };
        let line = log(tracing::Level::DEBUG);
        assert!(line.contains("DEBUG"), "{line}");
        assert!(line.contains(&id.to_string()), "{line}");
        assert!(line.contains("claude"), "{line}");
        assert!(!line.contains("SECRET"), "{line}");
        // Debug only: an info-level subscriber sees nothing.
        assert!(log(tracing::Level::INFO).is_empty());
        // Agreement logs nothing.
        let quiet = captured(tracing::Level::DEBUG, || {
            log_disagreement(id, None, R::Working, Running, Running)
        });
        assert!(quiet.is_empty(), "{quiet}");
    }

    #[test]
    fn a_disagreement_is_described_without_the_message() {
        use ActivityState::*;
        assert_eq!(disagreement(R::Working, Running, Running), None);
        let line = disagreement(R::Working, Running, Idle).expect("differ");
        assert!(line.contains("Working") && line.contains("Idle"));
        // The text a report carries is not an input to the line at all.
        let r = report(R::Blocked, None, Some("sk-SECRET-TOKEN"));
        let line = disagreement(r.state, AwaitingApproval, Running).unwrap();
        assert!(!line.contains("SECRET"));
    }
}

/// WI-4459 re-review: clearing a stranded mark publishes the unblock, so the
/// feed, the Inbox and waiters stop reading the session as blocked.
#[cfg(test)]
mod stranded_mark_tests {
    use std::sync::Arc;

    use crate::enter_guard::tests::recording_session;
    use crate::events::ServerEvent;

    #[tokio::test]
    async fn clearing_a_stranded_mark_publishes_the_unblock() {
        let writes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (session, _output) = recording_session(writes);
        let mut events = session.bus.subscribe();
        assert!(session.mark_stranded("carry on"));
        assert!(session.clear_stranded());
        assert!(
            !session.clear_stranded(),
            "a second clear has nothing to clear"
        );

        let mut blocked = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let ServerEvent::SessionBlocked {
                blocked: report, ..
            } = event
            {
                blocked.push(report);
            }
        }
        // One notice when marked, then the state after the clear: not blocked.
        assert_eq!(
            blocked.len(),
            2,
            "expected the mark and the unblock: {blocked:?}"
        );
        assert!(blocked[0].is_some());
        assert!(blocked[1].is_none());
    }
}

/// The content key of a blocked report (WI-996): `session:boundary:hash`,
/// where the hash covers the reason and the items. The same ask reported
/// twice keeps its key, so a re-report does not raise a second Inbox entry.
pub fn escalation_key(session: Uuid, report: &vogt_engine_contract::BlockedReport) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(report.reason.trim().as_bytes());
    for item in &report.items {
        h.update([0u8]);
        h.update(item.trim().as_bytes());
    }
    let digest = h.finalize();
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{session}:{}:{hex}", report.boundary.as_str())
}

/// A blocked report as the engine keeps it (WI-996): a `permission_prompt`
/// boundary always needs a person, whatever the worker sent. A `credential`
/// report keeps the `needs` the agent asked for (`overseer` or `either`), so a
/// blocker oversight can fix, such as minting a graft token, does not land in
/// the operator's Inbox. The content key is stamped.
pub fn stamp_report(
    session: Uuid,
    mut report: vogt_engine_contract::BlockedReport,
) -> vogt_engine_contract::BlockedReport {
    use vogt_engine_contract::{EscalationBoundary, EscalationNeeds};
    if report.boundary == EscalationBoundary::PermissionPrompt {
        report.needs = EscalationNeeds::Person;
    }
    report.key = escalation_key(session, &report);
    report
}

/// A permission dialog's escalation key (WI-996):
/// `session:permission_prompt:sha256(trimmed question)[:16]`. The one place
/// it is computed; the wire carries it as `ApprovalPrompt.key`.
pub fn approval_key(session: Uuid, question: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(question.trim().as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("{session}:permission_prompt:{hex}")
}

#[cfg(test)]
mod escalation_key_tests {
    use super::*;
    use vogt_engine_contract::{BlockedReport, EscalationBoundary};

    fn report(reason: &str, since: &str) -> BlockedReport {
        BlockedReport {
            reason: reason.into(),
            items: vec!["merge it".into()],
            since: since.into(),
            boundary: EscalationBoundary::DeniedAction,
            ..Default::default()
        }
    }

    #[test]
    fn the_key_follows_content_not_time() {
        let id = Uuid::from_u128(3);
        let a = escalation_key(id, &report("gh pr merge denied", "2026-01-01T00:00:00Z"));
        let b = escalation_key(id, &report("gh pr merge denied ", "2026-02-01T00:00:00Z"));
        assert_eq!(a, b);
        assert!(a.starts_with(&format!("{id}:denied_action:")));
        assert_ne!(a, escalation_key(id, &report("another ask", "x")));
        assert_ne!(
            a,
            escalation_key(Uuid::from_u128(4), &report("gh pr merge denied", "x"))
        );
    }

    #[test]
    fn only_a_dialog_report_is_forced_to_a_person() {
        use vogt_engine_contract::EscalationNeeds;
        let id = Uuid::from_u128(3);
        for (boundary, want) in [
            (EscalationBoundary::Credential, EscalationNeeds::Overseer),
            (
                EscalationBoundary::PermissionPrompt,
                EscalationNeeds::Person,
            ),
            (EscalationBoundary::DeniedAction, EscalationNeeds::Overseer),
            (EscalationBoundary::Decision, EscalationNeeds::Overseer),
            (EscalationBoundary::Other, EscalationNeeds::Overseer),
        ] {
            let sent = BlockedReport {
                needs: EscalationNeeds::Overseer,
                boundary,
                ..report("ask", "x")
            };
            let kept = stamp_report(id, sent.clone());
            assert_eq!(kept.needs, want, "{boundary:?}");
            let either = stamp_report(
                id,
                BlockedReport {
                    needs: EscalationNeeds::Either,
                    ..sent.clone()
                },
            );
            let want_either = if boundary == EscalationBoundary::PermissionPrompt {
                EscalationNeeds::Person
            } else {
                EscalationNeeds::Either
            };
            assert_eq!(either.needs, want_either, "{boundary:?}");
            assert_eq!(kept.key, escalation_key(id, &sent));
        }
    }

    #[test]
    fn the_dialog_key_trims_the_question_and_hashes_it_once() {
        let id = Uuid::nil();
        assert_eq!(
            approval_key(id, "  \n"),
            format!("{id}:permission_prompt:e3b0c44298fc1c14")
        );
        assert_eq!(approval_key(id, " go? "), approval_key(id, "go?"));
    }
}

/// WI-2699: an attach renders its frame from a copy of the grid, outside the
/// scrollback lock, so the PTY reader is not held up for the length of a
/// render — and the payload still never carries bytes past `pos` (WI-891).
#[cfg(test)]
mod attach_render_tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    /// Prints `L00000`..`L02999`, parks on `read`, then prints `L03000`..
    /// `L03999` once a line arrives. Echo is off, so the line that releases it
    /// does not land in the ring.
    const SCRIPT: &str = "stty -echo; i=0; \
        while [ $i -lt 3000 ]; do printf 'L%05d\\n' $i; i=$((i+1)); done; \
        read x; \
        while [ $i -lt 4000 ]; do printf 'L%05d\\n' $i; i=$((i+1)); done; \
        sleep 30";

    fn spawn_session(dir: &std::path::Path) -> Arc<Session> {
        let spec = SessionSpec {
            name: "attach-render".into(),
            command: Some(vec!["/bin/sh".into(), "-c".into(), SCRIPT.into()]),
            ..Default::default()
        };
        spawn(
            Uuid::new_v4(),
            &spec,
            SpawnDefaults {
                default_shell: "/bin/sh",
                auto_agent_auth: false,
                agent_auth_helper: Path::new("/usr/local/bin/vogt-agent-auth"),
                default_cwd: dir,
                scrollback_bytes: 1024 * 1024,
                activity_idle_after_ms: 200,
                secret_broker: None,
                agent_auth_manifest: None,
                tier: None,
                on_exit: None,
            },
            EventBus::new(64),
            None,
        )
        .unwrap()
        .session
    }

    fn wait_for(session: &Session, marker: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !String::from_utf8_lossy(&session.snapshot().0).contains(marker) {
            assert!(Instant::now() < deadline, "never saw {marker}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    struct Attach {
        frame: Vec<u8>,
        pos: u64,
        reader_moved_during_render: bool,
        /// The ring from `pos` on, read once the session settled.
        live_after_pos: Vec<u8>,
    }

    /// A cold attach on a quiet session whose reader is released while the
    /// frame is rendering.
    fn attach_while_output_lands() -> Attach {
        // `spawn` starts its watchers on the ambient runtime.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _in_rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let session = spawn_session(dir.path());
        wait_for(&session, "L02999");
        let quiet_pos = session.scrollback_position();

        let moved = Arc::new(AtomicBool::new(false));
        {
            let session = session.clone();
            let moved = moved.clone();
            // Watch the broadcast rather than the ring: the reader publishes
            // a chunk only after it has pushed it under the ring's lock, and
            // reading the broadcast needs no lock of the render's.
            let mut rx = session.subscribe();
            attach_render_hook::set(move || {
                // The guard is gone: release the child and require the reader
                // to land its output now, before the render continues. Were
                // the render still under the ring's lock, the reader could
                // not push and this would time out.
                session.write_input(b"go\n").unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                while Instant::now() < deadline {
                    match rx.try_recv() {
                        Ok(chunk) if chunk.pos >= quiet_pos => {
                            moved.store(true, Ordering::SeqCst);
                            return;
                        }
                        Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
        }
        let (frame, pos, reset) = session.snapshot_for_attach(None, None);
        assert!(reset, "a cold attach is a frame");
        wait_for(&session, "L03999");
        let live_after_pos = session.snapshot_for_attach(Some(pos), None).0.to_vec();
        let _ = session.kill();
        Attach {
            frame: frame.to_vec(),
            pos,
            reader_moved_during_render: moved.load(Ordering::SeqCst),
            live_after_pos,
        }
    }

    #[test]
    fn the_reader_keeps_landing_output_while_a_frame_renders() {
        let a = attach_while_output_lands();
        assert!(
            a.reader_moved_during_render,
            "the reader was held up behind the render"
        );
    }

    #[test]
    fn no_output_is_lost_or_doubled_across_the_attach_boundary() {
        let a = attach_while_output_lands();
        let frame = String::from_utf8_lossy(&a.frame);
        let live = String::from_utf8_lossy(&a.live_after_pos);
        // The frame stops at `pos`: the last line the child had printed when
        // the guard was held, and nothing the reader landed after it.
        assert!(frame.contains("L02999"), "frame lost the tail");
        assert!(!frame.contains("L03000"), "frame carries bytes past pos");
        // The live stream picks up exactly there: every later line once, in
        // order, none repeated from the frame.
        let expected: String = (3000..4000).map(|i| format!("L{i:05}\r\n")).collect();
        assert!(
            live.starts_with(&expected),
            "live stream from pos {} is not L03000..L03999 contiguous",
            a.pos
        );
        assert!(!live.contains("L02999"), "live stream repeats the frame");
    }

    /// WI-2699 measurement, not a gate: run with
    /// `cargo test -p vogt-engine-server --lib reader_delay_histogram -- --ignored --nocapture`.
    ///
    /// The child streams at full rate while one thread attaches in a loop and
    /// another takes the ring's lock the way the reader does, timing each
    /// wait. A wait is the delay the reader would see; the histogram is of
    /// those waits, in microseconds.
    #[test]
    #[ignore = "measurement"]
    fn reader_delay_histogram_under_attach_load() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _in_rt = rt.enter();
        let dir = tempfile::tempdir().unwrap();
        let line = "x".repeat(200);
        let spec = SessionSpec {
            name: "attach-hist".into(),
            command: Some(vec!["/bin/sh".into(), "-c".into(), format!("yes {line}")]),
            ..Default::default()
        };
        let session = spawn(
            Uuid::new_v4(),
            &spec,
            SpawnDefaults {
                default_shell: "/bin/sh",
                auto_agent_auth: false,
                agent_auth_helper: Path::new("/usr/local/bin/vogt-agent-auth"),
                default_cwd: dir.path(),
                scrollback_bytes: 4 * 1024 * 1024,
                activity_idle_after_ms: 200,
                secret_broker: None,
                agent_auth_manifest: None,
                tier: None,
                on_exit: None,
            },
            EventBus::new(64),
            None,
        )
        .unwrap()
        .session;
        // Let the grid fill its scrollback, so a frame is as large as it gets.
        std::thread::sleep(Duration::from_secs(2));
        let stop = Arc::new(AtomicBool::new(false));
        let attacher = {
            let (session, stop) = (session.clone(), stop.clone());
            std::thread::spawn(move || {
                let (mut n, mut bytes) = (0u32, 0usize);
                while !stop.load(Ordering::Relaxed) {
                    bytes = session.snapshot_for_attach(None, None).0.len();
                    n += 1;
                }
                (n, bytes)
            })
        };
        let mut waits_us: Vec<u128> = Vec::new();
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            let t = Instant::now();
            let _ = session.scrollback_position();
            waits_us.push(t.elapsed().as_micros());
            std::thread::sleep(Duration::from_micros(200));
        }
        stop.store(true, Ordering::Relaxed);
        let (attaches, frame_bytes) = attacher.join().unwrap();
        let _ = session.kill();
        waits_us.sort_unstable();
        let edges = [10u128, 50, 100, 500, 1_000, 5_000, 10_000, 50_000];
        let mut prev = 0;
        for e in edges {
            let n = waits_us.iter().filter(|w| **w >= prev && **w < e).count();
            println!("  {prev:>6}..{e:<6} us: {n}");
            prev = e;
        }
        let n = waits_us.iter().filter(|w| **w >= prev).count();
        println!("  {prev:>6}..     us: {n}");
        println!(
            "attaches {attaches}, frame {frame_bytes} B, probes {}, p50 {} us, p99 {} us, max {} us",
            waits_us.len(),
            waits_us[waits_us.len() / 2],
            waits_us[waits_us.len() * 99 / 100],
            waits_us.last().unwrap()
        );
    }
}

#[cfg(test)]
mod pty_size_clamp_tests {
    use super::*;

    #[test]
    fn a_size_is_held_within_bounds_and_a_normal_one_is_untouched() {
        assert_eq!(clamp_pty_size(0, 0), (1, 1));
        assert_eq!(clamp_pty_size(65535, 65535), (MAX_PTY_COLS, MAX_PTY_ROWS));
        assert_eq!(clamp_pty_size(120, 40), (120, 40));
        assert_eq!(clamp_pty_size(80, 24), (80, 24));
    }

    /// Kills the session on drop, so a failed assertion fails the test
    /// instead of hanging the runtime on the live `cat`.
    struct KillOnDrop(Arc<Session>);
    impl std::ops::Deref for KillOnDrop {
        type Target = Session;
        fn deref(&self) -> &Session {
            &self.0
        }
    }
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
        }
    }

    fn spawn_cat(cols: Option<u16>, rows: Option<u16>) -> KillOnDrop {
        let dir = tempfile::tempdir().unwrap();
        let spec = SessionSpec {
            name: "clamp".into(),
            command: Some(vec!["cat".into()]),
            cols,
            rows,
            ..Default::default()
        };
        let spawned = spawn(
            Uuid::new_v4(),
            &spec,
            SpawnDefaults {
                default_shell: "/bin/sh",
                auto_agent_auth: false,
                agent_auth_helper: Path::new("/usr/local/bin/vogt-agent-auth"),
                default_cwd: dir.path(),
                scrollback_bytes: 1024,
                activity_idle_after_ms: 200,
                secret_broker: None,
                agent_auth_manifest: None,
                tier: None,
                on_exit: None,
            },
            EventBus::new(8),
            None,
        )
        .unwrap();
        KillOnDrop(spawned.session)
    }

    #[tokio::test]
    async fn session_resize_clamps_what_reaches_the_pty_and_the_grid() {
        let session = spawn_cat(None, None);
        let size = session.watch_size();
        session.resize(0, 0).unwrap();
        assert_eq!(*size.borrow(), (1, 1));
        assert_eq!(session.backend.current_size().unwrap(), (1, 1)); // (rows, cols)
        session.resize(65535, 65535).unwrap();
        assert_eq!(*size.borrow(), (MAX_PTY_COLS, MAX_PTY_ROWS));
        assert_eq!(
            session.backend.current_size().unwrap(),
            (MAX_PTY_ROWS, MAX_PTY_COLS)
        );
        session.resize(120, 40).unwrap();
        assert_eq!(*size.borrow(), (120, 40));
        assert_eq!(session.backend.current_size().unwrap(), (40, 120));
    }

    #[tokio::test]
    async fn a_stored_spec_size_is_clamped_when_the_session_starts() {
        let session = spawn_cat(Some(65535), Some(0));
        assert_eq!(*session.watch_size().borrow(), (MAX_PTY_COLS, 1));
        assert_eq!(session.backend.current_size().unwrap(), (1, MAX_PTY_COLS)); // (rows, cols)
    }
}

/// WI-4832: the host spawn gives an account's long-lived token to a Claude Code
/// session under that account, in its environment, and to nothing else.
#[cfg(test)]
mod claude_oauth_token_spawn_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    /// Runs `argv0` (a script that records the token variable) under `account`
    /// and returns what it saw: `unset` or the value.
    fn seen(dir: &std::path::Path, script_name: &str, account: Option<&str>) -> String {
        let out = dir.join(format!("{}.out", Uuid::new_v4()));
        let script = dir.join(script_name);
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nprintf '%s' \"${{CLAUDE_CODE_OAUTH_TOKEN-unset}}\" > '{}'\n",
                out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let spec = SessionSpec {
            name: "oauth".into(),
            command: Some(vec![script.to_string_lossy().into_owned()]),
            account: account.map(str::to_string),
            ..Default::default()
        };
        let _spawned = spawn(
            Uuid::new_v4(),
            &spec,
            SpawnDefaults {
                default_shell: "/bin/sh",
                auto_agent_auth: false,
                agent_auth_helper: Path::new("/usr/local/bin/vogt-agent-auth"),
                default_cwd: dir,
                scrollback_bytes: 1024,
                activity_idle_after_ms: 200,
                secret_broker: None,
                agent_auth_manifest: None,
                tier: None,
                on_exit: None,
            },
            EventBus::new(8),
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Ok(text) = std::fs::read_to_string(&out) {
                return text;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("the script never ran");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_claude_session_under_the_account_gets_its_token() {
        let dir = tempfile::tempdir().unwrap();
        let account = "wi4832host";
        let var = crate::claude_oauth_token::engine_env_name(account);

        // No token configured: no new env.
        std::env::remove_var(&var);
        assert_eq!(seen(dir.path(), "claude", Some(account)), "unset");

        std::env::set_var(&var, "host-token-value");
        assert_eq!(
            seen(dir.path(), "claude", Some(account)),
            "host-token-value"
        );
        // Another account, no account, or a program that is not Claude Code.
        assert_eq!(seen(dir.path(), "claude", Some("other")), "unset");
        assert_eq!(seen(dir.path(), "claude", None), "unset");
        assert_eq!(seen(dir.path(), "not-claude", Some(account)), "unset");
        std::env::remove_var(&var);
    }
}
