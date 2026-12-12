//! Headless GPUI integration tests for `vogt-desktop` using `fluent-test-utils`.

use std::sync::Arc;

use fluent_test_utils::{
    assert_a11y_node, open_fluent_test_window, FluentInteractionExt as _, TestAppContext,
};
use vogt_desktop::client::{MockVogtClient, VogtApi, VogtError};
use vogt_desktop::config::ConnectionConfig;
use vogt_desktop::state::{InboxTab, NavSection};
use vogt_desktop::ui::VogtApp;

fn demo_config() -> ConnectionConfig {
    ConnectionConfig {
        demo_mode: true,
        ..ConnectionConfig::default()
    }
}

#[test]
fn unconfigured_app_starts_on_settings_and_can_enter_demo_mode() {
    let mut cx = TestAppContext::single();
    let (view, cx) = open_fluent_test_window(&mut cx, |_, cx| {
        VogtApp::new(ConnectionConfig::default(), None, cx)
    });

    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |app, _| app.active_section()),
        NavSection::Settings
    );

    let snap = cx.accessibility_snapshot();
    assert_a11y_node(&snap, "Button", Some("Test Connection"), &[]);
    assert_a11y_node(&snap, "Button", Some("Load Demo Workspace"), &[]);

    view.update(cx, |app, cx| app.enable_demo_mode(cx));
    cx.run_until_parked();

    assert_eq!(
        view.read_with(cx, |app, _| app.active_section()),
        NavSection::Sessions
    );
    let sessions_snap = cx.accessibility_snapshot();
    assert_a11y_node(&sessions_snap, "Button", Some("Open in Terminal"), &[]);
}

#[test]
fn navigates_all_workspace_sections_with_demo_data() {
    let mut cx = TestAppContext::single();
    let mock = Arc::new(MockVogtClient::demo());
    let (view, cx) =
        open_fluent_test_window(&mut cx, |_, cx| VogtApp::new(demo_config(), Some(mock), cx));

    cx.run_until_parked();

    // Sessions view
    let snap = cx.accessibility_snapshot();
    assert_a11y_node(&snap, "Status", Some("Demo workspace"), &[]);
    assert_a11y_node(&snap, "Button", Some("Needs Attention"), &[]);

    // Work Items view
    view.update(cx, |app, cx| app.navigate(NavSection::Work, cx));
    cx.run_until_parked();
    let work_snap = cx.accessibility_snapshot();
    assert_a11y_node(&work_snap, "Button", Some("Post Comment"), &[]);

    // Inbox tab & Decisions tab
    view.update(cx, |app, cx| app.navigate(NavSection::Inbox, cx));
    cx.run_until_parked();
    let inbox_snap = cx.accessibility_snapshot();
    assert_a11y_node(&inbox_snap, "Button", Some("Archive"), &[]);

    view.update(cx, |app, cx| {
        app.set_inbox_tab_for_test(InboxTab::Decisions, cx);
    });
    cx.run_until_parked();
    let decisions_snap = cx.accessibility_snapshot();
    assert_a11y_node(&decisions_snap, "Button", Some("Submit Answer"), &[]);

    // Live Terminal view
    view.update(cx, |app, cx| app.navigate(NavSection::Terminal, cx));
    cx.run_until_parked();
    let term_snap = cx.accessibility_snapshot();
    assert_a11y_node(
        &term_snap,
        "Terminal",
        Some("Vogt live session terminal"),
        &[],
    );
    assert_a11y_node(&term_snap, "Button", Some("Send + Enter"), &[]);

    // System Status view
    view.update(cx, |app, cx| app.navigate(NavSection::Status, cx));
    cx.run_until_parked();
    let status_snap = cx.accessibility_snapshot();
    assert_a11y_node(&status_snap, "Button", Some("Refresh"), &[]);

    // Theme toggle renders cleanly in light and dark modes
    view.update(cx, |app, cx| app.set_dark_theme(false, cx));
    cx.run_until_parked();
    let _light_snap = cx.accessibility_snapshot();
    view.update(cx, |app, cx| app.set_dark_theme(true, cx));
    cx.run_until_parked();
}

#[test]
fn terminal_projects_live_screen_and_submits_input() {
    let mut cx = TestAppContext::single();
    let mock = Arc::new(MockVogtClient::demo());
    let (view, cx) =
        open_fluent_test_window(&mut cx, |_, cx| VogtApp::new(demo_config(), Some(mock), cx));

    cx.run_until_parked();
    view.update(cx, |app, cx| {
        app.open_session_in_terminal_for_test(
            "11111111-2222-3333-4444-555555555552".to_string(),
            cx,
        );
    });
    cx.run_until_parked();

    let before = view.read_with(cx, |app, cx| app.terminal_screen_text(cx));
    assert!(before.contains("4 passed in 0.42s"));

    view.update(cx, |app, cx| {
        app.send_terminal_command_for_test("echo hello-vogt".to_string(), cx);
    });
    cx.run_until_parked();

    let after = view.read_with(cx, |app, cx| app.terminal_screen_text(cx));
    assert!(after.contains("> echo hello-vogt"));
}

#[test]
fn audited_work_transition_requires_reason_then_succeeds() {
    let mut cx = TestAppContext::single();
    let mock = Arc::new(MockVogtClient::demo());
    let mock_ref = Arc::clone(&mock);
    let (view, cx) =
        open_fluent_test_window(&mut cx, |_, cx| VogtApp::new(demo_config(), Some(mock), cx));

    cx.run_until_parked();
    view.update(cx, |app, cx| app.navigate(NavSection::Work, cx));
    cx.run_until_parked();

    // Missing reason must be rejected client-side without mutating work item.
    view.update(cx, |app, cx| {
        app.transition_work_for_test("WI-5529".to_string(), "done".to_string(), cx);
    });
    cx.run_until_parked();
    assert_eq!(
        mock_ref.get_work("WI-5529").expect("get").item.state,
        "in_progress"
    );
    let warn_snap = cx.accessibility_snapshot();
    assert_a11y_node(&warn_snap, "Alert", None, &[]);

    // Providing an explicit reason performs the audited transition.
    view.update(cx, |app, cx| {
        app.set_work_reason_for_test("All desktop gates green", cx);
        app.transition_work_for_test("WI-5529".to_string(), "done".to_string(), cx);
    });
    cx.run_until_parked();
    assert_eq!(
        mock_ref.get_work("WI-5529").expect("get").item.state,
        "done"
    );
}

#[test]
fn renders_honest_outage_alert_when_core_is_unavailable() {
    let mut cx = TestAppContext::single();
    let mock = Arc::new(MockVogtClient::demo());
    mock.set_forced_error(Some(VogtError::Unavailable {
        status: 503,
        message: "vogt-core is restarting".to_string(),
    }));

    let (_view, cx) =
        open_fluent_test_window(&mut cx, |_, cx| VogtApp::new(demo_config(), Some(mock), cx));

    cx.run_until_parked();
    let snap = cx.accessibility_snapshot();
    assert_a11y_node(&snap, "Alert", None, &[]);
    assert_a11y_node(&snap, "Button", Some("Retry"), &[]);
}
