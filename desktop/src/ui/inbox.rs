//! Inbox & Decisions view: canonical server-owned inbox with honest source coverage, triage
//! actions (archive/restore/drift/grants), and operator decision answering.

use fluent_core::gpui::{
    div, prelude::*, px, AnyElement, ClickEvent, Context, FontWeight, SharedString,
};
use fluent_core::{TextRampExt as _, ThemeProvider as _};
use fluent_layout::{SelectableList, SelectableListItem, SelectableListState};
use fluent_primitives::{Button, ButtonAppearance, ButtonSize, Card, Divider, Label, LabelSize};

use crate::models::{DecisionView, InboxEntry};
use crate::state::{count_active_inbox, count_pending_decisions, InboxTab, LoadState, NavSection};
use crate::ui::helpers::{
    coverage_tone, empty_panel, error_panel, loading_panel, meta_item, section_header_bar,
    status_pill, Tone,
};
use crate::ui::VogtApp;

impl VogtApp {
    pub(crate) fn render_inbox_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let spacing = theme.spacing;

        let active_inbox = self
            .inbox
            .as_loaded()
            .map(|i| count_active_inbox(&i.entries))
            .unwrap_or(0);
        let pending_decisions = self
            .decisions
            .as_loaded()
            .map(|d| count_pending_decisions(&d.decisions))
            .unwrap_or(0);

        let mut root = div()
            .id("view-inbox")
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
                        "Inbox & Decisions",
                        "Unified attention stream, collector coverage, and pending agent decisions",
                        &colors,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                Button::new("tab-inbox")
                                    .label(format!("Inbox ({active_inbox})"))
                                    .size(ButtonSize::Small)
                                    .appearance(if self.inbox_tab == InboxTab::Inbox {
                                        ButtonAppearance::Primary
                                    } else {
                                        ButtonAppearance::Secondary
                                    })
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.inbox_tab = InboxTab::Inbox;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("tab-decisions")
                                    .label(format!("Decisions ({pending_decisions})"))
                                    .size(ButtonSize::Small)
                                    .appearance(if self.inbox_tab == InboxTab::Decisions {
                                        ButtonAppearance::Primary
                                    } else {
                                        ButtonAppearance::Secondary
                                    })
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.inbox_tab = InboxTab::Decisions;
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("inbox-refresh")
                                    .label("Refresh")
                                    .icon("icons/refresh.svg")
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.refresh_all(cx);
                                    })),
                            ),
                    ),
            );

        let body = match self.inbox_tab {
            InboxTab::Inbox => self.render_inbox_entries_tab(cx),
            InboxTab::Decisions => self.render_decisions_tab(cx),
        };

        root = root.child(body);
        root.into_any_element()
    }

    fn render_inbox_entries_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let spacing = theme.spacing;

        match &self.inbox {
            LoadState::Idle => empty_panel(
                "Connect to read Inbox",
                "Configure a Vogt server in Connection & Settings or try Demo Mode.",
                &colors,
            ),
            LoadState::Loading => loading_panel("Loading inbox…", &colors),
            LoadState::Error(err) => {
                let err = err.clone();
                error_panel(
                    "inbox-error",
                    &err,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_all(cx)),
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.navigate(NavSection::Settings, cx);
                    }),
                )
            }
            LoadState::Loaded(inbox) => {
                // Honest coverage strip: "not collected" / "unconfigured" stays visible
                let mut coverage_bar = div()
                    .px(px(spacing.xl))
                    .py(px(spacing.sm))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.0))
                    .child(Label::eyebrow("Source coverage"));

                for (source, cov) in &inbox.coverage {
                    coverage_bar = coverage_bar.child(status_pill(
                        SharedString::from(format!("cov-{source}")),
                        format!("{source}: {} ({})", cov.status, cov.count),
                        coverage_tone(&cov.status),
                    ));
                }

                let selected_key = self
                    .selected_inbox_key
                    .as_deref()
                    .filter(|k| inbox.entries.iter().any(|e| e.entry_key == *k))
                    .or_else(|| inbox.entries.first().map(|e| e.entry_key.as_str()))
                    .map(str::to_string);

                let rows: Vec<SelectableListItem> = inbox
                    .entries
                    .iter()
                    .map(|entry| {
                        let triage = entry.triage_state.as_deref().unwrap_or("active");
                        let mut row =
                            SelectableListItem::new(entry.entry_key.clone(), entry.title.clone())
                                .badge(entry.source.clone())
                                .meta(triage.to_string())
                                .emphasized(triage == "active");
                        if let Some(summary) = &entry.summary {
                            row = row.subtitle(summary.clone());
                        }
                        row
                    })
                    .collect();

                let list_state = if rows.is_empty() {
                    SelectableListState::Empty("Inbox is clear across collected sources.".into())
                } else {
                    SelectableListState::Ready
                };

                let weak = cx.entity().downgrade();
                let list = SelectableList::new("inbox-selectable-list")
                    .items(rows)
                    .state(list_state)
                    .when_some(selected_key.clone(), |l, k| l.selected(k))
                    .on_select(move |key: SharedString, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.selected_inbox_key = Some(key.to_string());
                            cx.notify();
                        });
                    });

                let detail = selected_key
                    .as_deref()
                    .and_then(|k| inbox.entries.iter().find(|e| e.entry_key == k))
                    .map(|entry| self.render_inbox_entry_detail(entry, cx))
                    .unwrap_or_else(|| {
                        empty_panel(
                            "Select an inbox entry",
                            "Inspect evidence, freshness, and triage actions on the right.",
                            &colors,
                        )
                    });

                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(coverage_bar)
                    .child(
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
                                    .w(px(380.0))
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
                                    .child(detail),
                            ),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_inbox_entry_detail(&self, entry: &InboxEntry, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let typography = theme.typography;
        let triage = entry.triage_state.as_deref().unwrap_or("active");
        let key = entry.entry_key.clone();

        let mut card = Card::new()
            .padding(16.0)
            .gap(12.0)
            .flex_1()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(status_pill(
                                "inbox-source",
                                entry.source.clone(),
                                Tone::Accent,
                            ))
                            .child(status_pill("inbox-kind", entry.kind.clone(), Tone::Info))
                            .child(status_pill(
                                "inbox-triage",
                                triage.to_string(),
                                if triage == "active" {
                                    Tone::Warning
                                } else {
                                    Tone::Neutral
                                },
                            )),
                    )
                    .child(Label::new(entry.title.clone()).size(LabelSize::Subtitle)),
            )
            .child(Divider::horizontal())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(20.0))
                    .child(meta_item(
                        "Project",
                        entry.project_slug.as_deref().unwrap_or("—").to_string(),
                        &colors,
                    ))
                    .child(meta_item(
                        "Work item",
                        entry.work_item_ref.as_deref().unwrap_or("—").to_string(),
                        &colors,
                    ))
                    .child(meta_item(
                        "Freshness",
                        entry.freshness.as_deref().unwrap_or("unknown").to_string(),
                        &colors,
                    )),
            );

        if let Some(summary) = &entry.summary {
            card = card.child(
                div()
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(colors.surface_dim)
                    .border_1()
                    .border_color(colors.stroke_neutral_subtle)
                    .text_ramp(&typography.body)
                    .text_color(colors.on_neutral)
                    .child(summary.clone()),
            );
        }

        let mut actions = div().flex().flex_row().flex_wrap().gap(px(8.0));

        if triage == "active" {
            let k = key.clone();
            actions = actions.child(
                Button::new("inbox-archive-btn")
                    .label("Archive")
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.archive_inbox_entry(k.clone(), cx);
                    })),
            );
        } else {
            let k = key;
            actions = actions.child(
                Button::new("inbox-restore-btn")
                    .label("Restore")
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.restore_inbox_entry(k.clone(), cx);
                    })),
            );
        }

        if let Some(action) = &entry.action {
            if let Some(drift_id) = &action.drift_id {
                let d1 = drift_id.clone();
                let d2 = drift_id.clone();
                actions = actions
                    .child(
                        Button::new("inbox-drift-accept")
                            .label("Accept Drift")
                            .appearance(ButtonAppearance::Primary)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.resolve_drift(d1.clone(), "accepted".to_string(), cx);
                            })),
                    )
                    .child(
                        Button::new("inbox-drift-reject")
                            .label("Reject Drift")
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.resolve_drift(d2.clone(), "rejected".to_string(), cx);
                            })),
                    );
            }
            if let Some(grant_id) = &action.grant_id {
                let approvable = action.approvable.unwrap_or(true);
                let g1 = grant_id.clone();
                let g2 = grant_id.clone();
                actions = actions
                    .when(approvable, |row| {
                        row.child(
                            Button::new("inbox-grant-approve")
                                .label("Approve Grant")
                                .appearance(ButtonAppearance::Primary)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.decide_grant(g1.clone(), "approve".to_string(), cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("inbox-grant-deny")
                            .label("Deny Grant")
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.decide_grant(g2.clone(), "deny".to_string(), cx);
                            })),
                    );
            }
            if let Some(decision_id) = &action.decision_id {
                let did = decision_id.clone();
                actions = actions.child(
                    Button::new("inbox-jump-decision")
                        .label("Answer in Decisions Tab")
                        .appearance(ButtonAppearance::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.selected_decision_id = Some(did.clone());
                            this.inbox_tab = InboxTab::Decisions;
                            cx.notify();
                        })),
                );
            }
        }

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
                        .child("Audited triage reason (required)"),
                )
                .child(self.inbox_reason_input.clone())
                .child(actions),
        );

        card.into_any_element()
    }

    fn render_decisions_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let spacing = theme.spacing;

        match &self.decisions {
            LoadState::Idle => empty_panel(
                "Connect to review Decisions",
                "Configure a Vogt server in Connection & Settings or try Demo Mode.",
                &colors,
            ),
            LoadState::Loading => loading_panel("Loading decisions…", &colors),
            LoadState::Error(err) => {
                let err = err.clone();
                error_panel(
                    "decisions-error",
                    &err,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_all(cx)),
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.navigate(NavSection::Settings, cx);
                    }),
                )
            }
            LoadState::Loaded(list_result) => {
                let selected_id = self
                    .selected_decision_id
                    .as_deref()
                    .filter(|id| list_result.decisions.iter().any(|d| d.id == *id))
                    .or_else(|| list_result.decisions.first().map(|d| d.id.as_str()))
                    .map(str::to_string);

                let rows: Vec<SelectableListItem> = list_result
                    .decisions
                    .iter()
                    .map(|dec| {
                        let mut item =
                            SelectableListItem::new(dec.id.clone(), dec.question.clone())
                                .badge(dec.state.clone())
                                .emphasized(dec.state == "pending");
                        if let Some(wi) = &dec.work_item {
                            item = item.subtitle(format!("{wi} · {}", dec.asker));
                        } else {
                            item = item.subtitle(dec.asker.clone());
                        }
                        item
                    })
                    .collect();

                let list_state = if rows.is_empty() {
                    SelectableListState::Empty("No decisions recorded.".into())
                } else {
                    SelectableListState::Ready
                };

                let weak = cx.entity().downgrade();
                let list = SelectableList::new("decisions-selectable-list")
                    .items(rows)
                    .state(list_state)
                    .when_some(selected_id.clone(), |l, id| l.selected(id))
                    .on_select(move |id: SharedString, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.selected_decision_id = Some(id.to_string());
                            this.selected_decision_option = None;
                            cx.notify();
                        });
                    });

                let detail = selected_id
                    .as_deref()
                    .and_then(|id| list_result.decisions.iter().find(|d| d.id == id))
                    .map(|dec| self.render_decision_detail(dec, cx))
                    .unwrap_or_else(|| {
                        empty_panel(
                            "Select a decision",
                            "Review agent context and options before answering.",
                            &colors,
                        )
                    });

                div()
                    .flex_1()
                    .min_h_0()
                    .px(px(spacing.xl))
                    .py(px(spacing.md))
                    .flex()
                    .flex_row()
                    .gap(px(spacing.lg))
                    .child(
                        div()
                            .w(px(380.0))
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
                            .child(detail),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_decision_detail(&self, dec: &DecisionView, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let typography = theme.typography;
        let is_pending = dec.state == "pending";
        let chosen_label = self
            .selected_decision_option
            .as_deref()
            .filter(|lbl| dec.options.iter().any(|o| o.label == *lbl))
            .or_else(|| {
                dec.options
                    .iter()
                    .find(|o| o.recommended)
                    .or_else(|| dec.options.first())
                    .map(|o| o.label.as_str())
            })
            .map(str::to_string);

        let mut card = Card::new()
            .padding(16.0)
            .gap(12.0)
            .flex_1()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(status_pill(
                                "dec-state",
                                dec.state.clone(),
                                match dec.state.as_str() {
                                    "pending" => Tone::Warning,
                                    "answered" => Tone::Success,
                                    _ => Tone::Neutral,
                                },
                            ))
                            .when_some(dec.work_item.clone(), |d, wi| {
                                d.child(status_pill("dec-wi", wi, Tone::Info))
                            }),
                    )
                    .child(Label::new(dec.question.clone()).size(LabelSize::Subtitle)),
            )
            .child(Divider::horizontal())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(20.0))
                    .child(meta_item("Asked by", dec.asker.clone(), &colors))
                    .child(meta_item("Expires", dec.expires_at.clone(), &colors)),
            );

        if !dec.context.trim().is_empty() {
            card = card.child(
                div()
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(colors.surface_dim)
                    .border_1()
                    .border_color(colors.stroke_neutral_subtle)
                    .text_ramp(&typography.body)
                    .text_color(colors.on_neutral)
                    .child(dec.context.clone()),
            );
        }

        // Options list
        let mut opts_box = div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(Label::eyebrow("Options"));

        for (idx, opt) in dec.options.iter().enumerate() {
            let is_selected = chosen_label.as_deref() == Some(opt.label.as_str());
            let lbl = opt.label.clone();
            opts_box = opts_box.child(
                div()
                    .id(SharedString::from(format!("dec-option-{idx}")))
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .border_1()
                    .border_color(if is_selected && is_pending {
                        colors.accent
                    } else {
                        colors.stroke_neutral_subtle
                    })
                    .bg(if is_selected && is_pending {
                        colors.neutral_selected
                    } else {
                        colors.surface_dim
                    })
                    .when(is_pending, |d| {
                        d.cursor_pointer().on_click(cx.listener(
                            move |this, _: &ClickEvent, _, cx| {
                                this.selected_decision_option = Some(lbl.clone());
                                cx.notify();
                            },
                        ))
                    })
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(Label::new(opt.label.clone()).size(LabelSize::Body))
                            .when(opt.recommended, |d| {
                                d.child(status_pill(
                                    SharedString::from(format!("dec-rec-{idx}")),
                                    "Recommended",
                                    Tone::Success,
                                ))
                            }),
                    )
                    .when(!opt.description.is_empty(), |d| {
                        d.child(
                            Label::new(opt.description.clone())
                                .size(LabelSize::Caption)
                                .color(colors.on_subtle),
                        )
                    }),
            );
        }
        card = card.child(opts_box);

        if let Some(ans) = &dec.answer {
            card = card.child(
                div()
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(colors.status_success_bg)
                    .border_1()
                    .border_color(colors.status_success_border)
                    .child(Label::new(format!(
                        "Answered: {} {}",
                        ans.label,
                        if ans.note.is_empty() {
                            String::new()
                        } else {
                            format!("— {}", ans.note)
                        }
                    ))),
            );
        } else if is_pending {
            let dec_id = dec.id.clone();
            let withdraw_id = dec.id.clone();
            let chosen_for_submit = chosen_label.unwrap_or_default();

            card = card.child(Divider::horizontal()).child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(self.decision_note_input.clone())
                    .child(self.inbox_reason_input.clone())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(8.0))
                            .child(
                                Button::new("decision-submit-answer")
                                    .label("Submit Answer")
                                    .appearance(ButtonAppearance::Primary)
                                    .size(ButtonSize::Small)
                                    .disabled(chosen_for_submit.is_empty())
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.answer_decision(
                                            dec_id.clone(),
                                            chosen_for_submit.clone(),
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("decision-withdraw-btn")
                                    .label("Withdraw")
                                    .size(ButtonSize::Small)
                                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                        this.withdraw_decision(withdraw_id.clone(), cx);
                                    })),
                            ),
                    ),
            );
        }

        card.into_any_element()
    }
}
