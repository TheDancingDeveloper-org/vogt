//! Connection & Settings view: Vogt URL/token configuration, live credential test, demo mode,
//! and Fluent 2 appearance toggle.

use fluent_core::gpui::{div, prelude::*, px, AnyElement, ClickEvent, Context};
use fluent_core::ThemeProvider as _;
use fluent_layout::MessageBar;
use fluent_primitives::{
    Button, ButtonAppearance, ButtonSize, Card, Divider, Field, FieldValidationState, Label,
    LabelSize,
};

use crate::config::sanitize_base_url;
use crate::ui::helpers::{meta_item, section_header_bar};
use crate::ui::VogtApp;

impl VogtApp {
    pub(crate) fn render_settings_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let colors = theme.colors.clone();
        let spacing = theme.spacing;

        let url_value = self.settings_url_input.read(cx).text().to_string();
        let url_valid = url_value.trim().is_empty() || sanitize_base_url(&url_value).is_some();

        let mut url_field = Field::input(self.settings_url_input.clone())
            .label("Vogt Front-Door URL")
            .required(true)
            .helper_text(
                "Bare http(s) origin, e.g. http://127.0.0.1:8910 or https://vogt.example.com",
            );
        if !url_valid {
            url_field = url_field.validation(
                FieldValidationState::Error,
                "Must be a bare http:// or https:// origin with no path, query, or embedded credentials.",
            );
        }

        let token_field = Field::input(self.settings_token_input.clone())
            .label("Bearer Token")
            .required(true)
            .helper_text("Vogt core token or engine break-glass token. Never written to logs.");

        let mut connection_card = Card::new()
            .padding(16.0)
            .gap(12.0)
            .child(Label::new("Vogt Server Connection").size(LabelSize::Subtitle))
            .child(url_field)
            .child(token_field)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(8.0))
                    .child(
                        Button::new("settings-test-btn")
                            .label("Test Connection")
                            .icon("icons/plug.svg")
                            .size(ButtonSize::Medium)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.test_candidate_connection(cx);
                            })),
                    )
                    .child(
                        Button::new("settings-connect-btn")
                            .label("Connect & Load")
                            .appearance(ButtonAppearance::Primary)
                            .size(ButtonSize::Medium)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.apply_candidate_connection(cx);
                            })),
                    )
                    .child(
                        Button::new("settings-demo-btn")
                            .label("Load Demo Workspace")
                            .size(ButtonSize::Medium)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.enable_demo_mode(cx);
                            })),
                    )
                    .child(
                        Button::new("settings-disconnect-btn")
                            .label("Disconnect")
                            .size(ButtonSize::Medium)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.disconnect(cx);
                            })),
                    ),
            );

        if let Some((intent, message)) = &self.settings_test_result {
            connection_card = connection_card.child(
                MessageBar::new(message.clone())
                    .id("settings-test-result")
                    .intent(*intent),
            );
        }

        let identity_text = self
            .identity_summary
            .clone()
            .unwrap_or_else(|| "Not authenticated".to_string());

        let appearance_card = Card::new()
            .padding(16.0)
            .gap(12.0)
            .child(Label::new("Appearance & Session").size(LabelSize::Subtitle))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(20.0))
                    .child(meta_item("Active Identity", identity_text, &colors))
                    .child(meta_item(
                        "Mode",
                        if self.config.demo_mode {
                            "Demo workspace (in-memory)".to_string()
                        } else if self.api.is_some() {
                            format!("Live ({})", self.config.base_url)
                        } else {
                            "Disconnected".to_string()
                        },
                        &colors,
                    ))
                    .child(meta_item(
                        "Theme",
                        if self.is_dark { "Dark" } else { "Light" },
                        &colors,
                    )),
            )
            .child(Divider::horizontal())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(8.0))
                    .child(
                        Button::new("settings-theme-dark")
                            .label("Dark Theme")
                            .icon("icons/dark_theme.svg")
                            .appearance(if self.is_dark {
                                ButtonAppearance::Primary
                            } else {
                                ButtonAppearance::Secondary
                            })
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.set_dark_theme(true, cx);
                            })),
                    )
                    .child(
                        Button::new("settings-theme-light")
                            .label("Light Theme")
                            .icon("icons/light_theme.svg")
                            .appearance(if !self.is_dark {
                                ButtonAppearance::Primary
                            } else {
                                ButtonAppearance::Secondary
                            })
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.set_dark_theme(false, cx);
                            })),
                    ),
            );

        div()
            .id("view-settings")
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
                    .child(section_header_bar(
                        "Connection & Settings",
                        "Configure the Vogt front-door origin, credentials, and Fluent 2 appearance",
                        &colors,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .max_w(px(760.0))
                    .px(px(spacing.xl))
                    .py(px(spacing.lg))
                    .flex()
                    .flex_col()
                    .gap(px(spacing.lg))
                    .child(connection_card)
                    .child(appearance_card),
            )
            .into_any_element()
    }
}
