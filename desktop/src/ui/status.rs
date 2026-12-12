//! System Status & Diagnostics view: engine operational telemetry, core status & counts,
//! and collector coverage table.

use fluent_core::gpui::{div, prelude::*, px, AnyElement, ClickEvent, Context};
use fluent_core::ThemeProvider as _;
use fluent_layout::{DataCell, DataColumn, DataRow, DataTable, DataTableState};
use fluent_primitives::{Button, ButtonSize, Card, Divider, Label, LabelSize};

use crate::models::format_bytes;
use crate::state::{LoadState, NavSection};
use crate::ui::helpers::{
    coverage_tone, empty_panel, error_panel, loading_panel, meta_item, metric_card,
    section_header_bar, status_pill, Tone,
};
use crate::ui::VogtApp;

impl VogtApp {
    pub(crate) fn render_status_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let spacing = theme.spacing;

        let mut root = div()
            .id("view-status")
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
                        "System Status & Diagnostics",
                        "Engine telemetry, vogt-core store counts, and collector coverage freshness",
                        &colors,
                        cx,
                    ))
                    .child(
                        Button::new("status-refresh")
                            .label("Refresh")
                            .icon("icons/refresh.svg")
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.refresh_all(cx);
                            })),
                    ),
            );

        let mut content = div()
            .flex_1()
            .min_h_0()
            .px(px(spacing.xl))
            .py(px(spacing.lg))
            .flex()
            .flex_col()
            .gap(px(spacing.lg));

        // 1. Engine Operational Status
        match &self.operational_status {
            LoadState::Idle => {
                content = content.child(empty_panel(
                    "Not connected",
                    "Configure your Vogt server in Connection & Settings or launch Demo Mode.",
                    &colors,
                ));
                return root.child(content).into_any_element();
            }
            LoadState::Loading => {
                content = content.child(loading_panel("Loading engine status…", &colors));
            }
            LoadState::Error(err) => {
                let err = err.clone();
                content = content.child(error_panel(
                    "status-engine-error",
                    &err,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_all(cx)),
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.navigate(NavSection::Settings, cx);
                    }),
                ));
            }
            LoadState::Loaded(op) => {
                let disk_tone = if op.disk.needs_attention {
                    Tone::Error
                } else if op.disk.used_percent >= 70 {
                    Tone::Warning
                } else {
                    Tone::Success
                };
                let lag_tone = if op.event_lag.is_empty() {
                    Tone::Success
                } else {
                    Tone::Warning
                };

                content = content.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(spacing.md))
                        .child(metric_card(
                            "Engine Version",
                            op.product_version.clone(),
                            Some(format!("rustc {} · {}", op.rustc_version, op.source_ref).into()),
                            Tone::Info,
                            &colors,
                        ))
                        .child(metric_card(
                            "Live Sessions",
                            op.session_count.to_string(),
                            Some(format!("{} agent tasks", op.agent_tasks.task_count).into()),
                            Tone::Accent,
                            &colors,
                        ))
                        .child(metric_card(
                            "Workspace Disk",
                            format!("{}%", op.disk.used_percent),
                            Some(
                                format!(
                                    "{} free of {}",
                                    format_bytes(op.disk.free_bytes),
                                    format_bytes(op.disk.total_bytes)
                                )
                                .into(),
                            ),
                            disk_tone,
                            &colors,
                        ))
                        .child(metric_card(
                            "Event Bus Lag",
                            if op.event_lag.is_empty() {
                                "Healthy".to_string()
                            } else {
                                format!("{} lagging", op.event_lag.len())
                            },
                            Some(
                                format!(
                                    "Degraded broker sessions: {}",
                                    op.auth_broker.degraded_session_count
                                )
                                .into(),
                            ),
                            lag_tone,
                            &colors,
                        )),
                );
            }
        }

        // 2. Core Status Card
        match &self.core_status {
            LoadState::Loaded(core) => {
                let mut counts_row = div().flex().flex_row().flex_wrap().gap(px(16.0));
                for (k, v) in &core.counts {
                    counts_row = counts_row.child(meta_item(k.clone(), v.to_string(), &colors));
                }

                content = content.child(
                    Card::new()
                        .padding(14.0)
                        .gap(10.0)
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(Label::new("Vogt Core").size(LabelSize::Subtitle))
                                .child(status_pill(
                                    "core-rev-pill",
                                    format!("rev {}", core.revision),
                                    Tone::Info,
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(20.0))
                                .child(meta_item("Instance", core.instance_id.clone(), &colors))
                                .child(meta_item("Principal", core.principal.clone(), &colors))
                                .child(meta_item(
                                    "Schema",
                                    format!(
                                        "declared v{} · observed v{}",
                                        core.declared_schema_version, core.observed_schema_version
                                    ),
                                    &colors,
                                )),
                        )
                        .child(Divider::horizontal())
                        .child(counts_row),
                );
            }
            LoadState::Error(err) => {
                let err = err.clone();
                content = content.child(error_panel(
                    "status-core-error",
                    &err,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_all(cx)),
                    cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.navigate(NavSection::Settings, cx);
                    }),
                ));
            }
            _ => {}
        }

        // 3. Collector Coverage DataTable
        let (table_rows, table_state) = match &self.coverage {
            LoadState::Loaded(cov) if cov.collectors.is_empty() => (
                Vec::new(),
                DataTableState::Empty("No collectors reported.".into()),
            ),
            LoadState::Loaded(cov) => {
                let rows = cov
                    .collectors
                    .iter()
                    .map(|c| {
                        let age = c
                            .age_seconds
                            .map(|s| format!("{:.0}s", s))
                            .unwrap_or_else(|| "never".to_string());
                        let status = c.status.clone();
                        let col_id = c.collector.clone();
                        DataRow::new(
                            c.collector.clone(),
                            [
                                DataCell::new(c.collector.clone()),
                                DataCell::new(status.clone()).element(move |_win, _cx| {
                                    status_pill(
                                        format!("cov-tbl-{col_id}"),
                                        status.clone(),
                                        coverage_tone(&status),
                                    )
                                }),
                                DataCell::new(c.projects.to_string()),
                                DataCell::new(
                                    c.last_swept_at
                                        .clone()
                                        .unwrap_or_else(|| "not swept".to_string()),
                                ),
                                DataCell::new(age),
                            ],
                        )
                    })
                    .collect();
                (rows, DataTableState::Ready)
            }
            LoadState::Loading => (
                Vec::new(),
                DataTableState::Loading("Checking collector coverage…".into()),
            ),
            LoadState::Error(err) => (Vec::new(), DataTableState::Error(err.to_string().into())),
            LoadState::Idle => (
                Vec::new(),
                DataTableState::Empty("Connect to inspect collector coverage.".into()),
            ),
        };

        let coverage_table = DataTable::new()
            .columns([
                DataColumn::new("collector", "Collector").width(160.0),
                DataColumn::new("status", "Status").width(140.0),
                DataColumn::new("projects", "Projects").width(90.0),
                DataColumn::new("last_swept", "Last Swept").fill(true),
                DataColumn::new("age", "Age").width(90.0),
            ])
            .rows(table_rows)
            .state(table_state);

        content = content.child(
            div()
                .flex_1()
                .min_h(px(180.0))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(Label::eyebrow("Collector coverage"))
                .child(
                    div()
                        .flex_1()
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(colors.stroke_neutral_subtle)
                        .overflow_hidden()
                        .child(coverage_table),
                ),
        );

        root = root.child(content);
        root.into_any_element()
    }
}
