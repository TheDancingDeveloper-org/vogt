//! Root Fluent 2 desktop shell (`VogtApp`) and feature view modules.

pub mod helpers;
mod inbox;
mod sessions;
mod settings;
mod status;
mod terminal;
mod work;

use std::sync::Arc;

use fluent_core::gpui::{
    div, prelude::*, px, App, AsyncApp, ClickEvent, Context, Entity, FontWeight, IntoElement,
    Render, SharedString, Subscription, WeakEntity, Window,
};
use fluent_core::{TextRampExt as _, Theme, ThemeProvider as _};
use fluent_layout::{MessageBar, MessageIntent, Nav, NavCategory, NavItem};
use fluent_primitives::{
    Button, ButtonSize, ConnectionBadge, ConnectionBadgeState, CounterBadge, Searchbox,
    TerminalGrid, TerminalView, TerminalViewEvent, TextInput,
};

use crate::client::{validate_reason, HttpVogtClient, MockVogtClient, VogtApi, VogtError};
use crate::config::{sanitize_base_url, ConnectionConfig, ThemePreference};
use crate::models::{
    AuthCheck, CoreStatus, CoverageResult, DecisionListResult, InboxListResult, OperationalStatus,
    PlaceMetrics, SessionScreen, SessionSweepResult, WorkDetail, WorkListResult,
};
use crate::state::{
    count_active_inbox, count_pending_decisions, needs_attention, sync_screen_to_grid,
    terminal_key_to_input, InboxTab, LoadState, NavSection, SessionFilter, WorkStateFilter,
};

struct DashboardSnapshot {
    auth: Result<AuthCheck, VogtError>,
    sessions: Result<SessionSweepResult, VogtError>,
    work: Result<WorkListResult, VogtError>,
    inbox: Result<InboxListResult, VogtError>,
    decisions: Result<DecisionListResult, VogtError>,
    operational: Result<OperationalStatus, VogtError>,
    core: Result<CoreStatus, VogtError>,
    coverage: Result<CoverageResult, VogtError>,
    metrics: Result<PlaceMetrics, VogtError>,
}

/// Root GPUI view for the Vogt native desktop application.
pub struct VogtApp {
    pub(crate) config: ConnectionConfig,
    pub(crate) api: Option<Arc<dyn VogtApi>>,
    pub(crate) connection_state: ConnectionBadgeState,
    pub(crate) connection_label: SharedString,
    pub(crate) identity_summary: Option<String>,
    pub(crate) active_section: NavSection,
    pub(crate) nav: Entity<Nav>,
    pub(crate) banner: Option<(MessageIntent, SharedString, SharedString)>,

    // Sessions state
    pub(crate) sessions: LoadState<SessionSweepResult>,
    pub(crate) selected_session_id: Option<String>,
    pub(crate) session_filter: SessionFilter,
    pub(crate) session_search: Entity<Searchbox>,
    pub(crate) session_reason_input: Entity<TextInput>,

    // Work state
    pub(crate) work_list: LoadState<WorkListResult>,
    pub(crate) selected_work_ref: Option<String>,
    pub(crate) work_detail: LoadState<WorkDetail>,
    pub(crate) work_filter: WorkStateFilter,
    pub(crate) work_search: Entity<Searchbox>,
    pub(crate) work_comment_input: Entity<TextInput>,
    pub(crate) work_reason_input: Entity<TextInput>,

    // Inbox & Decisions state
    pub(crate) inbox: LoadState<InboxListResult>,
    pub(crate) decisions: LoadState<DecisionListResult>,
    pub(crate) inbox_tab: InboxTab,
    pub(crate) selected_inbox_key: Option<String>,
    pub(crate) selected_decision_id: Option<String>,
    pub(crate) selected_decision_option: Option<String>,
    pub(crate) decision_note_input: Entity<TextInput>,
    pub(crate) inbox_reason_input: Entity<TextInput>,

    // Live Terminal state
    pub(crate) terminal_session_id: Option<String>,
    pub(crate) terminal_screen: LoadState<SessionScreen>,
    pub(crate) terminal_grid: Entity<TerminalGrid>,
    pub(crate) terminal_view: Entity<TerminalView>,
    pub(crate) terminal_input: Entity<TextInput>,

    // Status & diagnostics
    pub(crate) operational_status: LoadState<OperationalStatus>,
    pub(crate) core_status: LoadState<CoreStatus>,
    pub(crate) coverage: LoadState<CoverageResult>,
    pub(crate) place_metrics: LoadState<PlaceMetrics>,

    // Connection & settings inputs
    pub(crate) settings_url_input: Entity<TextInput>,
    pub(crate) settings_token_input: Entity<TextInput>,
    pub(crate) settings_test_result: Option<(MessageIntent, SharedString)>,

    pub(crate) is_dark: bool,
    pub(crate) refresh_epoch: u64,
    _subscriptions: Vec<Subscription>,
}

impl VogtApp {
    /// Construct the root desktop application view.
    ///
    /// Pass `api_override` in tests (or custom embeds) to inject a deterministic [`VogtApi`].
    pub fn new(
        config: ConnectionConfig,
        api_override: Option<Arc<dyn VogtApi>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let weak_self = cx.entity().downgrade();

        let nav = cx.new(|cx| {
            let weak = weak_self.clone();
            Nav::new(cx)
                .category(
                    NavCategory::new("Workspace")
                        .item(
                            NavItem::new(NavSection::Sessions.id(), NavSection::Sessions.label())
                                .icon(NavSection::Sessions.icon()),
                        )
                        .item(
                            NavItem::new(NavSection::Work.id(), NavSection::Work.label())
                                .icon(NavSection::Work.icon()),
                        )
                        .item(
                            NavItem::new(NavSection::Inbox.id(), NavSection::Inbox.label())
                                .icon(NavSection::Inbox.icon()),
                        )
                        .item(
                            NavItem::new(NavSection::Terminal.id(), NavSection::Terminal.label())
                                .icon(NavSection::Terminal.icon()),
                        ),
                )
                .category(
                    NavCategory::new("System")
                        .item(
                            NavItem::new(NavSection::Status.id(), NavSection::Status.label())
                                .icon(NavSection::Status.icon()),
                        )
                        .item(
                            NavItem::new(NavSection::Settings.id(), NavSection::Settings.label())
                                .icon(NavSection::Settings.icon()),
                        ),
                )
                .selected(NavSection::Sessions.id())
                .on_select(move |id: SharedString, cx: &mut App| {
                    if let Some(section) = NavSection::from_id(id.as_ref()) {
                        let _ = weak.update(cx, |this, cx| {
                            this.navigate(section, cx);
                        });
                    }
                })
        });

        let session_search = cx.new(|_| {
            let weak = weak_self.clone();
            Searchbox::new()
                .accessible_name("Filter sessions")
                .placeholder("Search sessions, work items, projects…")
                .on_change(move |_, cx| {
                    let _ = weak.update(cx, |_, cx| cx.notify());
                })
        });

        let session_reason_input = cx.new(|_| {
            TextInput::new()
                .accessible_name("Session action reason")
                .placeholder("Reason for audited session action…")
        });

        let work_search = cx.new(|_| {
            let weak = weak_self.clone();
            Searchbox::new()
                .accessible_name("Filter work items")
                .placeholder("Search WI refs, titles, projects…")
                .on_change(move |_, cx| {
                    let _ = weak.update(cx, |_, cx| cx.notify());
                })
        });

        let work_comment_input = cx.new(|_| {
            TextInput::new()
                .accessible_name("Work item comment")
                .placeholder("Write a comment…")
        });

        let work_reason_input = cx.new(|_| {
            TextInput::new()
                .accessible_name("Work item audit reason")
                .placeholder("Reason for transition or comment…")
        });

        let decision_note_input = cx.new(|_| {
            TextInput::new()
                .accessible_name("Decision answer note")
                .placeholder("Optional note for the requesting agent…")
        });

        let inbox_reason_input = cx.new(|_| {
            TextInput::new()
                .accessible_name("Inbox or decision audit reason")
                .placeholder("Reason for audited triage or decision…")
        });

        let terminal_grid = cx.new(|_| TerminalGrid::new(100, 24));
        let terminal_view = cx.new(|cx| {
            TerminalView::new(terminal_grid.clone(), cx).label("Vogt live session terminal")
        });

        let terminal_sub = cx.subscribe(&terminal_view, |this, _, ev: &TerminalViewEvent, cx| {
            if let TerminalViewEvent::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = ev
            {
                if let Some((text, submit)) = terminal_key_to_input(key, *modifiers) {
                    this.send_terminal_input(text, submit, cx);
                }
            }
        });

        let terminal_input = cx.new(|_| {
            let weak = weak_self.clone();
            TextInput::new()
                .accessible_name("Terminal command input")
                .placeholder("Type input to send to the active session (Enter to submit)…")
                .on_submit(move |text, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        this.send_terminal_input(text.to_string(), true, cx);
                    });
                    true
                })
        });

        let settings_url_input = cx.new(|_| {
            let weak = weak_self.clone();
            TextInput::new()
                .accessible_name("Vogt Front-Door URL")
                .value(config.base_url.clone())
                .placeholder("http://127.0.0.1:8910")
                .on_change(move |_, cx| {
                    let _ = weak.update(cx, |_, cx| cx.notify());
                })
        });

        let settings_token_input = cx.new(|_| {
            TextInput::new()
                .accessible_name("Bearer Token")
                .masked(true)
                .value(config.token.clone())
                .placeholder("Paste Vogt bearer token…")
        });

        let api: Option<Arc<dyn VogtApi>> = if let Some(custom) = api_override {
            Some(custom)
        } else if config.demo_mode {
            Some(Arc::new(MockVogtClient::demo()))
        } else if config.is_configured() {
            HttpVogtClient::from_config(&config)
                .ok()
                .map(|c| Arc::new(c) as Arc<dyn VogtApi>)
        } else {
            None
        };

        let initial_section = if api.is_some() {
            NavSection::Sessions
        } else {
            NavSection::Settings
        };

        let is_dark = !matches!(config.theme, ThemePreference::Light);
        let theme_sub = cx.observe_global::<Theme>(|_, cx| cx.notify());

        let mut app = Self {
            config,
            api,
            connection_state: ConnectionBadgeState::Disconnected,
            connection_label: "Not connected".into(),
            identity_summary: None,
            active_section: initial_section,
            nav,
            banner: None,
            sessions: LoadState::Idle,
            selected_session_id: None,
            session_filter: SessionFilter::All,
            session_search,
            session_reason_input,
            work_list: LoadState::Idle,
            selected_work_ref: None,
            work_detail: LoadState::Idle,
            work_filter: WorkStateFilter::All,
            work_search,
            work_comment_input,
            work_reason_input,
            inbox: LoadState::Idle,
            decisions: LoadState::Idle,
            inbox_tab: InboxTab::Inbox,
            selected_inbox_key: None,
            selected_decision_id: None,
            selected_decision_option: None,
            decision_note_input,
            inbox_reason_input,
            terminal_session_id: None,
            terminal_screen: LoadState::Idle,
            terminal_grid,
            terminal_view,
            terminal_input,
            operational_status: LoadState::Idle,
            core_status: LoadState::Idle,
            coverage: LoadState::Idle,
            place_metrics: LoadState::Idle,
            settings_url_input,
            settings_token_input,
            settings_test_result: None,
            is_dark,
            refresh_epoch: 0,
            _subscriptions: vec![terminal_sub, theme_sub],
        };

        app.nav.update(cx, |nav, cx| {
            nav.set_selected(initial_section.id().into(), cx);
        });

        if app.api.is_some() {
            app.refresh_all(cx);
        }

        app
    }

    /// Return the currently selected navigation section.
    pub fn active_section(&self) -> NavSection {
        self.active_section
    }

    /// Switch the active workspace section.
    pub fn navigate(&mut self, section: NavSection, cx: &mut Context<Self>) {
        self.active_section = section;
        self.nav.update(cx, |nav, cx| {
            nav.set_selected(section.id().into(), cx);
        });
        if section == NavSection::Work {
            if let Some(work_ref) = self.selected_work_ref.clone() {
                if !matches!(&self.work_detail, LoadState::Loaded(d) if d.item.r#ref == work_ref) {
                    self.select_work_item(work_ref, cx);
                }
            }
        }
        if section == NavSection::Terminal
            && self.terminal_session_id.is_some()
            && matches!(self.terminal_screen, LoadState::Idle)
        {
            self.refresh_terminal_screen(cx);
        }
        cx.notify();
    }

    /// Switch dark or light Fluent 2 theme live.
    pub fn set_dark_theme(&mut self, dark: bool, cx: &mut Context<Self>) {
        self.is_dark = dark;
        if dark {
            Theme::apply_dark(cx);
        } else {
            Theme::apply_light(cx);
        }
        cx.notify();
    }

    /// Trigger a full background refresh across sessions, work items, inbox, decisions, and status.
    pub fn refresh_all(&mut self, cx: &mut Context<Self>) {
        let Some(api) = self.api.clone() else {
            self.connection_state = ConnectionBadgeState::Disconnected;
            self.connection_label = "Not connected".into();
            self.sessions = LoadState::Error(VogtError::NotConfigured);
            self.work_list = LoadState::Error(VogtError::NotConfigured);
            self.inbox = LoadState::Error(VogtError::NotConfigured);
            self.decisions = LoadState::Error(VogtError::NotConfigured);
            self.operational_status = LoadState::Error(VogtError::NotConfigured);
            cx.notify();
            return;
        };

        self.refresh_epoch = self.refresh_epoch.wrapping_add(1);
        let epoch = self.refresh_epoch;
        self.connection_state = ConnectionBadgeState::Pairing;
        self.connection_label = "Syncing…".into();

        if matches!(self.sessions, LoadState::Idle) {
            self.sessions = LoadState::Loading;
        }
        if matches!(self.work_list, LoadState::Idle) {
            self.work_list = LoadState::Loading;
        }
        if matches!(self.inbox, LoadState::Idle) {
            self.inbox = LoadState::Loading;
        }
        if matches!(self.decisions, LoadState::Idle) {
            self.decisions = LoadState::Loading;
        }
        if matches!(self.operational_status, LoadState::Idle) {
            self.operational_status = LoadState::Loading;
        }
        cx.notify();

        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let snapshot = cx
                    .background_executor()
                    .spawn(async move {
                        DashboardSnapshot {
                            auth: api.auth_check(),
                            sessions: api.sweep_sessions(),
                            work: api.list_work(),
                            inbox: api.list_inbox(),
                            decisions: api.list_decisions(),
                            operational: api.operational_status(),
                            core: api.core_status(),
                            coverage: api.coverage(),
                            metrics: api.place_metrics(),
                        }
                    })
                    .await;

                let _ = this.update(&mut cx, |this, cx| {
                    if this.refresh_epoch != epoch {
                        return;
                    }
                    this.apply_snapshot(snapshot, cx);
                });
            }
        })
        .detach();
    }

    fn apply_snapshot(&mut self, snap: DashboardSnapshot, cx: &mut Context<Self>) {
        match snap.auth {
            Ok(auth) => {
                self.connection_state = ConnectionBadgeState::Paired;
                self.connection_label = if self.config.demo_mode {
                    "Demo workspace".into()
                } else {
                    format!("Connected · {}", auth.identity.name).into()
                };
                self.identity_summary = Some(format!(
                    "{} ({})",
                    auth.identity.name,
                    if auth.identity.scopes.is_empty() {
                        "break-glass".to_string()
                    } else {
                        auth.identity.scopes.join(", ")
                    }
                ));
            }
            Err(err) => {
                self.connection_state = ConnectionBadgeState::Error;
                self.connection_label = match &err {
                    VogtError::Unauthorized(_) => "Unauthorized".into(),
                    VogtError::Busy { .. } => "Front door busy".into(),
                    _ => "Connection error".into(),
                };
                self.identity_summary = None;
            }
        }

        self.sessions = match snap.sessions {
            Ok(sweep) => {
                if self.selected_session_id.is_none() {
                    self.selected_session_id =
                        sweep.rows.first().map(|r| r.session.core_id().to_string());
                }
                if self.terminal_session_id.is_none() {
                    self.terminal_session_id = sweep
                        .rows
                        .first()
                        .map(|r| r.session.engine_id().to_string());
                }
                LoadState::Loaded(sweep)
            }
            Err(err) => LoadState::Error(err),
        };

        self.work_list = match snap.work {
            Ok(list) => {
                if self.selected_work_ref.is_none() {
                    self.selected_work_ref = list.items.first().map(|w| w.r#ref.clone());
                }
                LoadState::Loaded(list)
            }
            Err(err) => LoadState::Error(err),
        };

        self.inbox = match snap.inbox {
            Ok(inbox) => {
                if self.selected_inbox_key.is_none() {
                    self.selected_inbox_key = inbox.entries.first().map(|e| e.entry_key.clone());
                }
                LoadState::Loaded(inbox)
            }
            Err(err) => LoadState::Error(err),
        };

        self.decisions = match snap.decisions {
            Ok(list) => {
                if self.selected_decision_id.is_none() {
                    self.selected_decision_id = list.decisions.first().map(|d| d.id.clone());
                }
                LoadState::Loaded(list)
            }
            Err(err) => LoadState::Error(err),
        };

        self.operational_status = match snap.operational {
            Ok(op) => LoadState::Loaded(op),
            Err(err) => LoadState::Error(err),
        };

        self.core_status = match snap.core {
            Ok(core) => LoadState::Loaded(core),
            Err(err) => LoadState::Error(err),
        };

        self.coverage = match snap.coverage {
            Ok(cov) => LoadState::Loaded(cov),
            Err(err) => LoadState::Error(err),
        };

        self.place_metrics = match snap.metrics {
            Ok(m) => LoadState::Loaded(m),
            Err(err) => LoadState::Error(err),
        };

        if let Some(work_ref) = self.selected_work_ref.clone() {
            if self.active_section == NavSection::Work
                || matches!(self.work_detail, LoadState::Idle)
            {
                self.fetch_work_detail(work_ref, cx);
            }
        }

        if self.terminal_session_id.is_some()
            && (self.active_section == NavSection::Terminal
                || matches!(self.terminal_screen, LoadState::Idle))
        {
            self.refresh_terminal_screen(cx);
        }

        cx.notify();
    }

    pub(crate) fn select_work_item(&mut self, work_ref: String, cx: &mut Context<Self>) {
        self.selected_work_ref = Some(work_ref.clone());
        self.fetch_work_detail(work_ref, cx);
        cx.notify();
    }

    fn fetch_work_detail(&mut self, work_ref: String, cx: &mut Context<Self>) {
        let Some(api) = self.api.clone() else {
            return;
        };
        self.work_detail = LoadState::Loading;
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let target = work_ref.clone();
                let res = cx
                    .background_executor()
                    .spawn(async move { api.get_work(&target) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| {
                    if this.selected_work_ref.as_deref() != Some(work_ref.as_str()) {
                        return;
                    }
                    this.work_detail = match res {
                        Ok(detail) => LoadState::Loaded(detail),
                        Err(err) => LoadState::Error(err),
                    };
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn open_session_in_terminal(
        &mut self,
        engine_session_id: String,
        cx: &mut Context<Self>,
    ) {
        self.terminal_session_id = Some(engine_session_id);
        self.active_section = NavSection::Terminal;
        self.nav.update(cx, |nav, cx| {
            nav.set_selected(NavSection::Terminal.id().into(), cx);
        });
        self.refresh_terminal_screen(cx);
        cx.notify();
    }

    pub(crate) fn refresh_terminal_screen(&mut self, cx: &mut Context<Self>) {
        let (Some(api), Some(session_id)) = (self.api.clone(), self.terminal_session_id.clone())
        else {
            return;
        };
        if matches!(self.terminal_screen, LoadState::Idle) {
            self.terminal_screen = LoadState::Loading;
            cx.notify();
        }
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let target = session_id.clone();
                let res = cx
                    .background_executor()
                    .spawn(async move { api.session_screen(&target, 200) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| {
                    if this.terminal_session_id.as_deref() != Some(session_id.as_str()) {
                        return;
                    }
                    match res {
                        Ok(screen) => {
                            this.terminal_grid.update(cx, |grid, cx| {
                                sync_screen_to_grid(&screen, grid);
                                cx.notify();
                            });
                            this.terminal_screen = LoadState::Loaded(screen);
                        }
                        Err(err) => {
                            this.terminal_screen = LoadState::Error(err);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn submit_terminal_composer(&mut self, submit: bool, cx: &mut Context<Self>) {
        let text = self.terminal_input.read(cx).text().to_string();
        if text.is_empty() && !submit {
            return;
        }
        self.terminal_input
            .update(cx, |input, cx| input.set_value("", cx));
        self.send_terminal_input(text, submit, cx);
    }

    pub(crate) fn send_terminal_input(
        &mut self,
        text: String,
        submit: bool,
        cx: &mut Context<Self>,
    ) {
        let (Some(api), Some(session_id)) = (self.api.clone(), self.terminal_session_id.clone())
        else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(async move { api.session_input(&session_id, &text, submit) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => this.refresh_terminal_screen(cx),
                    Err(err) => {
                        this.set_banner(
                            MessageIntent::Error,
                            "Terminal input failed",
                            err.to_string(),
                            cx,
                        );
                    }
                });
            }
        })
        .detach();
    }

    fn require_reason(
        &mut self,
        input: &Entity<TextInput>,
        cx: &mut Context<Self>,
    ) -> Option<String> {
        let raw = input.read(cx).text().to_string();
        match validate_reason(&raw) {
            Ok(reason) => Some(reason),
            Err(err) => {
                self.set_banner(
                    MessageIntent::Warning,
                    "Reason required",
                    err.to_string(),
                    cx,
                );
                None
            }
        }
    }

    pub(crate) fn answer_session_option(
        &mut self,
        session_id: String,
        option: usize,
        question: String,
        cx: &mut Context<Self>,
    ) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.session_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(
                        async move { api.answer_session(&session_id, option, &question, &reason) },
                    )
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.session_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Permission answered",
                            format!("Sent option {option} to session."),
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => {
                        this.set_banner(MessageIntent::Error, "Answer failed", err.to_string(), cx)
                    }
                });
            }
        })
        .detach();
    }

    pub(crate) fn hibernate_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.session_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(async move { api.hibernate_session(&session_id, &reason) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.session_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Session hibernated",
                            "Session checkpoint saved.",
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => this.set_banner(
                        MessageIntent::Error,
                        "Hibernate failed",
                        err.to_string(),
                        cx,
                    ),
                });
            }
        })
        .detach();
    }

    pub(crate) fn wake_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.session_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(async move { api.wake_session(&session_id, &reason) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.session_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Session woken",
                            "Session resumed.",
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => {
                        this.set_banner(MessageIntent::Error, "Wake failed", err.to_string(), cx)
                    }
                });
            }
        })
        .detach();
    }

    pub(crate) fn stop_session(&mut self, session_id: String, cx: &mut Context<Self>) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.session_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(async move { api.stop_session(&session_id, &reason) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.session_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Session stopped",
                            "Stop request applied.",
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => {
                        this.set_banner(MessageIntent::Error, "Stop failed", err.to_string(), cx)
                    }
                });
            }
        })
        .detach();
    }

    pub(crate) fn transition_work_item(
        &mut self,
        work_ref: String,
        to_state: String,
        cx: &mut Context<Self>,
    ) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.work_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let r_copy = work_ref.clone();
                let s_copy = to_state.clone();
                let res = cx
                    .background_executor()
                    .spawn(async move { api.transition_work(&r_copy, &s_copy, &reason) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(detail) => {
                        this.work_detail = LoadState::Loaded(detail);
                        this.work_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Work item transitioned",
                            format!("{work_ref} moved to {to_state}."),
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => this.set_banner(
                        MessageIntent::Error,
                        "Transition failed",
                        err.to_string(),
                        cx,
                    ),
                });
            }
        })
        .detach();
    }

    pub(crate) fn post_work_comment(&mut self, work_ref: String, cx: &mut Context<Self>) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let body = self.work_comment_input.read(cx).text().trim().to_string();
        if body.is_empty() {
            self.set_banner(
                MessageIntent::Warning,
                "Comment required",
                "Enter comment text before posting.",
                cx,
            );
            return;
        }
        let Some(reason) = self.require_reason(&self.work_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let r_copy = work_ref.clone();
                let res = cx
                    .background_executor()
                    .spawn(async move { api.comment_work(&r_copy, &body, &reason) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.work_comment_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.work_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Comment posted",
                            format!("Added comment on {work_ref}."),
                            cx,
                        );
                        this.fetch_work_detail(work_ref, cx);
                    }
                    Err(err) => {
                        this.set_banner(MessageIntent::Error, "Comment failed", err.to_string(), cx)
                    }
                });
            }
        })
        .detach();
    }

    pub(crate) fn archive_inbox_entry(&mut self, entry_key: String, cx: &mut Context<Self>) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.inbox_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(async move { api.archive_inbox(&entry_key, &reason) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.inbox_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Inbox entry archived",
                            "Entry archived.",
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => {
                        this.set_banner(MessageIntent::Error, "Archive failed", err.to_string(), cx)
                    }
                });
            }
        })
        .detach();
    }

    pub(crate) fn restore_inbox_entry(&mut self, entry_key: String, cx: &mut Context<Self>) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.inbox_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(async move { api.restore_inbox(&entry_key, &reason) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.inbox_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Inbox entry restored",
                            "Entry restored to active inbox.",
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => {
                        this.set_banner(MessageIntent::Error, "Restore failed", err.to_string(), cx)
                    }
                });
            }
        })
        .detach();
    }

    pub(crate) fn resolve_drift(
        &mut self,
        drift_id: String,
        resolution: String,
        cx: &mut Context<Self>,
    ) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.inbox_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res_copy = resolution.clone();
                let res = cx
                    .background_executor()
                    .spawn(async move { api.resolve_drift(&drift_id, &res_copy, &reason) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.inbox_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Drift resolved",
                            format!("Drift proposal {resolution}."),
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => this.set_banner(
                        MessageIntent::Error,
                        "Drift resolution failed",
                        err.to_string(),
                        cx,
                    ),
                });
            }
        })
        .detach();
    }

    pub(crate) fn decide_grant(
        &mut self,
        grant_id: String,
        decision: String,
        cx: &mut Context<Self>,
    ) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.inbox_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let dec_copy = decision.clone();
                let res = cx
                    .background_executor()
                    .spawn(async move { api.decide_grant(&grant_id, &dec_copy, &reason) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.inbox_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Grant decided",
                            format!("Session grant {decision}d."),
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => this.set_banner(
                        MessageIntent::Error,
                        "Grant decision failed",
                        err.to_string(),
                        cx,
                    ),
                });
            }
        })
        .detach();
    }

    pub(crate) fn answer_decision(
        &mut self,
        decision_id: String,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.inbox_reason_input.clone(), cx) else {
            return;
        };
        let note = self.decision_note_input.read(cx).text().to_string();
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let lbl_copy = label.clone();
                let res = cx
                    .background_executor()
                    .spawn(
                        async move { api.answer_decision(&decision_id, &lbl_copy, &note, &reason) },
                    )
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.decision_note_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.inbox_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Decision answered",
                            format!("Recorded answer \"{label}\"."),
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => this.set_banner(
                        MessageIntent::Error,
                        "Decision answer failed",
                        err.to_string(),
                        cx,
                    ),
                });
            }
        })
        .detach();
    }

    pub(crate) fn withdraw_decision(&mut self, decision_id: String, cx: &mut Context<Self>) {
        let Some(api) = self.api.clone() else {
            return;
        };
        let Some(reason) = self.require_reason(&self.inbox_reason_input.clone(), cx) else {
            return;
        };
        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(async move { api.withdraw_decision(&decision_id, &reason) })
                    .await;
                let _ = this.update(&mut cx, |this, cx| match res {
                    Ok(()) => {
                        this.inbox_reason_input
                            .update(cx, |i, cx| i.set_value("", cx));
                        this.set_banner(
                            MessageIntent::Success,
                            "Decision withdrawn",
                            "Decision marked withdrawn.",
                            cx,
                        );
                        this.refresh_all(cx);
                    }
                    Err(err) => this.set_banner(
                        MessageIntent::Error,
                        "Withdraw failed",
                        err.to_string(),
                        cx,
                    ),
                });
            }
        })
        .detach();
    }

    fn candidate_config(&self, cx: &App) -> Result<ConnectionConfig, String> {
        let raw_url = self.settings_url_input.read(cx).text().to_string();
        let base_url = sanitize_base_url(&raw_url).ok_or_else(|| {
            "Enter a valid bare http:// or https:// origin (no path, query, or embedded credentials)."
                .to_string()
        })?;
        let token = self.settings_token_input.read(cx).text().trim().to_string();
        if token.is_empty() {
            return Err("Bearer token is required.".to_string());
        }
        Ok(ConnectionConfig {
            base_url,
            token,
            demo_mode: false,
            theme: if self.is_dark {
                ThemePreference::Dark
            } else {
                ThemePreference::Light
            },
        })
    }

    pub(crate) fn test_candidate_connection(&mut self, cx: &mut Context<Self>) {
        let cfg = match self.candidate_config(cx) {
            Ok(c) => c,
            Err(msg) => {
                self.settings_test_result = Some((MessageIntent::Error, msg.into()));
                cx.notify();
                return;
            }
        };
        let client = match HttpVogtClient::from_config(&cfg) {
            Ok(c) => c,
            Err(err) => {
                self.settings_test_result = Some((MessageIntent::Error, err.to_string().into()));
                cx.notify();
                return;
            }
        };
        self.settings_test_result = Some((MessageIntent::Info, "Checking credentials…".into()));
        cx.notify();

        cx.spawn(move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut cx = cx.clone();
            async move {
                let res = cx
                    .background_executor()
                    .spawn(async move { client.auth_check() })
                    .await;
                let _ = this.update(&mut cx, |this, cx| {
                    this.settings_test_result = Some(match res {
                        Ok(check) => (
                            MessageIntent::Success,
                            format!(
                                "Authenticated as {} (Vogt {}).",
                                check.identity.name, check.product_version
                            )
                            .into(),
                        ),
                        Err(err) => (MessageIntent::Error, err.to_string().into()),
                    });
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(crate) fn apply_candidate_connection(&mut self, cx: &mut Context<Self>) {
        let cfg = match self.candidate_config(cx) {
            Ok(c) => c,
            Err(msg) => {
                self.settings_test_result = Some((MessageIntent::Error, msg.into()));
                cx.notify();
                return;
            }
        };
        match HttpVogtClient::from_config(&cfg) {
            Ok(client) => {
                self.config = cfg;
                self.api = Some(Arc::new(client));
                self.settings_test_result = None;
                self.navigate(NavSection::Sessions, cx);
                self.refresh_all(cx);
            }
            Err(err) => {
                self.settings_test_result = Some((MessageIntent::Error, err.to_string().into()));
                cx.notify();
            }
        }
    }

    /// Enable in-memory demo workspace mode and navigate to Sessions.
    pub fn enable_demo_mode(&mut self, cx: &mut Context<Self>) {
        self.config.demo_mode = true;
        self.api = Some(Arc::new(MockVogtClient::demo()));
        self.settings_test_result = Some((
            MessageIntent::Success,
            "Demo workspace loaded (in-memory mock backend).".into(),
        ));
        self.selected_session_id = None;
        self.selected_work_ref = None;
        self.selected_inbox_key = None;
        self.selected_decision_id = None;
        self.terminal_session_id = None;
        self.navigate(NavSection::Sessions, cx);
        self.refresh_all(cx);
    }

    pub(crate) fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.refresh_epoch = self.refresh_epoch.wrapping_add(1);
        self.config.demo_mode = false;
        self.api = None;
        self.connection_state = ConnectionBadgeState::Disconnected;
        self.connection_label = "Disconnected".into();
        self.identity_summary = None;
        self.sessions = LoadState::Idle;
        self.work_list = LoadState::Idle;
        self.work_detail = LoadState::Idle;
        self.inbox = LoadState::Idle;
        self.decisions = LoadState::Idle;
        self.terminal_session_id = None;
        self.terminal_screen = LoadState::Idle;
        self.operational_status = LoadState::Idle;
        self.core_status = LoadState::Idle;
        self.coverage = LoadState::Idle;
        self.place_metrics = LoadState::Idle;
        self.settings_test_result = Some((MessageIntent::Info, "Disconnected.".into()));
        cx.notify();
    }

    /// Read the currently projected monospace terminal screen text.
    pub fn terminal_screen_text(&self, cx: &App) -> String {
        self.terminal_grid.read(cx).screen_text()
    }

    /// Select an Inbox sub-tab (used by keyboard shortcuts and integration tests).
    pub fn set_inbox_tab_for_test(&mut self, tab: InboxTab, cx: &mut Context<Self>) {
        self.inbox_tab = tab;
        cx.notify();
    }

    /// Open a specific engine session id in the Live Terminal view.
    pub fn open_session_in_terminal_for_test(
        &mut self,
        engine_session_id: String,
        cx: &mut Context<Self>,
    ) {
        self.open_session_in_terminal(engine_session_id, cx);
    }

    /// Submit a line of text to the active terminal session.
    pub fn send_terminal_command_for_test(&mut self, text: String, cx: &mut Context<Self>) {
        self.send_terminal_input(text, true, cx);
    }

    /// Populate the audited work reason input.
    pub fn set_work_reason_for_test(&mut self, reason: &str, cx: &mut Context<Self>) {
        let owned = reason.to_string();
        self.work_reason_input
            .update(cx, |input, cx| input.set_value(owned, cx));
    }

    /// Trigger a work item transition using the current audited reason input.
    pub fn transition_work_for_test(
        &mut self,
        work_ref: String,
        to_state: String,
        cx: &mut Context<Self>,
    ) {
        self.transition_work_item(work_ref, to_state, cx);
    }

    fn set_banner(
        &mut self,
        intent: MessageIntent,
        title: impl Into<SharedString>,
        message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        self.banner = Some((intent, title.into(), message.into()));
        cx.notify();
    }
}

impl Render for VogtApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let spacing = theme.spacing;
        let typography = theme.typography;

        let attention_count = self
            .sessions
            .as_loaded()
            .map(|s| {
                s.rows
                    .iter()
                    .filter(|r| needs_attention(&r.attention))
                    .count() as u32
            })
            .unwrap_or(0);

        let inbox_attention = self
            .inbox
            .as_loaded()
            .map(|i| count_active_inbox(&i.entries) as u32)
            .unwrap_or(0)
            + self
                .decisions
                .as_loaded()
                .map(|d| count_pending_decisions(&d.decisions) as u32)
                .unwrap_or(0);

        let top_bar = div()
            .id("vogt-top-bar")
            .h(px(48.0))
            .px(px(spacing.lg))
            .bg(colors.panel_bg)
            .border_b_1()
            .border_color(colors.panel_border)
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_ramp(&typography.subtitle)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.on_neutral)
                            .child("Vogt"),
                    )
                    .child(
                        ConnectionBadge::new("vogt-connection-badge", self.connection_state)
                            .label(self.connection_label.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .when(attention_count > 0, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_ramp(&typography.caption)
                                        .text_color(colors.on_subtle)
                                        .child("Attention"),
                                )
                                .child(CounterBadge::new(attention_count)),
                        )
                    })
                    .when(inbox_attention > 0, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .child(
                                    div()
                                        .text_ramp(&typography.caption)
                                        .text_color(colors.on_subtle)
                                        .child("Inbox"),
                                )
                                .child(CounterBadge::new(inbox_attention)),
                        )
                    })
                    .child(
                        Button::new("topbar-theme-toggle")
                            .label(if self.is_dark { "Light" } else { "Dark" })
                            .icon(if self.is_dark {
                                "icons/light_theme.svg"
                            } else {
                                "icons/dark_theme.svg"
                            })
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                let next = !this.is_dark;
                                this.set_dark_theme(next, cx);
                            })),
                    )
                    .child(
                        Button::new("topbar-sync-btn")
                            .label("Sync")
                            .icon("icons/sync.svg")
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.refresh_all(cx);
                            })),
                    ),
            );

        let active_view = match self.active_section {
            NavSection::Sessions => self.render_sessions_view(cx),
            NavSection::Work => self.render_work_view(cx),
            NavSection::Inbox => self.render_inbox_view(cx),
            NavSection::Terminal => self.render_terminal_view(cx),
            NavSection::Status => self.render_status_view(cx),
            NavSection::Settings => self.render_settings_view(cx),
        };

        let mut main_pane = div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(colors.surface);

        if let Some((intent, title, message)) = self.banner.clone() {
            main_pane = main_pane.child(
                div().px(px(spacing.xl)).pt(px(spacing.sm)).child(
                    MessageBar::new(message)
                        .id("vogt-global-banner")
                        .intent(intent)
                        .title(title)
                        .on_dismiss(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.banner = None;
                            cx.notify();
                        })),
                ),
            );
        }

        main_pane = main_pane.child(div().flex_1().min_h_0().child(active_view));

        div()
            .id("vogt-desktop-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.surface)
            .child(top_bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .w(px(228.0))
                            .h_full()
                            .bg(colors.panel_bg)
                            .border_r_1()
                            .border_color(colors.panel_border)
                            .py(px(spacing.sm))
                            .child(self.nav.clone()),
                    )
                    .child(main_pane),
            )
    }
}
