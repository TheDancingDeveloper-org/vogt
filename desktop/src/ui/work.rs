//! Work Items view: filterable list, detailed inspector, git/PR story, comments, and audited
//! state transitions.

use fluent_core::gpui::{
    div, prelude::*, px, AnyElement, ClickEvent, Context, FontWeight, SharedString,
};
use fluent_core::{TextRampExt as _, ThemeProvider as _};
use fluent_layout::{SelectableList, SelectableListItem, SelectableListState};
use fluent_primitives::{Button, ButtonAppearance, ButtonSize, Card, Divider, Label, LabelSize};

use crate::models::{WorkDetail, WorkItem};
use crate::state::{filter_work_items, LoadState, NavSection, WorkStateFilter};
use crate::ui::helpers::{
    empty_panel, error_panel, loading_panel, meta_item, section_header_bar, status_pill,
    work_state_tone, Tone,
};
use crate::ui::VogtApp;

const TRANSITION_TARGETS: [&str; 4] = ["open", "in_progress", "blocked", "done"];

impl VogtApp {
    pub(crate) fn render_work_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let spacing = theme.spacing;

        let mut root = div()
            .id("view-work")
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
                        "Work Items",
                        "Declared product work, git provenance, comments, and audited transitions",
                        &colors,
                        cx,
                    ))
                    .child(
                        Button::new("work-refresh")
                            .label("Refresh")
                            .icon("icons/refresh.svg")
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.refresh_all(cx);
                            })),
                    ),
            );

        match &self.work_list {
            LoadState::Idle => {
                root = root.child(empty_panel(
                    "Connect to view work items",
                    "Configure your Vogt server in Connection & Settings or try Demo Mode.",
                    &colors,
                ));
            }
            LoadState::Loading => {
                root = root.child(loading_panel("Loading work items…", &colors));
            }
            LoadState::Error(err) => {
                let err = err.clone();
                root = root.child(error_panel(
                    "work-error",
                    &err,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_all(cx)),
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.navigate(NavSection::Settings, cx);
                    }),
                ));
            }
            LoadState::Loaded(list_result) => {
                // Filter bar
                let mut pills = div().flex().flex_row().items_center().gap(px(6.0));
                for preset in WorkStateFilter::ALL {
                    let active = self.work_filter == preset;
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
                                this.work_filter = preset;
                                cx.notify();
                            })),
                    );
                }

                root = root.child(
                    div()
                        .px(px(spacing.xl))
                        .py(px(spacing.sm))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing.md))
                        .child(pills)
                        .child(div().w(px(260.0)).child(self.work_search.clone())),
                );

                let query = self.work_search.read(cx).text().to_string();
                let filtered = filter_work_items(&list_result.items, self.work_filter, &query);

                let selected_ref = self
                    .selected_work_ref
                    .as_deref()
                    .filter(|r| filtered.iter().any(|w| w.r#ref == *r))
                    .or_else(|| filtered.first().map(|w| w.r#ref.as_str()))
                    .map(str::to_string);

                let rows: Vec<SelectableListItem> = filtered
                    .iter()
                    .map(|item| {
                        let mut row = SelectableListItem::new(
                            item.r#ref.clone(),
                            format!("{} · {}", item.r#ref, item.title),
                        )
                        .badge(item.state.clone())
                        .meta(item.priority.clone());
                        if let Some(proj) = &item.project_slug {
                            row = row.subtitle(format!("{} · {}", proj, item.kind));
                        } else {
                            row = row.subtitle(item.kind.clone());
                        }
                        row
                    })
                    .collect();

                let list_state = if rows.is_empty() {
                    SelectableListState::Empty("No work items match the current filter.".into())
                } else {
                    SelectableListState::Ready
                };

                let weak = cx.entity().downgrade();
                let list = SelectableList::new("work-selectable-list")
                    .items(rows)
                    .state(list_state)
                    .when_some(selected_ref.clone(), |l, r| l.selected(r))
                    .on_select(move |work_ref: SharedString, _, cx| {
                        let _ = weak.update(cx, |this, cx| {
                            this.select_work_item(work_ref.to_string(), cx);
                        });
                    });

                let fallback_item = selected_ref
                    .as_deref()
                    .and_then(|r| filtered.iter().find(|w| w.r#ref == r).copied());

                let detail_pane = match (&self.work_detail, fallback_item) {
                    (LoadState::Loaded(detail), Some(sel)) if detail.item.r#ref == sel.r#ref => {
                        self.render_work_detail(detail, cx)
                    }
                    (LoadState::Loading, Some(_)) => {
                        loading_panel("Loading work item details…", &colors)
                    }
                    (LoadState::Error(err), _) => {
                        let err = err.clone();
                        error_panel(
                            "work-detail-error",
                            &err,
                            cx.listener(|this, _: &ClickEvent, _, cx| {
                                if let Some(r) = this.selected_work_ref.clone() {
                                    this.select_work_item(r, cx);
                                }
                            }),
                            cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.navigate(NavSection::Settings, cx);
                            }),
                        )
                    }
                    (_, Some(item)) => self.render_work_summary_fallback(item, cx),
                    _ => empty_panel(
                        "Select a work item",
                        "Choose an item from the list to inspect its details, comments, and transitions.",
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
                                .child(detail_pane),
                        ),
                );
            }
        }

        root.into_any_element()
    }

    fn render_work_summary_fallback(&self, item: &WorkItem, cx: &mut Context<Self>) -> AnyElement {
        let synthetic = WorkDetail {
            item: item.clone(),
            comments: Vec::new(),
            sessions: Vec::new(),
            git: None,
        };
        self.render_work_detail(&synthetic, cx)
    }

    fn render_work_detail(&self, detail: &WorkDetail, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let typography = theme.typography;
        let item = &detail.item;
        let work_ref = item.r#ref.clone();

        let mut badges = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(6.0))
            .child(status_pill(
                "work-detail-ref",
                item.r#ref.clone(),
                Tone::Accent,
            ))
            .child(status_pill(
                "work-detail-state",
                item.state.clone(),
                work_state_tone(&item.state),
            ))
            .child(status_pill(
                "work-detail-priority",
                item.priority.clone(),
                Tone::Info,
            ));

        for (idx, lbl) in item.labels.iter().enumerate() {
            badges = badges.child(status_pill(
                SharedString::from(format!("work-lbl-{idx}")),
                lbl.clone(),
                Tone::Neutral,
            ));
        }

        let mut card = Card::new()
            .padding(16.0)
            .gap(12.0)
            .flex_1()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(badges)
                    .child(Label::new(item.title.clone()).size(LabelSize::Subtitle)),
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
                        item.project_slug.as_deref().unwrap_or("—").to_string(),
                        &colors,
                    ))
                    .child(meta_item("Kind", item.kind.clone(), &colors))
                    .child(meta_item(
                        "Trust",
                        item.trust_state.as_deref().unwrap_or("unknown").to_string(),
                        &colors,
                    ))
                    .when_some(detail.git.as_ref(), |d, git| {
                        let pr = git
                            .pull_request
                            .as_ref()
                            .map(|p| format!("{} · PR #{} ({})", git.phase, p.number, p.state))
                            .unwrap_or_else(|| git.phase.clone());
                        d.child(meta_item("Git phase", pr, &colors))
                    }),
            );

        if let Some(body) = item.body.as_deref().filter(|b| !b.trim().is_empty()) {
            card = card.child(
                div()
                    .p(px(10.0))
                    .rounded(px(6.0))
                    .bg(colors.surface_dim)
                    .border_1()
                    .border_color(colors.stroke_neutral_subtle)
                    .text_ramp(&typography.body)
                    .text_color(colors.on_neutral)
                    .child(body.to_string()),
            );
        }

        if !detail.comments.is_empty() {
            let mut comment_box =
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(Label::eyebrow(format!(
                        "Comments ({})",
                        detail.comments.len()
                    )));
            for cmt in detail.comments.iter().rev().take(4) {
                comment_box = comment_box.child(
                    div()
                        .p(px(8.0))
                        .rounded(px(6.0))
                        .bg(colors.surface_dim)
                        .border_1()
                        .border_color(colors.stroke_neutral_subtle)
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            Label::new(
                                cmt.author_identity_ref
                                    .as_deref()
                                    .unwrap_or("actor")
                                    .to_string(),
                            )
                            .size(LabelSize::Caption)
                            .color(colors.on_subtle),
                        )
                        .child(Label::new(cmt.body.clone()).size(LabelSize::Body)),
                );
            }
            card = card.child(comment_box);
        }

        // Audited transition + comment controls
        let mut transition_row = div().flex().flex_row().flex_wrap().gap(px(6.0));
        for target in TRANSITION_TARGETS {
            let is_current = item.state == target;
            let ref_copy = work_ref.clone();
            transition_row = transition_row.child(
                Button::new(SharedString::from(format!("work-transition-{target}")))
                    .label(format!("→ {target}"))
                    .size(ButtonSize::Small)
                    .disabled(is_current)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.transition_work_item(ref_copy.clone(), target.to_string(), cx);
                    })),
            );
        }

        let comment_ref = work_ref;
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
                        .child("Audited reason (required for transitions & comments)"),
                )
                .child(self.work_reason_input.clone())
                .child(transition_row)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().flex_1().child(self.work_comment_input.clone()))
                        .child(
                            Button::new("work-comment-submit")
                                .label("Post Comment")
                                .appearance(ButtonAppearance::Primary)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.post_work_comment(comment_ref.clone(), cx);
                                })),
                        ),
                ),
        );

        card.into_any_element()
    }
}
