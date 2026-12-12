//! Binary entry point for `vogt-desktop`.

use fluent_app::FluentApp;
use fluent_core::gpui::prelude::*;
use vogt_desktop::config::{ConnectionConfig, ThemePreference};
use vogt_desktop::ui::VogtApp;

fn main() {
    let config = match ConnectionConfig::from_env_and_args(std::env::args()) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("vogt-desktop: {msg}");
            eprintln!(
                "Usage: vogt-desktop [--url <http(s)://host:port>] [--token <bearer>] [--demo] [--dark|--light|--system-theme]"
            );
            std::process::exit(2);
        }
    };

    let mut app = FluentApp::new("Vogt")
        .app_id("dev.vogt.desktop")
        .window_size(1360.0, 860.0)
        .window_min_size(960.0, 640.0);

    app = match config.theme {
        ThemePreference::Dark => app.dark_theme(),
        ThemePreference::Light => app.light_theme(),
        ThemePreference::System => app.system_theme(),
    };

    app.run(move |cx| cx.new(move |cx| VogtApp::new(config, None, cx)));
}
