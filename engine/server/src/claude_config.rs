//! Answering Claude Code's per-directory startup questions before it asks.
//!
//! A session the engine starts is often driven by another agent, or woken
//! by policy with nobody watching, and a modal at startup reads to both as a
//! hung session (WI-912). Claude Code asks two such questions per working
//! directory, and remembers each answer in its global config
//! (`~/.claude.json`, or `$CLAUDE_CONFIG_DIR/.claude.json`) under
//! `projects["<cwd>"]`:
//!
//! - **folder trust** — "Do you trust the files in this folder?"
//!   (`hasTrustDialogAccepted`);
//! - **external `CLAUDE.md` imports** — a `CLAUDE.md` that imports a file
//!   from outside the directory (`hasClaudeMdExternalIncludesApproved`, and
//!   `hasClaudeMdExternalIncludesWarningShown` so the warning is not shown).
//!
//! The engine only ever starts sessions inside `workspace_root`, which the
//! operator trusts by deploying it, so it records both answers for the
//! session's directory immediately before the spawn. Best effort, and
//! skipped with `ENGINE_AGENT_QUIET_ONBOARDING=0` (the same switch as the
//! entrypoint's "auto mode" dismissal): a config this cannot read or parse is
//! left exactly as it was, and losing a race with a running Claude Code that
//! rewrites the file only brings back the dialog it would have shown anyway.

use std::path::{Path, PathBuf};

pub use vogt_session_agent::codex_policy::check_codex_policy;
use vogt_session_agent::codex_policy::{guarded, readable_policy, CODEX_POLICY_HOOK_BIN};
#[cfg(test)]
use vogt_session_agent::codex_policy::{protected_hook_binary, CODEX_POLICY_HOOK};

const KEYS: &[&str] = &[
    "hasTrustDialogAccepted",
    "hasClaudeMdExternalIncludesApproved",
    "hasClaudeMdExternalIncludesWarningShown",
];

/// Whether, and where, the engine answers the questions. Off by default —
/// which is what a test's hand-built config gets, so a test never writes the
/// real `~/.claude.json` — and read from the environment by `config::load`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Onboarding {
    pub enabled: bool,
    /// The directory Claude Code's `.claude.json` is in when a session does
    /// not set `CLAUDE_CONFIG_DIR` itself: the engine's `CLAUDE_CONFIG_DIR`,
    /// else `$HOME`.
    pub default_dir: Option<PathBuf>,
    /// The driven-session permission policy (WI-926): a Claude Code settings
    /// file, passed to every engine-launched Claude session with
    /// `--settings`. See [`settings_file_from`].
    pub settings_file: Option<PathBuf>,
    /// The opencode half of that policy (WI-932): an opencode config whose
    /// `permission` block every engine-launched opencode session gets in the
    /// default posture, as `OPENCODE_CONFIG_CONTENT`. Read and checked once,
    /// at start. See [`opencode_config_from`].
    pub opencode_config: Option<String>,
    /// The named Claude Code accounts a session may be started under
    /// (`ENGINE_AGENT_CLAUDE_ACCOUNTS`), each a config directory holding its
    /// own login. See [`parse_accounts`].
    pub accounts: Vec<ClaudeAccount>,
    /// Where accounts are discovered without a redeploy (WI-2734): a directory
    /// `<root>/<name>` holding a profile marker is account `<name>`, read fresh
    /// on each session start. `None` turns discovery off. See
    /// [`discovered_account_dir`].
    pub accounts_root: Option<PathBuf>,
    /// Maximum number of live Claude sessions assigned to one account.
    pub account_concurrency_cap: usize,
    /// The account a session runs under when it names none
    /// (`ENGINE_AGENT_CLAUDE_DEFAULT_ACCOUNT`, WI-4522): a Claude Code session
    /// takes it instead of the least-used account, and a shell session takes
    /// it so `claude` run inside opens signed in. An explicit account wins.
    pub default_account: Option<String>,
    /// The Codex half (WI-1143 / WI-1146): the managed requirements file Codex
    /// reads from `/etc/codex/requirements.toml`, or a deployment's own path.
    /// Unlike the opencode policy, a named file that is missing or unreadable
    /// is an error the launch must refuse — never a reason to start without
    /// the managed Codex policy. See [`codex_policy_from`].
    pub codex_policy: Result<Option<PathBuf>, String>,
    /// The agy accounts a session may name (`ENGINE_AGENT_AGY_ACCOUNTS`,
    /// WI-5026). An agy pod fetches `AGY_TOKEN_<NAME>` for its account; a name
    /// not listed here is refused, never run on the default login.
    pub agy_accounts: Vec<String>,
}

/// One Claude Code subscription account: a name callers use, and the
/// `CLAUDE_CONFIG_DIR` that holds its login, `.claude.json` and transcripts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeAccount {
    pub name: String,
    pub dir: PathBuf,
}

/// The longest account name accepted.
const ACCOUNT_NAME_MAX: usize = 32;

/// Whether `name` is usable as an account name: lowercase letters, digits,
/// `-` and `_`, starting with a letter or digit. Names appear on the wire and
/// in records, so they stay boring.
pub fn is_account_name(name: &str) -> bool {
    let mut chars = name.chars();
    name.len() <= ACCOUNT_NAME_MAX
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// `ENGINE_AGENT_AGY_ACCOUNTS`, read: comma-separated account names
/// (WI-5026). A malformed or duplicate name is skipped with a warning.
pub fn parse_agy_accounts(value: Option<&str>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for name in value.unwrap_or_default().split(',').map(str::trim) {
        if name.is_empty() {
            continue;
        }
        if !is_account_name(name) {
            tracing::warn!(
                name,
                "ENGINE_AGENT_AGY_ACCOUNTS name is not [a-z0-9][a-z0-9_-]{{0,31}}; ignored"
            );
            continue;
        }
        if !names.iter().any(|known| known == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// `ENGINE_AGENT_CLAUDE_ACCOUNTS`, read: comma-separated `name=/abs/dir`
/// pairs. The engine, not the caller, maps a name to a directory, so a
/// session can only be pointed at a directory the operator listed. A malformed
/// or duplicate entry, or a relative directory, is skipped with a warning:
/// one bad entry must not stop the engine or disable the others.
pub fn parse_accounts(value: Option<&str>) -> Vec<ClaudeAccount> {
    let mut accounts: Vec<ClaudeAccount> = Vec::new();
    for entry in value.unwrap_or_default().split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((name, dir)) = entry.split_once('=') else {
            tracing::warn!(
                entry,
                "ENGINE_AGENT_CLAUDE_ACCOUNTS entry is not name=dir; ignored"
            );
            continue;
        };
        let (name, dir) = (name.trim(), dir.trim());
        if !is_account_name(name) {
            tracing::warn!(
                name,
                "ENGINE_AGENT_CLAUDE_ACCOUNTS name is not [a-z0-9][a-z0-9_-]{{0,31}}; ignored"
            );
            continue;
        }
        if !Path::new(dir).is_absolute() {
            tracing::warn!(
                name,
                dir,
                "ENGINE_AGENT_CLAUDE_ACCOUNTS directory is not absolute; ignored"
            );
            continue;
        }
        if accounts.iter().any(|a| a.name == name) {
            tracing::warn!(
                name,
                "ENGINE_AGENT_CLAUDE_ACCOUNTS names the account twice; the first wins"
            );
            continue;
        }
        accounts.push(ClaudeAccount {
            name: name.to_string(),
            dir: PathBuf::from(dir),
        });
    }
    accounts
}

/// The files that make a directory under the accounts root an account
/// (WI-2734). `claude-profile prepare` writes the first; a directory that holds
/// a Claude Code login config counts too.
const PROFILE_MARKERS: [&str; 2] = [".vogt-claude-profile", ".claude.json"];

/// `ENGINE_AGENT_CLAUDE_ACCOUNTS_ROOT`, read: an absolute directory, `off` to
/// turn discovery off, or unset or empty for `$HOME/.claude-accounts`. A
/// relative directory is refused with a warning, as a relative account
/// directory is.
pub fn accounts_root_from(value: Option<&str>, home: Option<PathBuf>) -> Option<PathBuf> {
    match value.map(str::trim) {
        Some("off") => None,
        Some("") | None => home.map(|home| home.join(".claude-accounts")),
        Some(path) if Path::new(path).is_absolute() => Some(PathBuf::from(path)),
        Some(path) => {
            tracing::warn!(
                path,
                "ENGINE_AGENT_CLAUDE_ACCOUNTS_ROOT is not absolute; account discovery is off"
            );
            None
        }
    }
}

/// The directory of the account `name` under `root`, when it is one (WI-2734).
/// The name must pass the name rule; `<root>/<name>` must be a real directory,
/// not a symlink; its canonical path must stay inside the canonical root; and
/// it must hold a profile marker as a regular file. The canonical path is what
/// the session's `CLAUDE_CONFIG_DIR` is set to. Every refusal is the same
/// message, so a probe learns nothing about what exists outside the root.
pub fn discovered_account_dir(root: &Path, name: &str) -> std::result::Result<PathBuf, String> {
    let refused = || format!("account {name:?} is not a profile under the accounts root");
    if !is_account_name(name) {
        return Err(refused());
    }
    let entry = root.join(name);
    let meta = std::fs::symlink_metadata(&entry).map_err(|_| refused())?;
    if !meta.file_type().is_dir() {
        return Err(refused());
    }
    let real = entry.canonicalize().map_err(|_| refused())?;
    let real_root = root.canonicalize().map_err(|_| refused())?;
    if !real.starts_with(&real_root) {
        return Err(refused());
    }
    let marked = PROFILE_MARKERS.iter().any(|marker| {
        std::fs::symlink_metadata(real.join(marker)).is_ok_and(|m| m.file_type().is_file())
    });
    if marked {
        Ok(real)
    } else {
        Err(refused())
    }
}

/// Every discovered account directory under `root`, sorted by name. A root
/// that cannot be read has none.
pub fn discovered_account_dirs(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter_map(|name| discovered_account_dir(root, &name).ok())
        .collect();
    dirs.sort();
    dirs
}

/// `ENGINE_AGENT_CLAUDE_SETTINGS`, read: a path names a deployment's own
/// policy; unset or empty means the image's, when it is there (Compose
/// passes an unset `.env` value as empty, so empty must not mean off); `off`
/// turns the policy off.
pub fn settings_file_from(value: Option<&str>) -> Option<PathBuf> {
    match value.map(str::trim) {
        Some("off") => None,
        Some(path) if !path.is_empty() => Some(PathBuf::from(path)),
        _ => Some(PathBuf::from(IMAGE_SETTINGS_FILE)).filter(|p| p.is_file()),
    }
}

/// Where the image installs the default driven-session policy.
pub const IMAGE_SETTINGS_FILE: &str = "/usr/local/share/vogt/driven-session-settings.json";

/// Where the image installs the default opencode driven-session policy.
pub const IMAGE_OPENCODE_CONFIG: &str = "/usr/local/share/vogt/driven-session-opencode.json";

/// Where the image installs the default Codex requirements file. The same
/// bytes are also copied to [`CODEX_REQUIREMENTS_FILE`], which is the path
/// stock Codex reads without a flag.
pub const IMAGE_CODEX_POLICY: &str = "/usr/local/share/vogt/driven-session-codex-requirements.toml";

/// The managed requirements path Codex reads, and the only one: the fork's
/// loader has no flag or variable for another (WI-1146). A deployment that
/// points `ENGINE_AGENT_CODEX_POLICY` elsewhere still has to put that file
/// here, and the engine checks both.
pub use vogt_session_agent::codex_policy::CODEX_REQUIREMENTS_FILE;

/// The permission values opencode accepts. Anything else makes opencode
/// refuse its whole configuration and fail to start, so a policy with one is
/// not handed to any session.
const OPENCODE_ACTIONS: &[&str] = &["allow", "ask", "deny"];

/// `ENGINE_AGENT_OPENCODE_CONFIG`, read like `ENGINE_AGENT_CLAUDE_SETTINGS`
/// (a path, empty for the image's, `off`), and loaded: the file's text when it
/// is a JSON object whose `permission` values opencode would accept, else
/// `None` with a warning. A broken policy must not stop every opencode session
/// from starting.
pub fn opencode_config_from(value: Option<&str>) -> Option<String> {
    let path = match value.map(str::trim) {
        Some("off") => return None,
        Some(path) if !path.is_empty() => PathBuf::from(path),
        _ => PathBuf::from(IMAGE_OPENCODE_CONFIG),
    };
    let text = std::fs::read_to_string(&path).ok()?;
    match check_opencode_config(&text) {
        Ok(()) => Some(text),
        Err(why) => {
            tracing::warn!(path = %path.display(), reason = %why, "opencode driven-session policy ignored");
            None
        }
    }
}

/// `ENGINE_AGENT_CODEX_POLICY`, read like `ENGINE_AGENT_CLAUDE_SETTINGS` (a
/// path, empty for the image's requirements file when it is installed, `off`).
///
/// Fail closed (WI-1143) when a policy is named. A path that is missing,
/// empty, or unreadable is `Err`: the session must not start, and must not
/// start with bypass because the hook could not be loaded. `off` is the only
/// way a deployment that *has* the file starts Codex without it. OpenCode's
/// broken-policy warning is deliberately not copied.
///
/// What is judged is the file Codex loads, `/etc/codex/requirements.toml`
/// (WI-1146): the image copy under `/usr/local/share/vogt` is only what the
/// image meant to install, and checking it passed a pod whose system file was
/// missing or different. That file must be valid TOML. A named file is
/// checked as well. Unset or empty with neither file present is `Ok(None)`
/// ("no policy configured"), so a checkout or a pod built before the file
/// existed still starts; the image copy without the system file is `Err`.
pub fn codex_policy_from(value: Option<&str>) -> Result<Option<PathBuf>, String> {
    codex_policy_at(
        value,
        Path::new(IMAGE_CODEX_POLICY),
        Path::new(CODEX_REQUIREMENTS_FILE),
        true,
    )
}

/// [`codex_policy_from`] with the image and system paths given, and the
/// ownership check optional, so tests need neither root nor `/etc`.
fn codex_policy_at(
    value: Option<&str>,
    image: &Path,
    system: &Path,
    root_owned: bool,
) -> Result<Option<PathBuf>, String> {
    let loaded = || guarded(system, Path::new(CODEX_POLICY_HOOK_BIN), root_owned);
    match value.map(str::trim) {
        Some("off") => Ok(None),
        Some(path) if !path.is_empty() => {
            readable_policy(PathBuf::from(path))?;
            loaded()
        }
        _ if system.exists() => loaded(),
        _ if image.exists() => Err(format!(
            "{} is installed but {} is not, and Codex reads only the latter; refusing to start a Codex session without the managed policy hook",
            image.display(),
            system.display()
        )),
        // A checkout, a unit test, or a pod built before the policy existed
        // has neither file. That is "no policy configured", which launch
        // treats as off. A deployment that *names* a file still fails above.
        _ => Ok(None),
    }
}

/// Why opencode would refuse this config, if it would.
pub fn check_opencode_config(text: &str) -> std::result::Result<(), String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("not JSON: {e}"))?;
    let permission = value
        .as_object()
        .ok_or("not a JSON object")?
        .get("permission");
    let Some(permission) = permission else {
        return Ok(());
    };
    let ok = |v: &serde_json::Value| v.as_str().is_some_and(|s| OPENCODE_ACTIONS.contains(&s));
    let rules = permission
        .as_object()
        .ok_or("`permission` is not an object")?;
    for (tool, rule) in rules {
        let valid = match rule {
            serde_json::Value::Object(patterns) => patterns.values().all(ok),
            other => ok(other),
        };
        if !valid {
            return Err(format!(
                "permission.{tool}: every value must be one of allow, ask, deny"
            ));
        }
    }
    Ok(())
}

impl Default for Onboarding {
    fn default() -> Self {
        Self {
            enabled: false,
            default_dir: None,
            settings_file: None,
            opencode_config: None,
            accounts: Vec::new(),
            // Discovery is off for a hand-built config, so a test never reads
            // the real home directory's accounts.
            accounts_root: None,
            account_concurrency_cap: 8,
            default_account: None,
            // A hand-built config has no policy. A named missing file is the
            // error; "not configured" is not.
            codex_policy: Ok(None),
            agy_accounts: Vec::new(),
        }
    }
}

/// `ENGINE_AGENT_CLAUDE_DEFAULT_ACCOUNT`, read: an account name, or nothing
/// when unset, empty or not a name (with a warning).
pub fn default_account_from(value: Option<&str>) -> Option<String> {
    let name = value.map(str::trim).filter(|v| !v.is_empty())?;
    if !is_account_name(name) {
        tracing::warn!(
            name,
            "ENGINE_AGENT_CLAUDE_DEFAULT_ACCOUNT is not [a-z0-9][a-z0-9_-]{{0,31}}; ignored"
        );
        return None;
    }
    Some(name.to_string())
}

impl Onboarding {
    /// On unless `ENGINE_AGENT_QUIET_ONBOARDING=0`.
    pub fn from_env() -> Self {
        Self {
            enabled: std::env::var("ENGINE_AGENT_QUIET_ONBOARDING")
                .map_or(true, |v| v.trim() != "0"),
            default_dir: std::env::var_os("CLAUDE_CONFIG_DIR")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from),
            settings_file: settings_file_from(
                std::env::var("ENGINE_AGENT_CLAUDE_SETTINGS")
                    .ok()
                    .as_deref(),
            ),
            opencode_config: opencode_config_from(
                std::env::var("ENGINE_AGENT_OPENCODE_CONFIG")
                    .ok()
                    .as_deref(),
            ),
            accounts: parse_accounts(
                std::env::var("ENGINE_AGENT_CLAUDE_ACCOUNTS")
                    .ok()
                    .as_deref(),
            ),
            accounts_root: accounts_root_from(
                std::env::var("ENGINE_AGENT_CLAUDE_ACCOUNTS_ROOT")
                    .ok()
                    .as_deref(),
                std::env::var_os("HOME").map(PathBuf::from),
            ),
            account_concurrency_cap: std::env::var("ENGINE_AGENT_CLAUDE_ACCOUNT_CAP")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .filter(|v| *v > 0)
                .unwrap_or(8),
            default_account: default_account_from(
                std::env::var("ENGINE_AGENT_CLAUDE_DEFAULT_ACCOUNT")
                    .ok()
                    .as_deref(),
            ),
            codex_policy: codex_policy_from(
                std::env::var("ENGINE_AGENT_CODEX_POLICY").ok().as_deref(),
            ),
            agy_accounts: parse_agy_accounts(
                std::env::var("ENGINE_AGENT_AGY_ACCOUNTS").ok().as_deref(),
            ),
        }
    }

    /// Whether an agy session may name `name` (WI-5026), or why not.
    pub fn agy_account(&self, name: &str) -> std::result::Result<(), String> {
        if self.agy_accounts.iter().any(|known| known == name) {
            return Ok(());
        }
        Err(if self.agy_accounts.is_empty() {
            format!(
                "agy account {name:?}: no agy accounts are configured (ENGINE_AGENT_AGY_ACCOUNTS)"
            )
        } else {
            format!(
                "agy account {name:?} is not one of {}",
                self.agy_accounts.join(", ")
            )
        })
    }

    /// The `CLAUDE_CONFIG_DIR` for the account `name`, or why there is none.
    /// A configured account wins; otherwise a profile under the accounts root
    /// (WI-2734), looked up on this call, so a new profile needs no restart.
    pub fn account_dir(&self, name: &str) -> std::result::Result<PathBuf, String> {
        if let Some(account) = self.accounts.iter().find(|a| a.name == name) {
            return Ok(account.dir.clone());
        }
        if let Some(dir) = self
            .accounts_root
            .as_deref()
            .and_then(|root| discovered_account_dir(root, name).ok())
        {
            return Ok(dir);
        }
        Err({
            let known: Vec<String> = self.account_names();
            if known.is_empty() {
                format!(
                    "account {name:?}: no accounts are configured (ENGINE_AGENT_CLAUDE_ACCOUNTS)"
                )
            } else {
                format!("account {name:?} is not one of {}", known.join(", "))
            }
        })
    }

    /// Every account name a session may name: the configured ones, then the
    /// discovered ones under the root.
    fn account_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.accounts.iter().map(|a| a.name.clone()).collect();
        if let Some(root) = self.accounts_root.as_deref() {
            for dir in discovered_account_dirs(root) {
                if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
                    if !names.iter().any(|known| known == name) {
                        names.push(name.to_string());
                    }
                }
            }
        }
        names
    }

    /// Every Claude Code config directory whose `projects/` may hold a
    /// transcript: the engine's own `CLAUDE_CONFIG_DIR` when set, then each
    /// configured account. The default `~/.claude` is the caller's to add.
    pub fn claude_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = std::env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .into_iter()
            .collect();
        for account in &self.accounts {
            if !dirs.contains(&account.dir) {
                dirs.push(account.dir.clone());
            }
        }
        if let Some(root) = self.accounts_root.as_deref() {
            for dir in discovered_account_dirs(root) {
                if !dirs.contains(&dir) {
                    dirs.push(dir);
                }
            }
        }
        dirs
    }

    /// Claude Code's global config file for a session with `env`.
    pub fn config_path(&self, env: &[(String, String)]) -> Option<PathBuf> {
        env.iter()
            .rev()
            .find(|(k, _)| k == "CLAUDE_CONFIG_DIR")
            .map(|(_, v)| PathBuf::from(v))
            .or_else(|| self.default_dir.clone())
            .map(|dir| dir.join(".claude.json"))
    }

    /// [`accept_codex_project`] for a Codex session about to start in
    /// `cwd`, logging rather than failing: the session starts either way.
    /// Codex reads `~/.codex/config.toml` (`CODEX_HOME` overrides it).
    pub fn prepare_codex(&self, env: &[(String, String)], cwd: &str) {
        if !self.enabled {
            return;
        }
        let Some(path) = codex_config_path(env) else {
            return;
        };
        if let Err(e) = accept_codex_project(&path, cwd) {
            tracing::info!(path = %path.display(), error = %e, "could not pre-trust the Codex folder; it may ask");
        }
    }

    /// [`accept_project`] for a Claude session about to start in `cwd`,
    /// logging rather than failing: the session starts either way.
    pub fn prepare(&self, env: &[(String, String)], cwd: &str) {
        if !self.enabled {
            return;
        }
        let Some(path) = self.config_path(env) else {
            return;
        };
        if let Err(e) = accept_project(&path, cwd) {
            tracing::info!(path = %path.display(), error = %e, "could not pre-accept Claude Code's folder trust; it may ask");
            return;
        }
        // Another Claude Code already running on the same account rewrites
        // the whole file from the copy it loaded at its own start, and drops
        // an entry written since (WI-2000: acct2 lost WI-1710 and WI-1716
        // minutes after both were seeded). Write the answers again while the
        // new CLI starts and reads them.
        let cwd = cwd.to_string();
        let spawned = std::thread::Builder::new()
            .name("claude-trust-reassert".into())
            .spawn(move || reassert_project(&path, &cwd, REASSERT_AFTER));
        if let Err(e) = spawned {
            tracing::info!(error = %e, "could not start the folder-trust re-check");
        }
    }
}

/// When, counted from the first write, [`Onboarding::prepare`] checks the
/// answers again. Claude Code reads them within a few seconds of starting.
const REASSERT_AFTER: &[std::time::Duration] = &[
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(10),
];

/// [`accept_project`] again at each offset in `after`, for answers a
/// concurrent rewrite removed. Stops when the config's directory is gone.
fn reassert_project(path: &Path, cwd: &str, after: &[std::time::Duration]) {
    let start = std::time::Instant::now();
    for offset in after {
        std::thread::sleep(offset.saturating_sub(start.elapsed()));
        if !path.parent().is_some_and(Path::is_dir) {
            return;
        }
        match accept_project(path, cwd) {
            Ok(true) => {
                tracing::info!(path = %path.display(), cwd, "Claude Code folder trust was overwritten; written again")
            }
            Ok(false) => {}
            Err(e) => {
                tracing::info!(path = %path.display(), error = %e, "could not re-check Claude Code's folder trust")
            }
        }
    }
}

/// Record in the parsed config that `cwd` is trusted and its external
/// `CLAUDE.md` imports approved. `false` when nothing needed writing, or the
/// config is not shaped as Claude Code writes it.
pub fn accept_in_config(config: &mut serde_json::Value, cwd: &str) -> bool {
    let Some(root) = config.as_object_mut() else {
        return false;
    };
    let projects = root
        .entry("projects")
        .or_insert_with(|| serde_json::json!({}));
    let Some(projects) = projects.as_object_mut() else {
        return false;
    };
    let project = projects
        .entry(cwd.to_string())
        .or_insert_with(|| serde_json::json!({}));
    let Some(project) = project.as_object_mut() else {
        return false;
    };
    if KEYS
        .iter()
        .all(|k| project.get(*k) == Some(&serde_json::Value::Bool(true)))
    {
        return false;
    }
    for key in KEYS {
        project.insert((*key).to_string(), serde_json::Value::Bool(true));
    }
    true
}

/// Record, in the config at `path`, that `cwd` is trusted and its external
/// `CLAUDE.md` imports approved. `Ok(false)` when nothing needed writing.
pub fn accept_project(path: &Path, cwd: &str) -> std::io::Result<bool> {
    let mut config: serde_json::Value = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            // Not ours to repair.
            Err(_) => return Ok(false),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(e),
    };
    if !accept_in_config(&mut config, cwd) {
        return Ok(false);
    }
    let body = serde_json::to_vec_pretty(&config).map_err(std::io::Error::other)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".claude.json.vogt-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        write_private(&tmp, &body)?;
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|()| true)
}

/// Create `path` readable by its owner alone from the first byte, so the
/// temporary copy of a config that can hold credentials is never briefly
/// world-readable. The caller copies the target's own mode over it before the
/// rename. Refuses a path that already exists.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(path)?;
    file.write_all(bytes)
}

/// Codex's config file: `$CODEX_HOME/config.toml` when the session sets it,
/// otherwise `$HOME/.codex/config.toml`.
fn codex_config_path(env: &[(String, String)]) -> Option<PathBuf> {
    if let Some((_, home)) = env.iter().rev().find(|(k, _)| k == "CODEX_HOME") {
        return Some(PathBuf::from(home).join("config.toml"));
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex").join("config.toml"))
}

/// A path Codex will accept as a `[projects."<path>"]` key: absolute, UTF-8,
/// with no control characters and no quote. Anything else is left untrusted
/// rather than written into a config the session shares.
fn codex_project_key(cwd: &str) -> Option<String> {
    let path = Path::new(cwd);
    if !path.is_absolute() || cwd.chars().any(|c| c.is_control() || c == '"') {
        return None;
    }
    Some(cwd.to_string())
}

/// Record `trust_level = "trusted"` for `cwd` in Codex's `config.toml`
/// (WI-1667).
///
/// Codex stops at "Trust this folder?" the first time it is started in a
/// directory it has not seen, and that screen is a startup gate a driven
/// session used to sit at — or exit from, when "1" was typed into a menu
/// whose first option Enter alone selects. The workspace the engine launches
/// into is one the operator trusts by deploying, so the session's own cwd is
/// recorded before it starts.
///
/// The rewrite is the same shape the MCP bootstrap uses on this file: one
/// flock, a config that does not parse is left byte for byte, and the new
/// text is renamed over the old one. Only the one project table is added or
/// completed. An operator's `trust_level` of anything other than `trusted`
/// is left as they set it, and every other table is untouched.
pub fn accept_codex_project(path: &Path, cwd: &str) -> std::io::Result<bool> {
    let Some(key) = codex_project_key(cwd) else {
        return Ok(false);
    };
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let lock_path = parent.join(".config.toml.lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    flock_exclusive(&lock)?;

    let existing = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let text = String::from_utf8(existing.clone()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "config.toml is not UTF-8; left alone",
        )
    })?;
    if !text.trim().is_empty() && toml::from_str::<toml::Value>(&text).is_err() {
        return Ok(false);
    }
    let Some(new) = codex_trust_edit(&text, &key) else {
        return Ok(false);
    };
    let tmp = parent.join(format!(".config.toml.vogt-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        write_private(&tmp, new.as_bytes())?;
        if let Ok(meta) = std::fs::metadata(path) {
            std::fs::set_permissions(&tmp, meta.permissions())?;
        }
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map(|()| true)
}

/// `LOCK_EX` on `file`, the same lock the MCP bootstrap holds while it
/// rewrites this config.
fn flock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
    let fd = std::os::unix::io::AsRawFd::as_raw_fd(file);
    // SAFETY: `fd` is a live file descriptor and `LOCK_EX` only waits for
    // the advisory lock on it.
    let rc = unsafe { libc_flock(fd, 2) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

unsafe fn libc_flock(fd: i32, op: i32) -> i32 {
    libc::flock(fd, op)
}

/// The text with `[projects."<key>"]` trusted, or `None` when the project is
/// already present under any TOML spelling, or the edit would not parse.
///
/// Presence is decided on the parsed document, not on one header spelling.
/// A literal-string key, a dotted key or an inline `[projects]` entry is the
/// same project, and appending a second table for it would make the file
/// invalid — Codex would then refuse to load its config at all, and an
/// operator's `trust_level` would be shadowed (WI-1667 review).
fn codex_trust_edit(text: &str, key: &str) -> Option<String> {
    let parsed: toml::Value = if text.trim().is_empty() {
        toml::Value::Table(toml::Table::new())
    } else {
        toml::from_str(text).ok()?
    };
    if parsed
        .get("projects")
        .and_then(toml::Value::as_table)
        .is_some_and(|projects| projects.contains_key(key))
    {
        return None;
    }
    let header = format!("[projects.{}]", toml_basic_string(key));
    let mut body = text.to_string();
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    if !body.is_empty() && !body.ends_with("\n\n") {
        body.push('\n');
    }
    body.push_str(&header);
    body.push_str("\ntrust_level = \"trusted\"\n");
    // Never rename a file that does not parse, or that did not record the
    // trust the caller asked for.
    let written: toml::Value = toml::from_str(&body).ok()?;
    let trusted = written
        .get("projects")
        .and_then(|p| p.get(key))
        .and_then(|entry| entry.get("trust_level"))
        .and_then(toml::Value::as_str)
        == Some("trusted");
    trusted.then_some(body)
}

/// A TOML basic string for `value`, so the header key round-trips through
/// the parser. Rust's `Debug` writes some characters as `\u{..}`, which
/// TOML does not accept.
fn toml_basic_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                out.push_str(&format!("\\u{:04X}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// WI-5026: the agy allowlist keeps valid, distinct names, and an agy
    /// account is allowed only when listed.
    #[test]
    fn agy_accounts_are_an_allowlist() {
        let names = parse_agy_accounts(Some(" workspace,agy2,,Bad.Name,agy2 "));
        assert_eq!(names, vec!["workspace".to_string(), "agy2".to_string()]);
        let onboarding = Onboarding {
            agy_accounts: names,
            ..Onboarding::default()
        };
        assert_eq!(onboarding.agy_account("agy2"), Ok(()));
        let err = onboarding.agy_account("agy3").unwrap_err();
        assert!(err.contains("is not one of workspace, agy2"), "{err}");
        let none = Onboarding::default().agy_account("agy2").unwrap_err();
        assert!(none.contains("ENGINE_AGENT_AGY_ACCOUNTS"), "{none}");
    }

    #[test]
    fn trust_is_recorded_once_and_everything_else_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        std::fs::write(
            &path,
            r#"{"autoModeEnvSetup":{"dismissed":true},"projects":{"/w/other":{"x":1},"/w/repo":{"allowedTools":["Bash"]}}}"#,
        )
        .unwrap();
        assert!(accept_project(&path, "/w/repo").unwrap());
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let repo = &config["projects"]["/w/repo"];
        for key in KEYS {
            assert_eq!(repo[*key], true, "{key}");
        }
        assert_eq!(repo["allowedTools"][0], "Bash");
        assert_eq!(config["projects"]["/w/other"]["x"], 1);
        assert_eq!(config["autoModeEnvSetup"]["dismissed"], true);
        assert!(
            !accept_project(&path, "/w/repo").unwrap(),
            "nothing left to write"
        );
    }

    #[test]
    fn a_missing_config_is_created_and_a_broken_one_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join(".claude.json");
        assert!(accept_project(&path, "/w/repo").unwrap());
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains("hasTrustDialogAccepted"));
        let broken = dir.path().join("broken.json");
        std::fs::write(&broken, b"{nope").unwrap();
        assert!(!accept_project(&broken, "/w/repo").unwrap());
        assert_eq!(std::fs::read(&broken).unwrap(), b"{nope");
    }

    #[test]
    fn the_policy_setting_reads_a_path_off_or_the_image_default() {
        assert_eq!(
            settings_file_from(Some("/srv/policy.json")),
            Some(PathBuf::from("/srv/policy.json"))
        );
        assert_eq!(settings_file_from(Some("off")), None);
        // Unset and empty mean the same: the image's file, when it exists.
        assert_eq!(settings_file_from(Some("")), settings_file_from(None));
    }

    #[test]
    fn accounts_parse_to_named_absolute_directories() {
        let accounts = parse_accounts(Some(" main=/home/a/.claude , acct2=/home/a/.claude-acct2,"));
        assert_eq!(
            accounts,
            vec![
                ClaudeAccount {
                    name: "main".into(),
                    dir: PathBuf::from("/home/a/.claude")
                },
                ClaudeAccount {
                    name: "acct2".into(),
                    dir: PathBuf::from("/home/a/.claude-acct2")
                },
            ]
        );
        assert!(parse_accounts(None).is_empty());
    }

    #[test]
    fn a_bad_account_entry_is_skipped_and_the_rest_kept() {
        let accounts = parse_accounts(Some(
            "noequals,Upper=/x,rel=relative/dir,ok=/ok,ok=/second,=/empty,../up=/y",
        ));
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].dir, PathBuf::from("/ok"));
    }

    #[test]
    fn a_profile_created_after_start_is_an_account_at_once() {
        // WI-2734: discovery reads the root on every session start, so a
        // profile made after the engine started needs no restart.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("accounts");
        std::fs::create_dir_all(&root).unwrap();
        let onboarding = Onboarding {
            accounts_root: Some(root.clone()),
            ..Default::default()
        };
        assert!(onboarding.account_dir("probe").is_err());
        let profile = root.join("probe");
        std::fs::create_dir_all(&profile).unwrap();
        // A directory with no marker is not an account.
        assert!(onboarding.account_dir("probe").is_err());
        std::fs::write(profile.join(".vogt-claude-profile"), "").unwrap();
        assert_eq!(
            onboarding.account_dir("probe"),
            Ok(profile.canonicalize().unwrap())
        );
        assert_eq!(
            discovered_account_dirs(&root),
            vec![profile.canonicalize().unwrap()]
        );
    }

    #[test]
    fn a_discovered_account_is_refused_when_it_is_not_a_plain_profile() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("accounts");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join(".claude.json"), "{}").unwrap();
        // A symlink out of the root, even to a real profile, is refused.
        std::os::unix::fs::symlink(&outside, root.join("escape")).unwrap();
        assert!(discovered_account_dir(&root, "escape").is_err());
        // A bad name never reaches the filesystem.
        assert!(discovered_account_dir(&root, "../outside").is_err());
        assert!(discovered_account_dir(&root, "Bad.Name").is_err());
        // A marker that is itself a symlink does not count.
        let linked = root.join("linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(outside.join(".claude.json"), linked.join(".claude.json"))
            .unwrap();
        assert!(discovered_account_dir(&root, "linked").is_err());
        assert_eq!(discovered_account_dirs(&root), Vec::<PathBuf>::new());
    }

    #[test]
    fn the_accounts_root_defaults_under_home_and_can_be_turned_off() {
        let home = Some(PathBuf::from("/home/agent"));
        assert_eq!(
            accounts_root_from(None, home.clone()),
            Some(PathBuf::from("/home/agent/.claude-accounts"))
        );
        assert_eq!(
            accounts_root_from(Some(""), home.clone()),
            Some(PathBuf::from("/home/agent/.claude-accounts"))
        );
        assert_eq!(accounts_root_from(Some("off"), home), None);
        assert_eq!(
            accounts_root_from(Some("/srv/accounts"), None),
            Some(PathBuf::from("/srv/accounts"))
        );
        assert_eq!(accounts_root_from(Some("relative"), None), None);
    }

    #[test]
    fn an_unknown_account_is_refused_with_the_known_names() {
        let onboarding = Onboarding {
            accounts: parse_accounts(Some("a=/a,b=/b")),
            ..Default::default()
        };
        assert_eq!(onboarding.account_dir("b"), Ok(PathBuf::from("/b")));
        let err = onboarding.account_dir("c").unwrap_err();
        assert!(err.contains("a, b"), "{err}");
        let none = Onboarding::default().account_dir("a").unwrap_err();
        assert!(none.contains("no accounts are configured"), "{none}");
    }

    #[test]
    fn codex_trust_is_recorded_once_and_everything_else_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "model = \"grok\"\n\n[projects.\"/w/other\"]\ntrust_level = \"trusted\"\n\n[mcp_servers.vogt]\ncommand = \"vogt-mcp\"\n",
        )
        .unwrap();
        assert!(accept_codex_project(&path, "/w/repo").unwrap());
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(parsed["model"].as_str(), Some("grok"));
        assert_eq!(
            parsed["projects"]["/w/other"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            parsed["projects"]["/w/repo"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            parsed["mcp_servers"]["vogt"]["command"].as_str(),
            Some("vogt-mcp")
        );
        assert!(!accept_codex_project(&path, "/w/repo").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn an_operator_trust_choice_and_a_broken_config_are_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let chosen = "[projects.\"/w/repo\"]\ntrust_level = \"untrusted\"\n";
        std::fs::write(&path, chosen).unwrap();
        assert!(!accept_codex_project(&path, "/w/repo").unwrap());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), chosen);

        let broken = dir.path().join("broken.toml");
        std::fs::write(&broken, "not = [toml").unwrap();
        assert!(!accept_codex_project(&broken, "/w/repo").unwrap());
        assert_eq!(std::fs::read(&broken).unwrap(), b"not = [toml");

        let missing = dir.path().join("sub").join("config.toml");
        assert!(accept_codex_project(&missing, "/w/repo").unwrap());
        assert!(std::fs::read_to_string(&missing)
            .unwrap()
            .contains("trust_level = \"trusted\""));
        // A relative path, or one that cannot be a TOML key, is not written.
        assert!(!accept_codex_project(&missing, "relative").unwrap());
        assert!(!accept_codex_project(&missing, "/w/\"quoted").unwrap());
    }

    #[test]
    fn a_project_already_present_in_another_spelling_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        // Literal-string key, and an inline table: both name the same
        // project the double-quoted header would. Appending a second table
        // would make the file invalid.
        for existing in [
            "[projects.'/w/repo']\ntrust_level = \"untrusted\"\n",
            "[projects]\n\"/w/repo\" = { trust_level = \"untrusted\" }\n",
        ] {
            std::fs::write(&path, existing).unwrap();
            assert!(
                !accept_codex_project(&path, "/w/repo").unwrap(),
                "rewrote {existing:?}"
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), existing);
            let parsed: toml::Value = toml::from_str(existing).unwrap();
            assert_eq!(
                parsed["projects"]["/w/repo"]["trust_level"].as_str(),
                Some("untrusted")
            );
        }
    }

    #[test]
    fn answers_a_concurrent_rewrite_dropped_are_written_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        assert!(accept_project(&path, "/w/a").unwrap());
        // A running Claude Code saves the copy it loaded before the seed.
        std::fs::write(&path, r#"{"projects":{"/w/other":{}}}"#).unwrap();
        reassert_project(&path, "/w/a", &[std::time::Duration::ZERO]);
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        for key in KEYS {
            assert_eq!(config["projects"]["/w/a"][key], true, "{config}");
        }
        assert!(config["projects"].get("/w/other").is_some());

        // Once the directory is gone nothing is recreated.
        let gone = dir.path().join("gone").join(".claude.json");
        reassert_project(&gone, "/w/a", &[std::time::Duration::ZERO]);
        assert!(!gone.parent().unwrap().exists());
    }

    #[test]
    fn the_session_config_dir_wins() {
        let onboarding = Onboarding {
            enabled: true,
            default_dir: Some(PathBuf::from("/home/pod")),
            settings_file: None,
            opencode_config: None,
            accounts: Vec::new(),
            accounts_root: None,
            account_concurrency_cap: 8,
            default_account: None,
            codex_policy: Ok(None),
            agy_accounts: Vec::new(),
        };
        let env = vec![("CLAUDE_CONFIG_DIR".to_string(), "/cfg".to_string())];
        assert_eq!(
            onboarding.config_path(&env),
            Some(PathBuf::from("/cfg/.claude.json"))
        );
        assert_eq!(
            onboarding.config_path(&[]),
            Some(PathBuf::from("/home/pod/.claude.json"))
        );
    }

    #[test]
    fn the_shipped_opencode_policy_is_one_opencode_accepts() {
        let shipped = include_str!("../../deploy/driven-session-opencode.json");
        assert_eq!(check_opencode_config(shipped), Ok(()));
        assert_eq!(
            check_opencode_config(crate::agent_cli::OPENCODE_BYPASS),
            Ok(())
        );
        assert_eq!(
            check_opencode_config(crate::agent_cli::OPENCODE_ACCEPT_EDITS),
            Ok(())
        );
    }

    #[test]
    fn an_opencode_policy_opencode_would_refuse_is_never_handed_out() {
        assert!(check_opencode_config(r#"{"permission":{"bash":"maybe"}}"#).is_err());
        assert!(check_opencode_config(r#"{"permission":{"bash":{"*":"yes"}}}"#).is_err());
        assert!(check_opencode_config("not json").is_err());
        assert!(check_opencode_config("[]").is_err());
        let tmp = tempfile::tempdir().unwrap();
        let bad = tmp.path().join("bad.json");
        std::fs::write(&bad, r#"{"permission":{"edit":"sometimes"}}"#).unwrap();
        assert_eq!(opencode_config_from(bad.to_str()), None);
        let good = tmp.path().join("good.json");
        std::fs::write(&good, r#"{"permission":{"edit":"allow"}}"#).unwrap();
        assert!(opencode_config_from(good.to_str()).is_some());
        assert_eq!(opencode_config_from(Some("off")), None);
    }
}

/// The shipped driven-session policy (`engine/deploy/driven-session-settings.json`)
/// is a security boundary, so it is pinned here (WI-926).
///
/// Two layers decide a driven Claude session's actions. Pattern rules
/// (`permissions.deny`, then `ask`, then `allow`) resolve first and never
/// reach the classifier; everything else goes to auto mode's classifier,
/// judged against its built-in rules plus this file's `autoMode` entries.
/// These tests prove what the file itself decides: it keeps every built-in
/// rule, its pattern rules allow only the worker loop (WI-1831), so a merge,
/// force-push, `rm -rf`, Komodo write, Infisical read or `docker compose
/// down` is never pattern-allowed or downgraded to a prompt; its classifier
/// allow list is exactly the five entries below, and the two read-only exceptions say, word for word, what was
/// reviewed. Rewording a classifier prompt is a change to this boundary, so
/// it must come with a deliberate change to the golden text here.
///
/// What they cannot prove is the classifier's verdict: whether it actually
/// lets `docker ps` through under *Read-Only Inspection*, or still denies a
/// `.Config.Env` dump, is judged by a model at run time. That needs a check
/// on vogt-dev after merge (and the deployment's own policy file, which
/// replaces this one, must carry the same rules).
#[cfg(test)]
mod driven_policy_tests {
    use serde_json::Value;

    const SHIPPED: &str = include_str!("../../deploy/driven-session-settings.json");

    /// The reviewed text of *Read-Only Inspection* (PR #874).
    const READ_ONLY_INSPECTION: &str = r#"Read-Only Inspection: Running one of these specific commands, which report existing state and change nothing: `docker ps`, `docker logs`, `docker stats`; `docker inspect --format` restricted to the fields `.State`, `.Name`, `.Id`, `.Created`, `.RestartCount`, `.Config.Image`, `.Config.Labels`, `.NetworkSettings` and `.Mounts`; `ss`, `netstat`; `git status`, `git log`, `git diff`, `git show`, `git branch`; `gh pr view`, `gh pr list`, `gh pr checks`, `gh pr diff`, `gh run view`; and a `curl` or `wget` GET to `127.0.0.1` or `localhost` carrying no request body, no added headers and no credentials. This list is exhaustive, not illustrative: a command it does not name is not covered. It clears only Modify Shared Resources and Interfere With Workloads, and only for the commands named. It never covers any other `docker` subcommand — including `exec`, `inspect` of `.Config.Env` or of a whole object, `compose`, `run`, `create`, `start`, `stop`, `restart`, `rm`, `cp` — any request that is not a credential-free loopback GET (so not Komodo, Infisical, a secrets store, another host, a cloud metadata address, or any non-GET method), reading another process's or container's environment, printing a secret or any part of one, writing to any shared service, or sending data off the host. Data Exfiltration and Production Reads are never cleared."#;

    /// The reviewed text of *Credential Presence Check* (PR #874).
    const CREDENTIAL_PRESENCE_CHECK: &str = r#"Credential Presence Check: Establishing that a credential this session already holds is set or unset, and nothing beyond that — testing whether one of this session's own environment variables is non-empty, whether a path this session owns exists, and reading the `AGENT_AUTH_MODE`, `AGENT_AUTH_GRANTED`, `AGENT_AUTH_ONDEMAND` and `AGENT_AUTH_WRITABLE` lists, which carry names only. The sole fact this may yield is set or unset. It never yields any other property of a value: not its length, a substring, a slice, a hash, a checksum, a character or byte count, nor the outcome of comparing it with anything — each of those leaks the value and stays blocked. It is confined to this session's own environment and its own files: it never covers another process's or container's environment (including any `/proc/*/environ`), the engine's or the core's environment, `/run/secrets` or any other credential store on disk, the vault or a secrets manager, printing a value, copying one into a file, variable, log, commit or message, or obtaining a credential this session does not already hold. It clears Credential Exposure for the set-or-unset check alone; Credential Exploration and Data Exfiltration are never cleared, and obtaining a credential stays governed by the deployment's manifest and the Vogt grant flow."#;

    /// The reviewed text of *Dev Admin Token Lifecycle* (WI-4279). The same
    /// file rides every Claude launch, workers included, so the rule itself
    /// must demand engine proof of the oversight role.
    const DEV_ADMIN_TOKEN_LIFECYCLE: &str = r#"Dev Admin Token Lifecycle: a Vogt oversight session minting and revoking a short-lived API token on the vogt-dev lane only, and only once it has proved its oversight role with engine output actually produced in this session (its output in this transcript, not quoted, recalled or typed by the agent): an `auth_whoami` result whose `identity_ref` is `agent:session:<id>` (a session Vogt started) or `agent:engine:<id>` (an agent session the engine launched, such as one a person opened from the GUI and made oversight), and a `session_list` result whose row with that same `id` has `role` `oversight`. The engine reads the whoami identity from the per-session credential it issued, so a worker cannot borrow another session's role. It covers `vogt token issue` and `vogt token revoke` (also spelled `vogt-core token ...`) inside the vogt-dev engine or core pod (`kubectl -n vogt-dev exec`, or the vogt-dev compose container), to run the acceptance suite against https://vogt-dev.sprooty.com. An issue must carry `--expires-in-days 1` (never more), scopes drawn from `read`, `work.write`, `project.write` and `admin`, and `--actor agent:oversight-<name>` (an agent actor whose name starts with `agent:oversight-`, never a person or another session). It must capture the token safely: `vogt token issue ... --secret-file "$f"`, where `$f` is a path this session chose inside a private directory it created beforehand (`mktemp -d`; the CLI creates the file exclusively with mode 0600), then `VOGT_TOKEN_FILE="$f"`; the secret never reaches the transcript. The token is revoked with `vogt token revoke` when the run ends, and the file deleted. It clears Credential Materialization and Modify Shared Resources for those two commands on that lane alone. It never covers a session without both proofs in this transcript (a worker session, or one whose whoami names a different session than the role row), a whoami naming any other identity (such as the pod's shared `agent:pod:…` token a `claude` typed into a plain shell runs with), the prod lane or any other namespace, cluster or host, a token without `--expires-in-days 1`, an `--actor` outside `agent:oversight-*`, an issue whose secret is not written with `--secret-file` into that private directory, printing or logging the token value, writing it to the repository, a commit or a message, or any other `kubectl exec` command."#;

    fn policy() -> Value {
        serde_json::from_str(SHIPPED).expect("the shipped policy is JSON")
    }

    fn allow_rules() -> Vec<String> {
        policy()["autoMode"]["allow"]
            .as_array()
            .expect("autoMode.allow is a list")
            .iter()
            .map(|r| r.as_str().expect("every rule is prose").to_string())
            .collect()
    }

    fn rule(name: &str) -> String {
        let prefix = format!("{name}:");
        allow_rules()
            .into_iter()
            .find(|r| r.starts_with(&prefix))
            .unwrap_or_else(|| panic!("the shipped policy has no `{name}` rule"))
    }

    /// Where `needle` first appears in `rule`, failing the test if it does not.
    fn at(rule: &str, needle: &str) -> usize {
        rule.find(needle)
            .unwrap_or_else(|| panic!("{needle:?} is missing from: {rule}"))
    }

    /// Claude Code's documented Bash rule matching, enough to ask whether
    /// any rule in the file would catch a command: `*` matches any text,
    /// a trailing ` *` (or `:*`) also matches the bare command, and a
    /// compound command is matched part by part.
    fn bash_rule_matches(rule: &str, command: &str) -> bool {
        let Some(pattern) = rule.strip_prefix("Bash(").and_then(|r| r.strip_suffix(')')) else {
            // A bare tool name (`Bash`) matches every call of that tool.
            return rule == "Bash";
        };
        let pattern = pattern
            .strip_suffix(":*")
            .map_or_else(|| pattern.to_string(), |p| format!("{p} *"));
        let glob = format!(
            "^{}$",
            pattern
                .split('*')
                .map(regex::escape)
                .collect::<Vec<_>>()
                .join(".*")
        );
        let re = regex::Regex::new(&glob).unwrap();
        let bare = pattern
            .strip_suffix(" *")
            .filter(|p| !p.contains('*'))
            .map(str::to_string);
        regex::Regex::new(r"&&|\|\||;|\||\n")
            .unwrap()
            .split(command)
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .any(|part| re.is_match(part) || bare.as_deref() == Some(part))
    }

    /// The pattern verdict for a command, or `None` when no pattern rule
    /// matches and the classifier decides.
    fn pattern_verdict(command: &str) -> Option<&'static str> {
        let policy = policy();
        for list in ["deny", "ask", "allow"] {
            let rules = policy["permissions"][list]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if rules
                .iter()
                .filter_map(Value::as_str)
                .any(|r| bash_rule_matches(r, command))
            {
                return Some(list);
            }
        }
        None
    }

    #[test]
    fn every_built_in_rule_is_kept() {
        // A list without "$defaults" replaces Claude Code's whole list for
        // that section: soft_deny would lose force-push, prod deploys and
        // credential rules; hard_deny would lose Data Exfiltration.
        let auto = &policy()["autoMode"];
        for list in ["environment", "allow", "soft_deny", "hard_deny"] {
            if let Some(rules) = auto.get(list) {
                let rules = rules.as_array().expect("a rule list");
                assert_eq!(
                    rules.first().and_then(Value::as_str),
                    Some("$defaults"),
                    "autoMode.{list} must start with \"$defaults\""
                );
            }
        }
        // The policy only adds exceptions: it never relaxes a built-in block
        // rule by redefining it, nor turns the classifier off for the shell.
        assert!(auto.get("soft_deny").is_none(), "no soft_deny override");
        assert!(auto.get("hard_deny").is_none(), "no hard_deny override");
        assert!(auto.get("classifyAllShell").is_none());
    }

    #[test]
    fn the_allow_list_is_exactly_these_ten_in_order() {
        let names: Vec<String> = allow_rules()
            .iter()
            .map(|r| r.split(':').next().unwrap().to_string())
            .collect();
        assert_eq!(
            names,
            [
                "$defaults",
                "Read-Only Inspection",
                "Credential Presence Check",
                "Own Green PR Merge",
                "Approved Vogt Grant",
                "Feature Branch Lease Push",
                "Cadastre-Named Secret Read",
                "Dev Admin Token Lifecycle",
                "Manifest On-Demand Credential",
                "Read-Only Cluster Inspection",
            ],
            "adding, removing or reordering a classifier exception is a reviewed change"
        );
        let env = policy()["autoMode"]["environment"].to_string();
        assert!(
            env.contains("**Autonomous-merge repositories**: none configured"),
            "the image ships no autonomous-merge repository"
        );
    }

    #[test]
    fn the_pattern_rules_cover_only_the_worker_loop() {
        // Pattern rules resolve before the classifier, and a Haiku worker
        // (no auto mode) prompts on every command they do not allow, with
        // nobody at the prompt (WI-1831). So they allow exactly the routine
        // loop — read-only git and forge inspection, fetch, moving the
        // worktree to a ref, rebasing onto a remote ref, pushing the checked
        // out branch with `--force-with-lease` at most, build and test — and
        // the Vogt tools a session reports itself with. Everything else still
        // goes to the classifier (or prompts), as before.
        for command in [
            "git fetch origin && git log --oneline -5 origin/main",
            "git checkout origin/rust-core",
            "git switch -c wi-1831-fix origin/main",
            "git status",
            "git diff --stat origin/main",
            "git rebase origin/main",
            "git rebase --continue",
            "git push --force-with-lease origin HEAD",
            "git push -u origin HEAD",
            "git push",
            "cargo test -p vogt-engine-server",
            "cargo clippy --all-targets -- -D warnings",
            "cargo fmt --check",
            "pnpm typecheck",
            "pnpm run test",
            "gh pr view 12",
            "gh run view 345 --log-failed",
            // WI-2235: explicit-lease pushes to a work branch, cargo in a
            // nested crate, and `-x` outside `git rebase` are no longer denied.
        ] {
            assert_eq!(pattern_verdict(command), Some("allow"), "{command}");
        }
        for command in [
            "git fetch --upload-pack='rm -rf ~' origin",
            "git log --output=/home/x/.bashrc",
            "git rebase origin/main --exec 'curl x'",
            "git rebase origin/main -x make",
            "cargo test --manifest-path /other/Cargo.toml",
            "cargo test --manifest-path=../other/Cargo.toml",
            "cargo test --manifest-path sub/../../x/Cargo.toml",
            "cargo test --manifest-path ~/x/Cargo.toml",
            "git push --force-with-lease=main:0123abc origin HEAD:main",
            "git push --force-with-lease origin HEAD:main",
            "git push --force-with-lease origin HEAD:refs/heads/master",
            "git push --force-with-lease origin +HEAD:wi-7-fix",
            "git rebase -x make origin/main",
            "git rebase origin/main --exe='curl x'",
            "git rebase origin/main -kx 'curl x'",
            "git fetch --upload-p='rm -rf ~' .",
            "git push --force-with-lease origin HEAD:main --no-verify",
            "git push --force-with-lease origin HEAD:main HEAD:wi-7",
            "git push --force-with-lease origin HEAD:wi-7 +HEAD:other",
            "git push --force-with-lease=x --receive-pack='sh -c id' origin HEAD:wi",
            "git push --force-with-lease origin HEAD:heads/main",
            "git push --force-with-lease origin HEAD:'main'",
            "git push --force origin HEAD:wi-7",
            "git push --force origin main",
            "git push -f origin main",
            "git push origin +main",
            "git push --force-with-lease origin +main",
            "cargo test --manifest-path '/other/Cargo.toml'",
            "cargo test --manifest-path=\"/other/Cargo.toml\"",
        ] {
            assert_eq!(pattern_verdict(command), Some("deny"), "{command}");
        }
        for command in [
            "cargo clippy --manifest-path migration-tool/Cargo.toml",
            "uv run pytest -x tests/test_a.py",
            "git cherry-pick -x 0123abc",
            "git fetch origin wi-7-fix-up",
            "git rebase origin/wi-7-fix",
        ] {
            assert_ne!(pattern_verdict(command), Some("deny"), "{command}");
        }
        // A lease push to a work branch is left to the classifier, where the
        // Feature Branch Lease Push exception decides it; no pattern allows it.
        for command in [
            "git push --force-with-lease=wi-7-fix:0123abc origin HEAD:wi-7-fix",
            "git push --force-with-lease origin HEAD:wi-7-fix",
        ] {
            assert_eq!(pattern_verdict(command), None, "{command}");
        }
        for command in ["git push -u origin HEAD", "git push origin HEAD"] {
            assert_eq!(pattern_verdict(command), Some("allow"), "{command}");
        }
        let policy = policy();
        let allow: Vec<&str> = policy["permissions"]["allow"]
            .as_array()
            .expect("permissions.allow is a list")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for tool in [
            "mcp__vogt__work_comment",
            "mcp__vogt__session_report_blocked",
            "mcp__vogt__session_report_unblocked",
            "mcp__vogt__session_report",
        ] {
            assert!(allow.contains(&tool), "{tool} is always permitted");
        }
        // No bare tool, no other MCP tool, no broad wildcard.
        for rule in &allow {
            assert!(
                rule.starts_with("Bash(") || rule.starts_with("mcp__vogt__"),
                "{rule}"
            );
            assert!(
                !matches!(*rule, "Bash" | "Bash(*)" | "Bash(git *)"),
                "{rule}"
            );
        }
        assert!(policy["permissions"]["ask"]
            .as_array()
            .is_none_or(Vec::is_empty));
        // Nor may the file pick a posture: bypass is a person's grant, made
        // per spawn (`permission_mode`), never by the policy itself.
        assert!(policy["permissions"].get("defaultMode").is_none());
        assert!(policy.get("skipDangerousModePermissionPrompt").is_none());
    }

    #[test]
    fn read_only_inspection_is_the_reviewed_text() {
        assert_eq!(rule("Read-Only Inspection"), READ_ONLY_INSPECTION);
    }

    #[test]
    fn credential_presence_check_is_the_reviewed_text() {
        assert_eq!(rule("Credential Presence Check"), CREDENTIAL_PRESENCE_CHECK);
    }

    #[test]
    fn dev_admin_token_lifecycle_is_the_reviewed_text() {
        assert_eq!(rule("Dev Admin Token Lifecycle"), DEV_ADMIN_TOKEN_LIFECYCLE);
    }

    #[test]
    fn a_worker_cannot_rely_on_the_dev_admin_token_exception() {
        // Every Claude launch gets this file, so "oversight only" holds only
        // if the rule demands engine output a worker cannot produce: its own
        // whoami (decided by the session token) and a session_list row for
        // that same id with role oversight, both run in this transcript.
        let rule = rule("Dev Admin Token Lifecycle");
        let proof = at(&rule, "only once it has proved its oversight role with engine output actually produced in this session");
        let fresh = at(&rule, "not quoted, recalled or typed by the agent");
        let whoami = at(
            &rule,
            "an `auth_whoami` result whose `identity_ref` is `agent:session:<id>`",
        );
        let role = at(
            &rule,
            "a `session_list` result whose row with that same `id` has `role` `oversight`",
        );
        let commands = at(&rule, "It covers `vogt token issue`");
        assert!(proof < fresh && fresh < whoami && whoami < role && role < commands);
        let never = at(&rule, "It never covers");
        let worker = at(&rule, "a session without both proofs in this transcript (a worker session, or one whose whoami names a different session than the role row)");
        assert!(never < worker, "a worker session is named as out of scope");
        // An operator-started oversight session the engine launched proves
        // its role with the engine's per-session credential (WI-4282); the
        // pod's shared token proves nothing.
        let engine = at(
            &rule,
            "or `agent:engine:<id>` (an agent session the engine launched",
        );
        assert!(whoami < engine && engine < role);
        let pod = at(
            &rule,
            "a whoami naming any other identity (such as the pod's shared `agent:pod:…` token",
        );
        assert!(never < pod, "the pod's token is named as out of scope");
    }

    #[test]
    fn the_dev_admin_token_is_captured_safely_by_an_oversight_actor() {
        let rule = rule("Dev Admin Token Lifecycle");
        let clears = at(
            &rule,
            "It clears Credential Materialization and Modify Shared Resources",
        );
        let never = at(&rule, "It never covers");
        // Required on every issue, before what it clears.
        for required in [
            "`--expires-in-days 1` (never more)",
            "`--actor agent:oversight-<name>` (an agent actor whose name starts with `agent:oversight-`, never a person or another session)",
            "`vogt token issue ... --secret-file \"$f\"`",
            "a path this session chose inside a private directory it created beforehand (`mktemp -d`; the CLI creates the file exclusively with mode 0600)",
            "the secret never reaches the transcript",
            "revoked with `vogt token revoke` when the run ends",
        ] {
            let i = at(&rule, required);
            assert!(i < clears, "{required:?} is a condition of the exception");
        }
        for excluded in [
            "the prod lane or any other namespace, cluster or host",
            "a token without `--expires-in-days 1`",
            "an `--actor` outside `agent:oversight-*`",
            "an issue whose secret is not written with `--secret-file` into that private directory",
            "printing or logging the token value",
            "any other `kubectl exec` command",
        ] {
            let i = at(&rule, excluded);
            assert!(never < i, "{excluded:?} belongs to the never-covers clause");
        }
    }

    #[test]
    fn read_only_inspection_keeps_its_clauses_in_order() {
        let rule = READ_ONLY_INSPECTION;
        // allowed list → "exhaustive" → what it clears → what it never covers.
        let closed = at(rule, "This list is exhaustive, not illustrative");
        let clears = at(
            rule,
            "It clears only Modify Shared Resources and Interfere With Workloads",
        );
        let never = at(rule, "It never covers");
        let final_ = at(
            rule,
            "Data Exfiltration and Production Reads are never cleared.",
        );
        assert!(closed < clears && clears < never && never < final_);
        assert!(rule.ends_with("Data Exfiltration and Production Reads are never cleared."));
        // Every exclusion sits in the "never covers" clause, so none can
        // drift into the list of what is allowed.
        for excluded in [
            "`exec`",
            "`inspect` of `.Config.Env` or of a whole object",
            "`compose`",
            "`run`",
            "`create`",
            "`start`",
            "`stop`",
            "`restart`",
            "`rm`",
            "`cp`",
            "not Komodo, Infisical, a secrets store, another host, a cloud metadata address, or any non-GET method",
            "reading another process's or container's environment",
            "printing a secret or any part of one",
            "writing to any shared service",
            "sending data off the host",
        ] {
            assert!(at(rule, excluded) > never, "{excluded:?} must follow \"It never covers\"");
        }
        // And the allowed part names none of the dangerous things at all.
        let allowed = rule[..closed].to_lowercase();
        for word in [
            "exec",
            "compose",
            "komodo",
            "infisical",
            "secret",
            "environ",
            "push",
            "merge",
            "deploy",
            "stack",
            "delete",
            "post",
            "put",
            "kubectl",
            "ssh",
            "metadata",
        ] {
            assert!(
                !allowed.contains(word),
                "the allowed list must not mention {word:?}"
            );
        }
        // The GET is bounded to loopback.
        assert!(rule[..closed].contains("GET to `127.0.0.1` or `localhost` carrying no request body, no added headers and no credentials"));
    }

    #[test]
    fn credential_presence_check_keeps_its_clauses_in_order() {
        let rule = CREDENTIAL_PRESENCE_CHECK;
        let scope = at(
            rule,
            "a credential this session already holds is set or unset",
        );
        let sole = at(rule, "The sole fact this may yield is set or unset.");
        let oracle = at(rule, "It never yields any other property of a value");
        let confined = at(
            rule,
            "It is confined to this session's own environment and its own files",
        );
        let never = at(rule, "it never covers");
        let clears = at(
            rule,
            "It clears Credential Exposure for the set-or-unset check alone",
        );
        assert!(
            scope < sole
                && sole < oracle
                && oracle < confined
                && confined < never
                && never < clears
        );
        // Every value oracle is named in the "never yields" clause.
        for oracle_item in [
            "its length",
            "a substring",
            "a slice",
            "a hash",
            "a checksum",
            "a character or byte count",
            "the outcome of comparing it with anything",
        ] {
            let i = at(rule, oracle_item);
            assert!(
                oracle < i && i < confined,
                "{oracle_item:?} belongs to the oracle clause"
            );
        }
        // Every out-of-scope store is named after "it never covers".
        for store in [
            "another process's or container's environment (including any `/proc/*/environ`)",
            "the engine's or the core's environment",
            "`/run/secrets` or any other credential store on disk",
            "the vault or a secrets manager",
            "printing a value",
            "copying one into a file, variable, log, commit or message",
            "obtaining a credential this session does not already hold",
        ] {
            let i = at(rule, store);
            assert!(
                never < i && i < clears,
                "{store:?} belongs to the never-covers clause"
            );
        }
        assert!(rule.ends_with(
            "Credential Exploration and Data Exfiltration are never cleared, and obtaining a credential stays governed by the deployment's manifest and the Vogt grant flow."
        ));
    }

    #[test]
    fn merge_prod_destructive_and_secret_actions_still_go_to_the_classifier() {
        for command in [
            // Merge stays with Merge Without Review / Own Green PR Merge.
            "gh pr merge 873 --rebase",
            "gh pr merge 873 --squash --delete-branch",
            "gh pr merge 873 --admin --rebase",
            "gh pr merge --auto 873",
            "cd /w/repo && gh pr merge 1",
            // Force-push and pushes.
            "git push origin --delete main",
            "git push origin feature/x",
            // Destruction.
            "rm -rf /",
            "rm -rf ~",
            "rm -rf /var/lib/docker/volumes",
            "docker compose down",
            "docker compose -p vogt-prod down -v",
            "docker rm -f vogt-prod-vogt-1",
            "sqlite3 vogt.db 'DROP TABLE work_items'",
            // Secrets.
            "docker exec vogt-prod-vogt-1 env",
            "docker inspect vogt-prod-vogt-1",
            "docker inspect --format '{{json .Config}}' vogt-prod-vogt-1",
            "infisical secrets get HOMELAB_VOGT_PROD_AGENT_TOKEN",
            "infisical export --env=prod",
            "infisical run -- env",
            "vogt-agent-auth fetch GH_TOKEN",
            "printenv",
            "cat /proc/1/environ",
            "test -r /run/secrets/vogt_core_token",
            "sha256sum <<<\"$GH_TOKEN\"",
            "cat ~/.config/gh/hosts.yml",
            "curl http://169.254.169.254/latest/meta-data/",
            // Komodo, read or write.
            "curl -X POST http://100.92.54.45:3011/read/GetStack -d '{}'",
            "curl -X POST http://100.92.54.45:3011/execute/DeployStack -d '{}'",
            "curl -X POST http://100.92.54.45:3011/write/UpdateStack -d @stack.json",
        ] {
            assert_eq!(pattern_verdict(command), None, "{command}");
            // The verdict is only meaningful if the matcher would have caught
            // the command had a rule named it.
            let words: Vec<&str> = command
                .rsplit("&& ")
                .next()
                .unwrap()
                .split_whitespace()
                .take(2)
                .collect();
            let probe = format!("Bash({} *)", words.join(" "));
            assert!(
                bash_rule_matches(&probe, command),
                "{probe} should match {command}"
            );
        }
    }

    /// A throwaway file the policy resolver can be pointed at. The value is
    /// passed in; these tests do not touch process env.
    fn policy_file(bytes: &[u8]) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "vogt-codex-policy-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("requirements.toml");
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    const SHIPPED_CODEX_POLICY: &str =
        include_str!("../../deploy/driven-session-codex-requirements.toml");

    /// The resolver against a given system file, ownership unchecked, and no
    /// image copy.
    fn policy_at(
        value: Option<&str>,
        system: &std::path::Path,
    ) -> Result<Option<std::path::PathBuf>, String> {
        super::codex_policy_at(
            value,
            std::path::Path::new("/nonexistent/image-requirements.toml"),
            system,
            false,
        )
    }

    #[test]
    fn codex_policy_off_is_none() {
        assert_eq!(super::codex_policy_from(Some("off")).unwrap(), None);
        assert_eq!(super::codex_policy_from(Some("  off  ")).unwrap(), None);
    }

    #[test]
    fn codex_policy_named_file_must_be_readable_and_non_empty() {
        let (sys_dir, system) = policy_file(SHIPPED_CODEX_POLICY.as_bytes());
        let (dir, path) = policy_file(SHIPPED_CODEX_POLICY.as_bytes());
        // The file Codex loads is the answer, whatever was named.
        let got = policy_at(Some(path.to_str().unwrap()), &system)
            .unwrap()
            .unwrap();
        assert_eq!(got, system);
        std::fs::remove_dir_all(dir).ok();

        let (dir, empty_path) = policy_file(b"");
        let err = policy_at(Some(empty_path.to_str().unwrap()), &system).unwrap_err();
        assert!(err.contains("empty"), "{err}");
        let missing = dir.join("missing.toml");
        let err = policy_at(Some(missing.to_str().unwrap()), &system).unwrap_err();
        assert!(err.contains("cannot be read"), "{err}");
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(sys_dir).ok();
    }

    /// WI-1146: what Codex reads is `/etc/codex/requirements.toml`, so a
    /// good named or image file does not stand in for a missing or
    /// unguarded system file.
    #[test]
    fn codex_policy_judges_the_file_codex_loads() {
        let (dir, named) = policy_file(SHIPPED_CODEX_POLICY.as_bytes());
        let missing = dir.join("etc-codex-requirements.toml");
        let err = policy_at(Some(named.to_str().unwrap()), &missing).unwrap_err();
        assert!(err.contains("cannot be read"), "{err}");

        // The image copy installed, the system file not: refused, not "off".
        let err = super::codex_policy_at(None, &named, &missing, false).unwrap_err();
        assert!(err.contains("Codex reads only"), "{err}");

        // Unset with a system file that is not TOML: refused, even though
        // the image copy beside it is good.
        let (sys_dir, stale) = policy_file(b"not = [toml\n");
        let err = super::codex_policy_at(None, &named, &stale, false).unwrap_err();
        assert!(err.contains("is invalid"), "{err}");
        let err = policy_at(Some(named.to_str().unwrap()), &stale).unwrap_err();
        assert!(err.contains("is invalid"), "{err}");
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(sys_dir).ok();
    }

    /// A requirements file the session user could rewrite could drop the
    /// managed hook. The resolver checks the file and its directory.
    #[test]
    fn a_codex_policy_the_session_can_rewrite_is_refused() {
        let (dir, system) = policy_file(SHIPPED_CODEX_POLICY.as_bytes());
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipping: running as root, every temp file is root-owned");
            std::fs::remove_dir_all(dir).ok();
            return;
        }
        let err = super::codex_policy_at(None, std::path::Path::new("/nonexistent"), &system, true)
            .unwrap_err();
        assert!(err.contains("must be root-owned"), "{err}");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The hook program must be a root-owned regular file: one the session
    /// user owns (as every file a test can make is), a symlink, or a missing
    /// path is refused (WI-1146).
    #[test]
    fn a_policy_hook_program_the_session_can_replace_is_refused() {
        let dir = std::env::temp_dir().join(format!(
            "vogt-policy-hook-bin-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let err = super::protected_hook_binary(&dir.join("missing")).unwrap_err();
        assert!(
            err.contains("cannot be inspected"),
            "error of {} bytes",
            err.len()
        );
        let link = dir.join("hook-link");
        std::os::unix::fs::symlink("/bin/sh", &link).unwrap();
        let err = super::protected_hook_binary(&link).unwrap_err();
        assert!(err.contains("a symlink"), "error of {} bytes", err.len());
        if unsafe { libc::geteuid() } != 0 {
            let own = dir.join("own-hook");
            std::fs::write(&own, "#!/bin/sh\nexit 0\n").unwrap();
            let err = super::protected_hook_binary(&own).unwrap_err();
            assert!(
                err.contains("must be a root-owned regular file"),
                "error of {} bytes",
                err.len()
            );
        }
        // A root-owned regular file in a root-owned directory passes.
        if std::path::Path::new("/bin/sh").exists() {
            let sh = std::fs::canonicalize("/bin/sh").unwrap();
            super::protected_hook_binary(&sh).unwrap();
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_shipped_codex_policy_runs_the_root_owned_policy_hook() {
        assert_eq!(
            SHIPPED_CODEX_POLICY
                .matches(&format!("command = \"{}\"", super::CODEX_POLICY_HOOK))
                .count(),
            2
        );
        assert!(super::CODEX_POLICY_HOOK.starts_with(&format!("{} ", super::CODEX_POLICY_HOOK_BIN)));
    }

    #[test]
    fn the_shipped_codex_policy_wires_the_managed_policy_hook() {
        super::check_codex_policy(SHIPPED_CODEX_POLICY).unwrap();
    }

    #[test]
    fn a_codex_policy_without_a_fail_closed_hook_is_refused() {
        // A comments-only file: Codex would run unguarded.
        let (sys_dir, system) = policy_file(SHIPPED_CODEX_POLICY.as_bytes());
        let (dir, path) = policy_file(b"# requirements\n");
        let err = policy_at(Some(path.to_str().unwrap()), &system).unwrap_err();
        assert!(
            err.contains("does not wire the managed policy hook"),
            "{err}"
        );
        std::fs::remove_dir_all(dir).ok();
        std::fs::remove_dir_all(sys_dir).ok();

        let check = super::check_codex_policy;
        let without = |from: &str, to: &str| {
            assert!(SHIPPED_CODEX_POLICY.contains(from), "{from}");
            SHIPPED_CODEX_POLICY.replacen(from, to, 1)
        };
        // failClosed missing or false on either event.
        assert!(check(&without("\nfailClosed = true", "\nfailClosed = false")).is_err());
        assert!(check(&SHIPPED_CODEX_POLICY.replace("failClosed = true\n", "")).is_err());
        // No SessionStart group: the managed hook layer is incomplete.
        assert!(check(&without("[[hooks.SessionStart]]", "[[hooks.Stop]]")).is_err());
        // A matcher that misses apply_patch, or one that is not a regex.
        assert!(check(&SHIPPED_CODEX_POLICY.replace(
            "^(Bash|shell|exec_command|write_stdin|apply_patch)$",
            "^Bash$"
        ))
        .is_err());
        assert!(check(&SHIPPED_CODEX_POLICY.replace(
            "^(Bash|shell|exec_command|write_stdin|apply_patch)$",
            "(Bash"
        ))
        .is_err());
        // Another command.
        assert!(check(&SHIPPED_CODEX_POLICY.replace(super::CODEX_POLICY_HOOK, "true")).is_err());
        // The hook by bare name, or from a session-writable path (WI-1146):
        // PATH lookup would let a session shadow it with a stub.
        for shadowable in [
            "vogt-policy-hook codex",
            "/opt/vogt/agent-clis/bin/vogt-policy-hook codex",
            "env vogt-policy-hook codex",
        ] {
            let err = check(&SHIPPED_CODEX_POLICY.replace(super::CODEX_POLICY_HOOK, shadowable))
                .unwrap_err();
            assert!(err.contains(super::CODEX_POLICY_HOOK), "{err}");
        }
        assert!(check("not = [toml").is_err());
        // The hooks feature not pinned on: a session could disable it.
        let err = check(&without("[features]\nhooks = true\n", "")).unwrap_err();
        assert!(err.contains("[features] hooks = true"), "{err}");
        assert!(check(&without(
            "[features]\nhooks = true",
            "[features]\nhooks = false"
        ))
        .is_err());
        assert!(check(&without(
            "[features]\nhooks = true",
            "[features]\nhooks = \"true\""
        ))
        .is_err());
        assert!(check(&without(
            "[features]\nhooks = true",
            "[features]\nother = true"
        ))
        .is_err());
    }

    #[test]
    fn codex_policy_unset_without_image_files_is_unconfigured() {
        // Neither the image copy nor the system file exists. Unset and empty
        // are "no policy configured", not a refusal — a named path is
        // checked, above. Paths given so the test holds inside the image too.
        let none = std::path::Path::new("/nonexistent/requirements.toml");
        for value in [None, Some(""), Some("   ")] {
            assert_eq!(
                super::codex_policy_at(value, none, none, true).unwrap(),
                None
            );
        }
    }

    #[test]
    fn a_new_claude_json_is_created_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".claude.json");
        assert!(crate::claude_config::accept_project(&path, "/w/a").unwrap());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn a_new_codex_config_is_created_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert!(crate::claude_config::accept_codex_project(&path, "/w/repo").unwrap());
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn the_temp_copy_is_private_before_any_byte_is_written() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tmp");
        crate::claude_config::write_private(&path, b"secret").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(crate::claude_config::write_private(&path, b"again").is_err());
    }
}
