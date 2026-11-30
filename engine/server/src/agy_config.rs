//! Pre-answered first-run dialogs for the Antigravity CLI (`agy`, WI-4965).
//!
//! agy asks, on a fresh profile, for a colour scheme, a security notice and
//! an "Auto is default" tip (all covered by its onboarding flags), and then,
//! per folder, whether to trust the workspace. A driven session would sit at
//! those modals, so they are answered before the CLI starts, as
//! `claude_config` does for Claude Code. The layout is the one the WI-4933
//! spike recorded and `deploy/agy-profile.sh prepare` writes:
//!
//! - `$HOME/.gemini/antigravity-cli/cache/onboarding.json`:
//!   `onboardingComplete`, `consumerOnboardingComplete` set to `true`;
//! - `$HOME/.gemini/antigravity-cli/settings.json`: the folder appended to
//!   `trustedWorkspaces`, and one `mcp(<server>/*)` rule per engine MCP
//!   server (vogt, cadastre, the project's `mcp_extra`) appended to
//!   `permissions.allow`, so auto mode does not stop at "Allow calling this
//!   tool?". Only servers registered in `$HOME/.gemini/config/mcp_config.json`
//!   get a rule; no command, file or URL rule is ever added.
//!
//! Every other key is kept. A file that is not a JSON object is left alone,
//! not repaired. The login token is never read or written here.

use std::path::{Path, PathBuf};

/// agy's state directory under a profile's `HOME`.
pub const STATE_REL: &str = ".gemini/antigravity-cli";

const ONBOARDING_KEYS: &[&str] = &["onboardingComplete", "consumerOnboardingComplete"];

/// agy's state directory for a session with `env`, falling back to `home`
/// (the engine's own `HOME`) when the session does not set one.
pub fn state_dir(env: &[(String, String)], home: Option<&Path>) -> Option<PathBuf> {
    env.iter()
        .rev()
        .find(|(k, _)| k == "HOME")
        .map(|(_, v)| PathBuf::from(v))
        .or_else(|| home.map(Path::to_path_buf))
        .map(|home| home.join(STATE_REL))
}

/// Mark onboarding complete in the parsed `onboarding.json`. `false` when
/// nothing needed writing or the value is not an object.
pub fn complete_onboarding(value: &mut serde_json::Value) -> bool {
    let Some(root) = value.as_object_mut() else {
        return false;
    };
    let mut changed = false;
    for key in ONBOARDING_KEYS {
        if root.get(*key) != Some(&serde_json::Value::Bool(true)) {
            root.insert((*key).to_string(), serde_json::Value::Bool(true));
            changed = true;
        }
    }
    changed
}

/// Add `cwd` to `trustedWorkspaces` in the parsed `settings.json`. `false`
/// when it was already there, or the file is not shaped as agy writes it.
pub fn trust_workspace(value: &mut serde_json::Value, cwd: &str) -> bool {
    let Some(root) = value.as_object_mut() else {
        return false;
    };
    let list = root
        .entry("trustedWorkspaces")
        .or_insert_with(|| serde_json::json!([]));
    let Some(list) = list.as_array_mut() else {
        return false;
    };
    if list.iter().any(|v| v.as_str() == Some(cwd)) {
        return false;
    }
    list.push(serde_json::Value::String(cwd.to_string()));
    true
}

/// agy's allow rule for every tool of MCP server `server`.
pub fn mcp_rule(server: &str) -> String {
    format!("mcp({server}/*)")
}

/// Append an [`mcp_rule`] for each of `servers` to `permissions.allow` in the
/// parsed `settings.json`, keeping every other rule. `false` when nothing was
/// added or the file is not shaped as agy writes it.
pub fn allow_mcp_servers(value: &mut serde_json::Value, servers: &[String]) -> bool {
    if servers.is_empty() {
        return false;
    }
    let Some(root) = value.as_object_mut() else {
        return false;
    };
    let Some(permissions) = root
        .entry("permissions")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
    else {
        return false;
    };
    let Some(allow) = permissions
        .entry("allow")
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
    else {
        return false;
    };
    let mut changed = false;
    for rule in servers.iter().map(|s| mcp_rule(s)) {
        if !allow.iter().any(|v| v.as_str() == Some(rule.as_str())) {
            allow.push(serde_json::Value::String(rule));
            changed = true;
        }
    }
    changed
}

/// Of `wanted`, the servers agy has registered in the `mcp_config.json`
/// beside its state directory `state`, in `wanted`'s order.
pub fn registered(state: &Path, wanted: &[String]) -> Vec<String> {
    let config: Option<serde_json::Value> = state
        .parent()
        .map(|gemini| gemini.join("config").join("mcp_config.json"))
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice(&b).ok());
    let Some(servers) = config
        .as_ref()
        .and_then(|c| c.get("mcpServers"))
        .and_then(|s| s.as_object())
    else {
        return Vec::new();
    };
    wanted
        .iter()
        .filter(|n| servers.contains_key(n.as_str()))
        .cloned()
        .collect()
}

/// Apply `edit` to the JSON file at `path`, creating it (mode 0600) when it
/// is missing. `Ok(false)` when nothing changed or the file is not JSON.
fn edit_json(
    path: &Path,
    edit: impl FnOnce(&mut serde_json::Value) -> bool,
) -> std::io::Result<bool> {
    let mut value: serde_json::Value = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(value) => value,
            Err(_) => return Ok(false),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(e),
    };
    if !edit(&mut value) {
        return Ok(false);
    }
    let body = serde_json::to_vec_pretty(&value).map_err(std::io::Error::other)?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".vogt-{}.tmp", uuid::Uuid::new_v4()));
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

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options.open(path)?.write_all(bytes)
}

/// Seed the agy state directory `state` so that neither the onboarding pages
/// nor the trust prompt for `cwd` is shown, and no tool of `mcp_servers`
/// asks for approval.
pub fn seed(state: &Path, cwd: &str, mcp_servers: &[String]) -> std::io::Result<()> {
    edit_json(
        &state.join("cache").join("onboarding.json"),
        complete_onboarding,
    )?;
    edit_json(&state.join("settings.json"), |v| {
        // Both edits run; either one is a reason to write.
        trust_workspace(v, cwd) | allow_mcp_servers(v, mcp_servers)
    })?;
    Ok(())
}

/// [`seed`] for an agy session about to start in `cwd` with the engine MCP
/// servers `wanted` (vogt, cadastre, `mcp_extra`), logging rather than
/// failing: the session starts either way.
pub fn prepare(env: &[(String, String)], cwd: &str, wanted: &[String]) {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let Some(state) = state_dir(env, home.as_deref()) else {
        return;
    };
    let servers = registered(&state, wanted);
    if let Err(e) = seed(&state, cwd, &servers) {
        tracing::info!(path = %state.display(), error = %e, "could not pre-answer agy's first-run dialogs; it may ask");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_profile_is_seeded_and_a_second_seed_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        seed(dir.path(), "/work/a", &[]).unwrap();
        let onboarding: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("cache/onboarding.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(onboarding["onboardingComplete"], true);
        assert_eq!(onboarding["consumerOnboardingComplete"], true);
        seed(dir.path(), "/work/a", &[]).unwrap();
        seed(dir.path(), "/work/b", &[]).unwrap();
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("settings.json")).unwrap())
                .unwrap();
        assert_eq!(
            settings["trustedWorkspaces"],
            serde_json::json!(["/work/a", "/work/b"])
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("settings.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn other_keys_are_kept_and_a_foreign_shape_is_left_alone() {
        let mut v = serde_json::json!({"theme": "dark", "trustedWorkspaces": ["/x"]});
        assert!(trust_workspace(&mut v, "/y"));
        assert_eq!(v["theme"], "dark");
        assert_eq!(v["trustedWorkspaces"], serde_json::json!(["/x", "/y"]));
        let mut odd = serde_json::json!({"trustedWorkspaces": "nope"});
        assert!(!trust_workspace(&mut odd, "/y"));
        let mut list = serde_json::json!([1]);
        assert!(!complete_onboarding(&mut list));

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("settings.json"), b"not json").unwrap();
        seed(dir.path(), "/w", &["vogt".to_string()]).unwrap();
        assert_eq!(
            std::fs::read(dir.path().join("settings.json")).unwrap(),
            b"not json"
        );
    }

    #[test]
    fn only_registered_engine_servers_are_allowed_and_other_rules_are_kept() {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join(STATE_REL);
        let config = home.path().join(".gemini/config");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(
            config.join("mcp_config.json"),
            br#"{"mcpServers":{"vogt":{},"cadastre":{},"mine":{}}}"#,
        )
        .unwrap();
        let wanted: Vec<String> = ["vogt", "cadastre", "komodo"].map(String::from).to_vec();
        let servers = registered(&state, &wanted);
        assert_eq!(servers, ["vogt", "cadastre"]);
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("settings.json"),
            br#"{"permissions":{"allow":["command(git status)","mcp(vogt/*)"],"deny":["mcp(cadastre/x)"]}}"#,
        )
        .unwrap();
        seed(&state, "/w", &servers).unwrap();
        seed(&state, "/w", &servers).unwrap();
        let settings: serde_json::Value =
            serde_json::from_slice(&std::fs::read(state.join("settings.json")).unwrap()).unwrap();
        assert_eq!(
            settings["permissions"],
            serde_json::json!({
                "allow": ["command(git status)", "mcp(vogt/*)", "mcp(cadastre/*)"],
                "deny": ["mcp(cadastre/x)"],
            })
        );
        assert_eq!(settings["trustedWorkspaces"], serde_json::json!(["/w"]));

        let mut fresh = serde_json::json!({});
        assert!(!allow_mcp_servers(&mut fresh, &[]));
        assert_eq!(fresh, serde_json::json!({}));
        let mut odd = serde_json::json!({"permissions": {"allow": "nope"}});
        assert!(!allow_mcp_servers(&mut odd, &servers));
        assert!(registered(&home.path().join("nowhere/x"), &wanted).is_empty());
    }

    #[test]
    fn the_session_home_wins_over_the_engine_home() {
        let env = vec![("HOME".to_string(), "/profiles/a".to_string())];
        assert_eq!(
            state_dir(&env, Some(Path::new("/root"))),
            Some(PathBuf::from("/profiles/a/.gemini/antigravity-cli"))
        );
        assert_eq!(
            state_dir(&[], Some(Path::new("/root"))),
            Some(PathBuf::from("/root/.gemini/antigravity-cli"))
        );
    }
}
