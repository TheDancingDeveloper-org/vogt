use std::process::ExitCode;
use vogt_session_agent::{run, Config};

/// `vogt-session-agent X.Y.Z (rustc ...)`: what `--version` prints.
pub fn version_line() -> String {
    format!(
        "vogt-session-agent {} ({})",
        env!("CARGO_PKG_VERSION"),
        env!("VOGT_RUSTC_VERSION")
    )
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("{}", version_line());
            return ExitCode::SUCCESS;
        }
        Some("policy-hook") => return vogt_session_agent::policy_hook::run_cli(&args[1..]),
        Some("codex-config") => return vogt_session_agent::codex_config::run_cli(&args[1..]),
        Some("socks5-connect") => return vogt_session_agent::socks5::run_cli(&args[1..]),
        _ => {}
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(error) => {
            eprintln!("session agent failed: {error}");
            return ExitCode::FAILURE;
        }
    };
    runtime.block_on(async_main())
}

async fn async_main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    match match Config::from_env() {
        Ok(config) => run(config).await,
        Err(error) => Err(error),
    }
    .map(|_| ())
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("session agent failed: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_line_names_the_compiler() {
        assert!(super::version_line().contains("rustc"));
    }
}
