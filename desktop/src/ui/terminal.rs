//! Live Terminal & Screen view backed by `fluent_primitives::TerminalView` and `TerminalGrid`.

use fluent_core::gpui::{div, prelude::*, px, AnyElement, ClickEvent, Context, SharedString};
use fluent_core::ThemeProvider as _;
use fluent_primitives::{Button, ButtonAppearance, ButtonSize, Label, LabelSize};

use crate::state::{LoadState, NavSection};
use crate::ui::helpers::{
    attention_tone, empty_panel, error_panel, loading_panel, section_header_bar, status_pill, Tone,
};
use crate::ui::VogtApp;

impl VogtApp {
    pub(crate) fn render_terminal_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let spacing = theme.spacing;

        let active_id = self.terminal_session_id.clone();

        let mut header_actions = div().flex().flex_row().items_center().gap(px(8.0)).child(
            Button::new("terminal-refresh-screen")
                .label("Refresh Screen")
                .icon("icons/refresh.svg")
                .size(ButtonSize::Small)
                .disabled(active_id.is_none())
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.refresh_terminal_screen(cx);
                })),
        );

        if let LoadState::Loaded(screen) = &self.terminal_screen {
            header_actions = header_actions
                .child(status_pill(
                    "terminal-activity-pill",
                    screen.activity.clone(),
                    attention_tone(&screen.activity),
                ))
                .child(status_pill(
                    "terminal-dims-pill",
                    format!("{}×{}", screen.cols, screen.rows),
                    Tone::Neutral,
                ))
                .when(screen.ready, |d| {
                    d.child(status_pill("terminal-ready-pill", "Ready", Tone::Success))
                });
        }

        let mut root = div()
            .id("view-terminal")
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
                        "Live Terminal",
                        "Click inside the terminal to grab keyboard input (Esc or Ctrl+Alt releases)",
                        &colors,
                        cx,
                    ))
                    .child(header_actions),
            );

        // Quick session switcher bar
        if let LoadState::Loaded(sweep) = &self.sessions {
            let mut switcher = div()
                .px(px(spacing.xl))
                .py(px(spacing.sm))
                .border_b_1()
                .border_color(colors.stroke_neutral_subtle)
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .child(Label::eyebrow("Sessions"));

            for (idx, row) in sweep.rows.iter().enumerate() {
                let eid = row.session.engine_id().to_string();
                let is_active = active_id.as_deref() == Some(eid.as_str());
                switcher = switcher.child(
                    Button::new(SharedString::from(format!("term-switch-{idx}")))
                        .label(row.session.display_name())
                        .size(ButtonSize::Small)
                        .appearance(if is_active {
                            ButtonAppearance::Primary
                        } else {
                            ButtonAppearance::Secondary
                        })
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.open_session_in_terminal(eid.clone(), cx);
                        })),
                );
            }
            root = root.child(switcher);
        }

        if active_id.is_none() {
            return root
                .child(empty_panel(
                    "No session selected",
                    "Pick a session above or click \"Open in Terminal\" from the Sessions view.",
                    &colors,
                ))
                .into_any_element();
        }

        match &self.terminal_screen {
            LoadState::Idle | LoadState::Loading => {
                root = root.child(loading_panel("Loading terminal screen…", &colors));
            }
            LoadState::Error(err) => {
                let err = err.clone();
                root = root.child(error_panel(
                    "terminal-error",
                    &err,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_terminal_screen(cx)),
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.navigate(NavSection::Settings, cx);
                    }),
                ));
            }
            LoadState::Loaded(screen) => {
                // Inline approval banner if the active session is awaiting approval
                if let Some(approval) = &screen.approval {
                    let mut opt_row = div().flex().flex_row().flex_wrap().gap(px(6.0));
                    let sid = screen.id.clone();
                    for opt in &approval.options {
                        let s = sid.clone();
                        let q = approval.question.clone();
                        let num = opt.number;
                        opt_row = opt_row.child(
                            Button::new(SharedString::from(format!("term-approval-{num}")))
                                .label(format!("{num}. {}", opt.label))
                                .size(ButtonSize::Small)
                                .appearance(if opt.selected {
                                    ButtonAppearance::Primary
                                } else {
                                    ButtonAppearance::Secondary
                                })
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.answer_session_option(s.clone(), num, q.clone(), cx);
                                })),
                        );
                    }
                    root = root.child(
                        div()
                            .mx(px(spacing.xl))
                            .mt(px(spacing.sm))
                            .p(px(10.0))
                            .rounded(px(6.0))
                            .bg(colors.status_error_bg)
                            .border_1()
                            .border_color(colors.status_error_border)
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                Label::new(format!("Permission prompt: {}", approval.question))
                                    .size(LabelSize::Body)
                                    .color(colors.status_error),
                            )
                            .child(opt_row),
                    );
                }

                // Native Fluent TerminalView surface
                root = root.child(
                    div()
                        .flex_1()
                        .min_h(px(240.0))
                        .mx(px(spacing.xl))
                        .my(px(spacing.md))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(colors.stroke_neutral_subtle)
                        .overflow_hidden()
                        .child(self.terminal_view.clone()),
                );

                // Prompt / input composer bar
                root = root.child(
                    div()
                        .px(px(spacing.xl))
                        .pb(px(spacing.lg))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(div().flex_1().child(self.terminal_input.clone()))
                        .child(
                            Button::new("terminal-send-text")
                                .label("Send")
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.submit_terminal_composer(false, cx);
                                })),
                        )
                        .child(
                            Button::new("terminal-send-enter")
                                .label("Send + Enter")
                                .icon("icons/send.svg")
                                .appearance(ButtonAppearance::Primary)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.submit_terminal_composer(true, cx);
                                })),
                        ),
                );
            }
        }

        root.into_any_element()
    }
}
