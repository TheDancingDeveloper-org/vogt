//! Sessions & Oversight view: attention summary, filterable session rail, screen tail,
//! approval responses, and audited lifecycle controls.

use fluent_core::gpui::{
    div, prelude::*, px, AnyElement, ClickEvent, Context, FontWeight, SharedString,
};
use fluent_core::{TextRampExt as _, ThemeProvider as _};
use fluent_layout::{SelectableList, SelectableListItem, SelectableListState};
use fluent_primitives::{Button, ButtonAppearance, ButtonSize, Card, Divider, Label, LabelSize};

use crate::models::{format_bytes, SessionSweepRow};
use crate::state::{filter_sessions, LoadState, NavSection, SessionFilter};
use crate::ui::helpers::{
    attention_tone, empty_panel, error_panel, loading_panel, meta_item, metric_card,
    section_header_bar, status_pill, Tone,
};
use crate::ui::VogtApp;

impl VogtApp {
    pub(crate) fn render_sessions_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let spacing = theme.spacing;

        let mut root = div()
            .id("view-sessions")
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.surface)
            .child(
                div()
                    .px(px(spacing.xl))
                    .py(px(spacing.md))
                    .border_b_1()
                    .border_color(colors.stroke_neutral_subtle)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(section_header_bar(
                        "Sessions & Oversight",
                        "Live and hibernated sessions ordered by attention priority",
                        &colors,
                        cx,
                    ))
                    .child(
                        Button::new("sessions-refresh")
                            .label("Refresh")
                            .icon("icons/refresh.svg")
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.refresh_all(cx);
                            })),
                    ),
            );

        match &self.sessions {
            LoadState::Idle => {
                root = root.child(empty_panel(
                    "Connect to a Vogt server",
                    "Configure your Vogt URL and bearer token in Connection & Settings, or launch Demo Mode.",
                    &colors,
                ));
            }
            LoadState::Loading => {
                root = root.child(loading_panel("Loading session sweep…", &colors));
            }
            LoadState::Error(err) => {
                let err = err.clone();
                root = root.child(error_panel(
                    "sessions-error",
                    &err,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_all(cx)),
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.navigate(NavSection::Settings, cx);
                    }),
                ));
            }
            LoadState::Loaded(sweep) => {
                let approval_count = *sweep.counts.get("approval").unwrap_or(&0);
                let blocked_count = *sweep.counts.get("blocked").unwrap_or(&0);
                let running_count = *sweep.counts.get("running").unwrap_or(&0);
                let hibernated_count = *sweep.counts.get("hibernated").unwrap_or(&0);

                // KPI summary row
                root = root.child(
                    div()
                        .px(px(spacing.xl))
                        .pt(px(spacing.md))
                        .pb(px(spacing.sm))
                        .flex()
                        .flex_row()
                        .gap(px(spacing.md))
                        .child(metric_card(
                            "Approvals",
                            approval_count.to_string(),
                            Some("Awaiting permission".into()),
                            if approval_count > 0 {
                                Tone::Error
                            } else {
                                Tone::Neutral
                            },
                            &colors,
                        ))
                        .child(metric_card(
                            "Blocked",
                            blocked_count.to_string(),
                            Some("Waiting on operator".into()),
                            if blocked_count > 0 {
                                Tone::Warning
                            } else {
                                Tone::Neutral
                            },
                            &colors,
                        ))
                        .child(metric_card(
                            "Running",
                            running_count.to_string(),
                            Some("Active processes".into()),
                            Tone::Success,
                            &colors,
                        ))
                        .child(metric_card(
                            "Hibernated",
                            hibernated_count.to_string(),
                            Some("Resumable checkpoints".into()),
                            Tone::Info,
                            &colors,
                        )),
                );

                // Filter & search bar
                let mut filter_row = div()
                    .px(px(spacing.xl))
                    .py(px(spacing.sm))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(spacing.md));

                let mut pills = div().flex().flex_row().items_center().gap(px(6.0));
                for preset in SessionFilter::ALL {
                    let active = self.session_filter == preset;
                    pills = pills.child(
                        Button::new(preset.id())
                            .label(preset.label())
                            .size(ButtonSize::Small)
                            .appearance(if active {
                                ButtonAppearance::Primary
                            } else {
                                ButtonAppearance::Secondary
                            })
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.session_filter = preset;
                                cx.notify();
                            })),
                    );
                }

                filter_row = filter_row
                    .child(pills)
                    .child(div().w(px(260.0)).child(self.session_search.clone()));

                root = root.child(filter_row);

                let query = self.session_search.read(cx).text().to_string();
                let filtered = filter_sessions(&sweep.rows, self.session_filter, &query);

                let selected_id = self
                    .selected_session_id
                    .as_deref()
                    .filter(|id| filtered.iter().any(|r| r.session.core_id() == *id))
                    .or_else(|| filtered.first().map(|r| r.session.core_id()))
                    .map(str::to_string);

                let items: Vec<SelectableListItem> = filtered
                    .iter()
                    .map(|row| {
                        let s = &row.session;
                        let mut item =
                            SelectableListItem::new(s.core_id().to_string(), s.display_name())
                                .badge(row.attention.clone())
                                .emphasized(matches!(
                                    row.attention.as_str(),
                                    "approval" | "blocked"
                                ));
                        if let Some(wi) = &s.work_item {
                            let title = s.work_item_title.as_deref().unwrap_or("");
                            let sub = if title.is_empty() {
                                wi.clone()
                            } else {
                                format!("{wi} · {title}")
                            };
                            item = item.subtitle(sub);
                        } else if !row.attention_reason.is_empty() {
                            item = item.subtitle(row.attention_reason.clone());
                        }
                        if let Some(role) = &s.role {
                            item = item.meta(role.clone());
                        }
                        item
                    })
                    .collect();

                let list_state = if items.is_empty() {
                    SelectableListState::Empty("No sessions match the current filter.".into())
                } else {
                    SelectableListState::Ready
                };

                let weak = cx.entity().downgrade();
                let list = SelectableList::new("sessions-selectable-list")
                    .items(items)
                    .state(list_state)
                    .when_some(selected_id.clone(), |l, id| l.selected(id))
                    .on_select(move |id: SharedString, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.selected_session_id = Some(id.to_string());
                            cx.notify();
                        });
                    });

                let detail_row = selected_id
                    .as_deref()
                    .and_then(|id| filtered.iter().find(|r| r.session.core_id() == id).copied());

                let detail_pane = match detail_row {
                    Some(row) => self.render_session_detail(row, cx),
                    None => empty_panel(
                        "Select a session",
                        "Pick a session from the list to inspect its screen tail, approvals, and lifecycle controls.",
                        &colors,
                    ),
                };

                root = root.child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .px(px(spacing.xl))
                        .pb(px(spacing.lg))
                        .flex()
                        .flex_row()
                        .gap(px(spacing.lg))
                        .child(
                            div()
                                .w(px(360.0))
                                .h_full()
                                .rounded(px(8.0))
                                .border_1()
                                .border_color(colors.stroke_neutral_subtle)
                                .bg(colors.panel_bg)
                                .overflow_hidden()
                                .child(list),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .h_full()
                                .flex()
                                .flex_col()
                                .child(detail_pane),
                        ),
                );
            }
        }

        root.into_any_element()
    }

    fn render_session_detail(&self, row: &SessionSweepRow, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let typography = theme.typography;
        let s = &row.session;
        let core_id = s.core_id().to_string();
        let engine_id = s.engine_id().to_string();
        let is_hibernated =
            s.activity.as_deref() == Some("hibernated") || row.attention == "hibernated";
        let is_alive = s.alive.unwrap_or(false);

        let mut header_badges = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .child(status_pill(
                "detail-attention-pill",
                row.attention.clone(),
                attention_tone(&row.attention),
            ));

        if let Some(role) = &s.role {
            header_badges = header_badges.child(status_pill(
                "detail-role-pill",
                role.clone(),
                if role == "oversight" {
                    Tone::Accent
                } else {
                    Tone::Neutral
                },
            ));
        }
        if let Some(wi) = &s.work_item {
            header_badges =
                header_badges.child(status_pill("detail-wi-pill", wi.clone(), Tone::Info));
        }

        let mut card = Card::new()
            .padding(16.0)
            .gap(12.0)
            .flex_1()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_start()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(Label::new(s.display_name()).size(LabelSize::Subtitle))
                            .child(header_badges),
                    )
                    .child(
                        Button::new("open-in-terminal")
                            .label("Open in Terminal")
                            .icon("icons/play.svg")
                            .appearance(ButtonAppearance::Primary)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.open_session_in_terminal(engine_id.clone(), cx);
                            })),
                    ),
            )
            .child(Divider::horizontal());

        // Metadata row
        let mut meta_row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(20.0))
            .child(meta_item(
                "Project",
                s.project.as_deref().unwrap_or("—").to_string(),
                &colors,
            ))
            .child(meta_item(
                "Template",
                s.template.as_deref().unwrap_or("shell").to_string(),
                &colors,
            ))
            .child(meta_item(
                "Activity",
                s.activity.as_deref().unwrap_or("unknown").to_string(),
                &colors,
            ));

        if let Some(res) = &s.resources {
            let mem = res
                .memory_current
                .map(format_bytes)
                .unwrap_or_else(|| format_bytes(res.rss_bytes));
            meta_row = meta_row.child(meta_item(
                "Resources",
                format!("{mem} · {:.1}% CPU", res.cpu_pct),
                &colors,
            ));
        }

        card = card.child(meta_row);

        // Approval prompt card when awaiting-approval
        if let Some(approval) = &s.approval {
            let mut opt_row = div().flex().flex_row().flex_wrap().gap(px(8.0));
            for opt in &approval.options {
                let sid = core_id.clone();
                let question = approval.question.clone();
                let opt_num = opt.number;
                opt_row = opt_row.child(
                    Button::new(SharedString::from(format!("approval-opt-{opt_num}")))
                        .label(format!("{opt_num}. {}", opt.label))
                        .appearance(if opt.selected {
                            ButtonAppearance::Primary
                        } else {
                            ButtonAppearance::Secondary
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.answer_session_option(sid.clone(), opt_num, question.clone(), cx);
                        })),
                );
            }

            card = card.child(
                div()
                    .p(px(12.0))
                    .rounded(px(6.0))
                    .bg(colors.status_error_bg)
                    .border_1()
                    .border_color(colors.status_error_border)
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        Label::new(format!("Approval required: {}", approval.question))
                            .size(LabelSize::Body)
                            .color(colors.status_error),
                    )
                    .when(!approval.command_excerpt.is_empty(), |d| {
                        d.child(
                            div()
                                .p(px(8.0))
                                .rounded(px(4.0))
                                .bg(colors.surface)
                                .text_ramp(&typography.caption)
                                .text_color(colors.on_neutral)
                                .child(approval.command_excerpt.clone()),
                        )
                    })
                    .child(opt_row),
            );
        }

        // Blocked notice
        if let Some(blocked) = &s.blocked {
            card = card.child(
                div()
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(colors.status_warning_bg)
                    .border_1()
                    .border_color(colors.status_warning_border)
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        Label::new("Blocked report")
                            .size(LabelSize::Caption)
                            .color(colors.status_warning),
                    )
                    .child(Label::new(blocked.reason.clone()).size(LabelSize::Body)),
            );
        }

        // Screen tail preview
        let tail_text = if row.screen_tail.is_empty() {
            "(no recent screen lines)".to_string()
        } else {
            row.screen_tail.join("\n")
        };
        card = card.child(
            div()
                .flex_1()
                .min_h(px(120.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(Label::eyebrow("Recent screen output"))
                .child(
                    div()
                        .flex_1()
                        .p(px(10.0))
                        .rounded(px(6.0))
                        .bg(colors.surface_dim)
                        .border_1()
                        .border_color(colors.stroke_neutral_subtle)
                        .font_family("DejaVu Sans Mono")
                        .text_size(px(12.0))
                        .text_color(colors.on_neutral)
                        .child(tail_text),
                ),
        );

        // Audited lifecycle actions with explicit reason input
        let hib_id = core_id.clone();
        let wake_id = core_id.clone();
        let stop_id = core_id;

        card = card.child(Divider::horizontal()).child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .text_ramp(&typography.caption)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.on_subtle)
                        .child("Audited session action (reason required)"),
                )
                .child(self.session_reason_input.clone())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(8.0))
                        .when(is_hibernated, |d| {
                            d.child(
                                Button::new("session-wake-btn")
                                    .label("Wake")
                                    .appearance(ButtonAppearance::Primary)
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.wake_session(wake_id.clone(), cx);
                                    })),
                            )
                        })
                        .when(is_alive && !is_hibernated, |d| {
                            d.child(
                                Button::new("session-hibernate-btn")
                                    .label("Hibernate")
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.hibernate_session(hib_id.clone(), cx);
                                    })),
                            )
                            .child(
                                Button::new("session-stop-btn")
                                    .label("Stop Session")
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.stop_session(stop_id.clone(), cx);
                                    })),
                            )
                        }),
                ),
        );

        card.into_any_element()
    }
}
