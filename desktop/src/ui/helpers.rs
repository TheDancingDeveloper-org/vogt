//! Shared Fluent 2 visual helpers for status pills, KPI tiles, and honest load states.

use fluent_core::gpui::{
    div, prelude::*, px, AnyElement, ClickEvent, FontWeight, Hsla, SharedString, Window,
};
use fluent_core::{ColorScheme, TextRampExt as _, ThemeProvider as _};
use fluent_layout::{MessageBar, MessageIntent};
use fluent_primitives::{
    Button, ButtonAppearance, Card, Label, LabelSize, Spinner, Tag, TagAppearance, TagSize,
};

use crate::client::VogtError;

/// Semantic tone for a status pill.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Neutral,
    Accent,
    Info,
    Success,
    Warning,
    Error,
}

impl Tone {
    /// Map to `(bg, fg, border)` tokens from the active Fluent [`ColorScheme`].
    pub fn colors(self, c: &ColorScheme) -> (Hsla, Hsla, Hsla) {
        match self {
            Self::Neutral => (c.neutral, c.on_subtle, c.stroke_neutral_subtle),
            Self::Accent => (c.accent, c.on_accent, c.stroke_accent),
            Self::Info => (c.status_info_bg, c.status_info, c.status_info_border),
            Self::Success => (
                c.status_success_bg,
                c.status_success,
                c.status_success_border,
            ),
            Self::Warning => (
                c.status_warning_bg,
                c.status_warning,
                c.status_warning_border,
            ),
            Self::Error => (c.status_error_bg, c.status_error, c.status_error_border),
        }
    }

    /// Map to a [`TagAppearance`].
    pub fn tag_appearance(self) -> TagAppearance {
        match self {
            Self::Neutral => TagAppearance::Neutral,
            Self::Accent => TagAppearance::Accent,
            Self::Info => TagAppearance::Informative,
            Self::Success => TagAppearance::Success,
            Self::Warning => TagAppearance::Warning,
            Self::Error => TagAppearance::Danger,
        }
    }
}

/// Choose a semantic tone for a Vogt session attention level or activity state.
pub fn attention_tone(state: &str) -> Tone {
    match state {
        "approval" | "awaiting-approval" | "blocked" => Tone::Error,
        "waiting" | "waiting-for-input" | "stalled" => Tone::Warning,
        "running" => Tone::Success,
        "hibernated" | "idle" => Tone::Info,
        _ => Tone::Neutral,
    }
}

/// Choose a semantic tone for a Vogt work item state.
pub fn work_state_tone(state: &str) -> Tone {
    match state {
        "in_progress" => Tone::Info,
        "blocked" => Tone::Error,
        "done" | "closed" => Tone::Success,
        "open" => Tone::Warning,
        _ => Tone::Neutral,
    }
}

/// Choose a semantic tone for a collector coverage status.
pub fn coverage_tone(status: &str) -> Tone {
    match status {
        "current" | "fresh" | "live" => Tone::Success,
        "partial" | "stale" | "unswept" => Tone::Warning,
        "failed" | "unreachable" => Tone::Error,
        "unconfigured" | "not_configured" => Tone::Neutral,
        _ => Tone::Info,
    }
}

/// Render a compact status pill with semantic Fluent tokens.
pub fn status_pill(
    id: impl Into<SharedString>,
    text: impl Into<SharedString>,
    tone: Tone,
) -> AnyElement {
    Tag::new(id.into(), text.into())
        .size(TagSize::Small)
        .appearance(tone.tag_appearance())
        .into_any_element()
}

/// Render a compact KPI metric tile inside a Fluent [`Card`].
pub fn metric_card(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    tone: Tone,
    colors: &ColorScheme,
) -> AnyElement {
    let (_bg, fg, _border) = tone.colors(colors);
    let mut card = Card::new()
        .padding(12.0)
        .gap(4.0)
        .flex_1()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(div().size(px(8.0)).rounded(px(99.0)).bg(fg))
                .child(Label::eyebrow(label)),
        )
        .child(Label::new(value).size(LabelSize::Title));
    if let Some(sub) = subtitle {
        card = card.child(
            Label::new(sub)
                .size(LabelSize::Caption)
                .color(colors.on_subtle),
        );
    }
    card.into_any_element()
}

/// Render a clean key-value metadata item.
pub fn meta_item(
    label: impl Into<SharedString>,
    value: impl Into<SharedString>,
    colors: &ColorScheme,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            Label::new(label)
                .size(LabelSize::Caption)
                .color(colors.on_subtle),
        )
        .child(
            Label::new(value)
                .size(LabelSize::Body)
                .color(colors.on_neutral),
        )
        .into_any_element()
}

/// Render an honest loading block with a Fluent [`Spinner`].
pub fn loading_panel(message: impl Into<SharedString>, colors: &ColorScheme) -> AnyElement {
    div()
        .flex_1()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(10.0))
        .p(px(24.0))
        .child(Spinner::new())
        .child(Label::new(message).color(colors.on_subtle))
        .into_any_element()
}

/// Render an honest error / unavailable / unconfigured state using [`MessageBar`].
pub fn error_panel(
    id: &'static str,
    err: &VogtError,
    on_retry: impl Fn(&ClickEvent, &mut Window, &mut fluent_core::gpui::App) + 'static,
    on_settings: impl Fn(&ClickEvent, &mut Window, &mut fluent_core::gpui::App) + 'static,
) -> AnyElement {
    let (intent, title) = match err {
        VogtError::NotConfigured => (MessageIntent::Info, "Server not configured"),
        VogtError::Busy { .. } => (MessageIntent::Warning, "Vogt front door is busy"),
        VogtError::Unauthorized(_) => (MessageIntent::Error, "Authentication refused"),
        VogtError::Forbidden(_) => (MessageIntent::Warning, "Insufficient capability"),
        VogtError::Unavailable { .. } | VogtError::Network(_) => {
            (MessageIntent::Error, "Vogt is unreachable")
        }
        VogtError::Http { .. } | VogtError::Decode(_) | VogtError::Validation(_) => {
            (MessageIntent::Error, "Request failed")
        }
    };

    let show_settings = matches!(
        err,
        VogtError::NotConfigured | VogtError::Unauthorized(_) | VogtError::Network(_)
    );

    let mut container = div()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .p(px(20.0))
        .child(
            MessageBar::new(err.to_string())
                .id(id)
                .intent(intent)
                .title(title)
                .action("Retry", on_retry),
        );

    if show_settings {
        container = container.child(
            div().flex().flex_row().gap(px(8.0)).child(
                Button::new(SharedString::from(format!("{id}-open-settings")))
                    .label("Open Connection & Settings")
                    .appearance(ButtonAppearance::Primary)
                    .on_click(on_settings),
            ),
        );
    }

    container.into_any_element()
}

/// Render an honest empty state panel (only used after a real successful read).
pub fn empty_panel(
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    colors: &ColorScheme,
) -> AnyElement {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(6.0))
        .p(px(24.0))
        .child(Label::new(title).size(LabelSize::Subtitle))
        .child(
            Label::new(detail)
                .size(LabelSize::Body)
                .color(colors.on_subtle),
        )
        .into_any_element()
}

/// Render a page header strip with title, optional subtitle, and right-aligned actions.
pub fn section_header_bar(
    title: impl Into<SharedString>,
    subtitle: impl Into<SharedString>,
    colors: &ColorScheme,
    cx: &fluent_core::gpui::App,
) -> fluent_core::gpui::Div {
    let typography = cx.theme().typography;
    div()
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .text_ramp(&typography.title)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.on_neutral)
                .child(title.into()),
        )
        .child(
            div()
                .text_ramp(&typography.caption)
                .text_color(colors.on_subtle)
                .child(subtitle.into()),
        )
}
