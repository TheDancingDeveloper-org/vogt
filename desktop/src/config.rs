//! Connection configuration, URL sanitization, and CLI/environment loading.

use std::fmt;
use url::Url;

/// Theme preference for the desktop shell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemePreference {
    /// Follow dark Fluent 2 styling (default).
    #[default]
    Dark,
    /// Light Fluent 2 styling.
    Light,
    /// Follow the operating system preference.
    System,
}

/// Sanitized connection settings for a Vogt front door.
///
/// `token` is intentionally redacted in [`fmt::Debug`] so credentials are never
/// leaked into logs or panic messages.
#[derive(Clone, PartialEq, Eq)]
pub struct ConnectionConfig {
    /// Bare `http://host[:port]` or `https://host[:port]` origin (no trailing slash).
    pub base_url: String,
    /// Bearer token for `Authorization: Bearer <token>`.
    pub token: String,
    /// When true, the app starts with built-in sample data instead of talking to a live server.
    pub demo_mode: bool,
    /// Initial Fluent 2 theme mode.
    pub theme: ThemePreference,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8910".to_string(),
            token: String::new(),
            demo_mode: false,
            theme: ThemePreference::Dark,
        }
    }
}

impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionConfig")
            .field("base_url", &self.base_url)
            .field(
                "token",
                if self.token.is_empty() {
                    &"<empty>"
                } else {
                    &"<redacted>"
                },
            )
            .field("demo_mode", &self.demo_mode)
            .field("theme", &self.theme)
            .finish()
    }
}

impl ConnectionConfig {
    /// Whether both a valid sanitized URL and a non-empty bearer token are configured.
    pub fn is_configured(&self) -> bool {
        !self.token.trim().is_empty() && sanitize_base_url(&self.base_url).is_some()
    }

    /// Build a [`ConnectionConfig`] from environment variables and CLI arguments.
    ///
    /// Precedence: CLI arguments > environment variables (`VOGT_URL`, `VOGT_TOKEN`) > defaults.
    pub fn from_env_and_args<I, S>(args: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut cfg = Self::default();
        if let Ok(url) = std::env::var("VOGT_URL") {
            if !url.trim().is_empty() {
                cfg.base_url = sanitize_base_url(&url).ok_or_else(|| {
                    format!("Invalid VOGT_URL: expected bare http(s) origin ({url})")
                })?;
            }
        }
        if let Ok(token) = std::env::var("VOGT_TOKEN") {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                cfg.token = trimmed.to_string();
            }
        }

        let mut iter = args.into_iter().skip(1);
        while let Some(arg) = iter.next() {
            match arg.as_ref() {
                "--url" => {
                    let raw = iter
                        .next()
                        .ok_or_else(|| "--url requires an http(s) origin value".to_string())?;
                    cfg.base_url = sanitize_base_url(raw.as_ref()).ok_or_else(|| {
                        format!(
                            "Invalid --url: expected bare http(s) origin ({})",
                            raw.as_ref()
                        )
                    })?;
                }
                "--token" => {
                    let raw = iter
                        .next()
                        .ok_or_else(|| "--token requires a bearer token value".to_string())?;
                    cfg.token = raw.as_ref().trim().to_string();
                }
                "--demo" => {
                    cfg.demo_mode = true;
                }
                "--light" => {
                    cfg.theme = ThemePreference::Light;
                }
                "--dark" => {
                    cfg.theme = ThemePreference::Dark;
                }
                "--system-theme" => {
                    cfg.theme = ThemePreference::System;
                }
                other => {
                    return Err(format!("Unknown argument: {other}"));
                }
            }
        }

        Ok(cfg)
    }
}

/// Reduce a candidate Vogt front-door URL to a bare `http(s)` origin, matching
/// the PWA's `sanitizeBase` contract in `web/src/api.ts`.
///
/// Rejects non-http(s) schemes, embedded credentials, non-root paths, query
/// parameters, and fragments so bearer tokens are never sent to unintended
/// origins or paths.
pub fn sanitize_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    if parsed.path() != "/" && !parsed.path().is_empty() {
        return None;
    }
    let host = parsed.host_str()?;
    let mut origin = format!("{}://{host}", parsed.scheme());
    if let Some(port) = parsed.port() {
        origin.push(':');
        origin.push_str(&port.to_string());
    }
    Some(origin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_accepts_valid_http_and_https_origins() {
        assert_eq!(
            sanitize_base_url("http://127.0.0.1:8910"),
            Some("http://127.0.0.1:8910".to_string())
        );
        assert_eq!(
            sanitize_base_url("https://vogt.example.com/"),
            Some("https://vogt.example.com".to_string())
        );
        assert_eq!(
            sanitize_base_url("  https://vogt.example.com:8443/  "),
            Some("https://vogt.example.com:8443".to_string())
        );
    }

    #[test]
    fn sanitize_rejects_paths_credentials_and_bad_schemes() {
        assert_eq!(sanitize_base_url(""), None);
        assert_eq!(sanitize_base_url("ftp://vogt.example.com"), None);
        assert_eq!(
            sanitize_base_url("https://user:pass@vogt.example.com"),
            None
        );
        assert_eq!(sanitize_base_url("https://vogt.example.com/api"), None);
        assert_eq!(sanitize_base_url("https://vogt.example.com/?a=1"), None);
        assert_eq!(sanitize_base_url("https://vogt.example.com/#frag"), None);
    }

    #[test]
    fn debug_redacts_token() {
        let cfg = ConnectionConfig {
            base_url: "http://127.0.0.1:8910".to_string(),
            token: "secret-bearer-token".to_string(),
            demo_mode: false,
            theme: ThemePreference::Dark,
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("secret-bearer-token"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn parses_cli_flags() {
        let cfg = ConnectionConfig::from_env_and_args([
            "vogt-desktop",
            "--url",
            "https://vogt.local:8910/",
            "--token",
            "tok_123",
            "--light",
            "--demo",
        ])
        .expect("valid flags");
        assert_eq!(cfg.base_url, "https://vogt.local:8910");
        assert_eq!(cfg.token, "tok_123");
        assert!(cfg.demo_mode);
        assert_eq!(cfg.theme, ThemePreference::Light);
    }
}
