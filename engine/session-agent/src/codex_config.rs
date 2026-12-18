//! Line-preserving Codex `config.toml` helpers for `engine/deploy/mcp-bootstrap.sh`.
//!
//! Each subcommand validates existing TOML with the `toml` crate, rewrites
//! only the managed keys/tables while leaving operator comments and formatting
//! intact, and atomically writes the result beside the target file.

use std::{
    collections::{HashMap, HashSet},
    env,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    process::ExitCode,
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
};

use regex::Regex;

const ROUTER_GROUPS: &[&str] = &[
    "grok",
    "code",
    "small",
    "reasoning",
    "vision",
    "or-deepseek-flash",
    "or-gemini-flash",
    "or-glm-5-3",
    "dlab-deepseek-v4-pro",
    "dlab-deepseek-v4-1-flash",
    "dlab-grok-4-5",
    "dlab-grok-4-6",
    "dlab-grok-4-7",
    "dlab-gemini-3-8-flash",
    "dlab-glm-5-3",
    "dlab-glm-5-3-flash",
    "dlab-glm-5-3-flashx",
    "dlab-kimi-k3",
    "premium",
];

const LITELLM_BLOCK: &str = "\
[model_providers.litellm]
name = \"LiteLLM\"
base_url = \"http://100.92.54.45:4000/v1\"
wire_api = \"chat\"
requires_openai_auth = false
supports_websockets = false
env_key = \"HOMELAB_LITELLM_SESSION_KEY\"
";

const CLAWBAY_BLOCK: &str = "\
[model_providers.theclawbay]
name = \"OpenAI\"
base_url = \"https://api.theclawbay.com/backend-api/codex\"
wire_api = \"responses\"
requires_openai_auth = false
supports_websockets = false
";

const SCHEMA_SERVERS: &[&str] = &["vogt", "cadastre"];
const APPROVED_SERVERS: &[&str] = &[
    "vogt",
    "cadastre",
    "github-ro",
    "forgejo-ro",
    "grafana-ro",
    "k8s-ro",
];
const APPROVAL_ROW: &str = "default_tools_approval_mode = \"approve\"\n";
const VOGT_TOOL_TIMEOUT: f64 = 660.0;
const VOGT_STARTUP_TIMEOUT: f64 = 30.0;
const VOGT_SELF_TOOLS: &[&str] = &[
    "session_bind_work",
    "session_report",
    "session_report_blocked",
    "session_report_unblocked",
    "work_comment",
];

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn split_lines_keepends(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            lines.push(text[start..=i].to_string());
            start = i + 1;
        }
        i += 1;
    }
    if start < bytes.len() {
        lines.push(text[start..].to_string());
    }
    lines
}

fn read_optional(path: &Path) -> Result<String, ExitCode> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => {
            eprintln!(
                "mcp-bootstrap: cannot read {} ({err}); left alone",
                path.display()
            );
            Err(ExitCode::FAILURE)
        }
    }
}

fn parse_toml_or_err(path: &Path, text: &str) -> Result<toml::Table, ExitCode> {
    if text.trim().is_empty() {
        return Ok(toml::Table::new());
    }
    match text.parse::<toml::Table>() {
        Ok(table) => Ok(table),
        Err(err) => {
            eprintln!(
                "mcp-bootstrap: {} is not valid TOML ({err}); left alone",
                path.display()
            );
            Err(ExitCode::FAILURE)
        }
    }
}

fn atomic_write(path: &Path, prefix: &str, content: &str) -> io::Result<()> {
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let pid = std::process::id();
    let mut tmp_path = None;
    let mut file = None;
    for _ in 0..128 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!("{prefix}{pid}.{seq}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => {
                tmp_path = Some(candidate);
                file = Some(f);
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    let (Some(tmp), Some(mut f)) = (tmp_path, file) else {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not allocate temporary file",
        ));
    };
    let res = (|| -> io::Result<()> {
        f.write_all(content.as_bytes())?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

fn write_or_fail(path: &Path, prefix: &str, content: &str) -> ExitCode {
    if let Err(err) = atomic_write(path, prefix, content) {
        eprintln!("mcp-bootstrap: cannot write {} ({err})", path.display());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn env_req(name: &str) -> Result<String, ExitCode> {
    env::var(name).map_err(|_| {
        eprintln!("mcp-bootstrap: missing required environment variable {name}");
        ExitCode::FAILURE
    })
}

fn approval_row(name: &str, source: &str) -> String {
    let blanket = name != "cadastre";
    for row in source.lines() {
        let head = row.split('#').next().unwrap_or("");
        if let Some((k, v)) = head.split_once('=') {
            if k.trim() == "default_tools_approval_mode" {
                if !blanket && v.trim() == "\"approve\"" {
                    return String::new();
                }
                return format!("{row}\n");
            }
        }
    }
    if blanket {
        APPROVAL_ROW.to_string()
    } else {
        String::new()
    }
}

fn existing_tools(parsed: &toml::Table, server: &str) -> HashSet<String> {
    parsed
        .get("mcp_servers")
        .and_then(|v| v.as_table())
        .and_then(|t| t.get(server))
        .and_then(|v| v.as_table())
        .and_then(|t| t.get("tools"))
        .and_then(|v| v.as_table())
        .map(|t| t.keys().cloned().collect())
        .unwrap_or_default()
}

fn cmd_readonly_write() -> ExitCode {
    let (Ok(path_str), Ok(name), Ok(arg), Ok(vars), Ok(wrapper)) = (
        env_req("CODEX_CONFIG"),
        env_req("CODEX_SERVER"),
        env_req("CODEX_ARG"),
        env_req("CODEX_VARS"),
        env_req("CODEX_WRAPPER"),
    ) else {
        return ExitCode::FAILURE;
    };
    let path = Path::new(&path_str);
    let header = format!("[mcp_servers.{name}]");
    let Ok(text) = read_optional(path) else {
        return ExitCode::FAILURE;
    };
    let Ok(parsed) = parse_toml_or_err(path, &text) else {
        return ExitCode::FAILURE;
    };

    let lines = split_lines_keepends(&text);
    let mut kept: Vec<&str> = Vec::new();
    let mut existing = String::new();
    let mut index = 0;
    while index < lines.len() {
        if lines[index].trim() == header {
            index += 1;
            while index < lines.len() && !lines[index].trim_start().starts_with('[') {
                existing.push_str(&lines[index]);
                index += 1;
            }
            continue;
        }
        kept.push(&lines[index]);
        index += 1;
    }

    let args_row = if arg.is_empty() {
        "args = []\n".to_string()
    } else {
        format!("args = [\"{arg}\"]\n")
    };
    let mut block = format!(
        "{header}\ncommand = \"{wrapper}\"\n{args_row}env_vars = [{vars}]\n{}",
        approval_row(&name, &existing)
    );
    if name == "cadastre" {
        let present_tools = existing_tools(&parsed, "cadastre");
        let read_tools = env::var("CADASTRE_READ_TOOLS").unwrap_or_default();
        for tool in read_tools.split_whitespace() {
            if !present_tools.contains(tool) {
                block.push_str(&format!(
                    "\n[mcp_servers.cadastre.tools.{tool}]\napproval_mode = \"approve\"\n"
                ));
            }
        }
    }

    let body = kept.concat();
    let body = body.trim_end_matches('\n');
    let new_text = if body.is_empty() {
        block
    } else {
        format!("{body}\n\n{block}")
    };
    if new_text == text {
        return ExitCode::SUCCESS;
    }
    write_or_fail(path, ".config.toml.", &new_text)
}

fn cmd_disable_daemon() -> ExitCode {
    let Ok(path_str) = env_req("CODEX_CONFIG") else {
        return ExitCode::FAILURE;
    };
    let path = Path::new(&path_str);
    let Ok(text) = read_optional(path) else {
        return ExitCode::FAILURE;
    };
    if parse_toml_or_err(path, &text).is_err() {
        return ExitCode::FAILURE;
    }

    let lines = split_lines_keepends(&text);
    let mut out: Vec<String> = Vec::new();
    let mut index = 0;
    let mut found_table = false;
    let mut found_key = false;
    while index < lines.len() {
        if lines[index].trim() == "[features]" {
            found_table = true;
            out.push(lines[index].clone());
            index += 1;
            while index < lines.len() && !lines[index].trim_start().starts_with('[') {
                let row = &lines[index];
                let key = row.split_once('=').map(|(k, _)| k.trim()).unwrap_or("");
                if key == "daemon_auto_start" {
                    found_key = true;
                    out.push("daemon_auto_start = false\n".to_string());
                } else {
                    out.push(row.clone());
                }
                index += 1;
            }
            if !found_key {
                while out.last().is_some_and(|r| r.trim().is_empty()) {
                    out.pop();
                }
                out.push("daemon_auto_start = false\n".to_string());
            }
            if index < lines.len() && lines[index].trim_start().starts_with('[') {
                while out.last().is_some_and(|r| r.trim().is_empty()) {
                    out.pop();
                }
                out.push("\n".to_string());
            }
            continue;
        }
        out.push(lines[index].clone());
        index += 1;
    }

    let new_text = if !found_table {
        let split_at = out
            .iter()
            .position(|r| r.trim_start().starts_with('['))
            .unwrap_or(out.len());
        let head = out[..split_at].concat();
        let head = head.trim_end_matches('\n');
        let tail = out[split_at..].concat();
        let tail = tail.trim_end_matches('\n');
        let table = "[features]\ndaemon_auto_start = false";
        let parts: Vec<&str> = [head, table, tail]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect();
        format!("{}\n", parts.join("\n\n"))
    } else {
        let mut s = out.concat();
        if !s.ends_with('\n') {
            s.push('\n');
        }
        s
    };

    if new_text == text {
        return ExitCode::SUCCESS;
    }
    write_or_fail(path, ".config.toml.", &new_text)
}

fn cmd_auto_compact() -> ExitCode {
    let (Ok(path_str), Ok(limit)) = (env_req("CODEX_CONFIG"), env_req("CODEX_AUTO_COMPACT")) else {
        return ExitCode::FAILURE;
    };
    let parsed_limit = if limit.bytes().all(|b| b.is_ascii_digit()) {
        limit.parse::<u64>().ok().filter(|&v| v > 0)
    } else {
        None
    };
    let Some(limit_val) = parsed_limit else {
        eprintln!(
            "mcp-bootstrap: ENGINE_CODEX_AUTO_COMPACT_TOKENS={limit:?} is not a positive integer; left alone"
        );
        return ExitCode::FAILURE;
    };
    let path = Path::new(&path_str);
    let Ok(text) = read_optional(path) else {
        return ExitCode::FAILURE;
    };
    let Ok(parsed) = parse_toml_or_err(path, &text) else {
        return ExitCode::FAILURE;
    };

    let wanted = [
        ("model_auto_compact_token_limit", limit_val.to_string()),
        (
            "model_auto_compact_token_limit_scope",
            "\"total\"".to_string(),
        ),
    ];
    let rows: Vec<String> = wanted
        .iter()
        .filter(|(k, _)| !parsed.contains_key(*k))
        .map(|(k, v)| format!("{k} = {v}\n"))
        .collect();
    if rows.is_empty() {
        return ExitCode::SUCCESS;
    }

    let mut lines = split_lines_keepends(&text);
    if let Some(last) = lines.last_mut() {
        if !last.ends_with('\n') {
            last.push('\n');
        }
    }
    let split_at = lines
        .iter()
        .position(|r| r.trim_start().starts_with('['))
        .unwrap_or(lines.len());
    let mut head: Vec<String> = lines[..split_at].to_vec();
    while head.last().is_some_and(|r| r.trim().is_empty()) {
        head.pop();
    }
    let tail = &lines[split_at..];
    let mut out = head;
    out.extend(rows);
    if !tail.is_empty() {
        out.push("\n".to_string());
    }
    out.extend_from_slice(tail);
    let new_text = out.concat();
    write_or_fail(path, ".config.toml.", &new_text)
}

fn catalog_json() -> String {
    let models: Vec<serde_json::Value> = ROUTER_GROUPS
        .iter()
        .enumerate()
        .map(|(priority, &slug)| {
            serde_json::json!({
                "slug": slug,
                "display_name": slug,
                "description": format!("Estate LiteLLM {slug} group."),
                "supported_reasoning_levels": [],
                "shell_type": "unified_exec",
                "visibility": if slug == "premium" { "hide" } else { "list" },
                "supported_in_api": true,
                "priority": priority,
                "availability_nux": null,
                "upgrade": null,
                "model_messages": {
                    "instructions_template": format!(
                        "You are Codex, running through the estate LiteLLM router as {slug}."
                    ),
                    "approvals": null,
                    "collaboration_modes": null,
                    "auto_review": null,
                    "permissions": null,
                    "multi_agent": null,
                },
                "default_reasoning_summary": "none",
                "support_verbosity": false,
                "default_verbosity": null,
                "apply_patch_tool_type": "freeform",
                "truncation_policy": {"mode": "bytes", "limit": 10000},
                "context_window": 256000,
                "effective_context_window_percent": 95,
                "experimental_supported_tools": [],
            })
        })
        .collect();
    let catalog = serde_json::json!({ "models": models });
    format!("{}\n", serde_json::to_string_pretty(&catalog).unwrap())
}

fn drop_table(lines: Vec<String>, header: &str) -> Vec<String> {
    let mut kept = Vec::new();
    let mut index = 0;
    let prefix = format!("{header}.");
    while index < lines.len() {
        let stripped = lines[index].trim();
        if stripped == header || stripped.starts_with(&prefix) {
            index += 1;
            while index < lines.len() && !lines[index].trim_start().starts_with('[') {
                index += 1;
            }
            continue;
        }
        kept.push(lines[index].clone());
        index += 1;
    }
    kept
}

fn in_table(lines: &[String], index: usize) -> bool {
    lines[..index]
        .iter()
        .rev()
        .any(|row| row.trim().starts_with('['))
}

fn root_slots(lines: &[String], key: &str) -> Vec<usize> {
    let mut slots = Vec::new();
    for (index, row) in lines.iter().enumerate() {
        if in_table(lines, index) || row.trim_start().starts_with('#') {
            continue;
        }
        if let Some((k, _)) = row.split_once('=') {
            if k.trim() == key {
                slots.push(index);
            }
        }
    }
    slots
}

fn root_value(lines: &[String], key: &str) -> Option<String> {
    let slots = root_slots(lines, key);
    let &last = slots.last()?;
    let raw = &lines[last];
    if let Ok(table) = raw.parse::<toml::Table>() {
        return table.get(key).and_then(|v| v.as_str()).map(str::to_string);
    }
    let (_, rhs) = raw.split_once('=')?;
    Some(rhs.trim().trim_matches('"').trim_matches('\'').to_string())
}

fn set_root(lines: &mut Vec<String>, key: &str, value: &str, when: &[Option<&str>]) {
    let current = root_value(lines, key);
    if !when.contains(&current.as_deref()) {
        return;
    }
    let rendered = format!("{key} = {}\n", serde_json::to_string(value).unwrap());
    let slots = root_slots(lines, key);
    if let Some(&last) = slots.last() {
        lines[last] = rendered;
        return;
    }
    let at = lines
        .iter()
        .position(|r| r.trim_start().starts_with('['))
        .unwrap_or(lines.len());
    lines.insert(at, rendered);
}

fn cmd_litellm_provider() -> ExitCode {
    let Ok(path_str) = env_req("CODEX_CONFIG") else {
        return ExitCode::FAILURE;
    };
    let path = Path::new(&path_str);
    let catalog_path = path
        .parent()
        .map(|p| p.join("vogt-model-catalog.json"))
        .unwrap_or_else(|| Path::new("vogt-model-catalog.json").to_path_buf());
    let catalog_path_str = catalog_path.to_string_lossy().into_owned();

    let Ok(text) = read_optional(path) else {
        return ExitCode::FAILURE;
    };
    if parse_toml_or_err(path, &text).is_err() {
        return ExitCode::FAILURE;
    }

    let mut lines = split_lines_keepends(&text);
    let mut owns_clawbay = false;
    let mut in_clawbay = false;
    let mut clawbay_body: Vec<&str> = Vec::new();
    for row in &lines {
        let stripped = row.trim();
        if stripped.starts_with('[') {
            if in_clawbay
                && !clawbay_body
                    .iter()
                    .any(|p| p.trim().starts_with("experimental_bearer_token"))
            {
                owns_clawbay = true;
            }
            in_clawbay = stripped == "[model_providers.theclawbay]";
            clawbay_body.clear();
            continue;
        }
        if in_clawbay {
            clawbay_body.push(row);
        }
    }
    if in_clawbay
        && !clawbay_body
            .iter()
            .any(|p| p.trim().starts_with("experimental_bearer_token"))
    {
        owns_clawbay = true;
    }

    lines = drop_table(lines, "[model_providers.litellm]");
    let has_clawbay = lines
        .iter()
        .any(|r| r.trim() == "[model_providers.theclawbay]");
    let write_clawbay = if owns_clawbay || !has_clawbay {
        lines = drop_table(lines, "[model_providers.theclawbay]");
        true
    } else {
        false
    };

    set_root(
        &mut lines,
        "model_provider",
        "litellm",
        &[None, Some("litellm"), Some("theclawbay")],
    );
    if root_value(&lines, "model_provider").as_deref() == Some("litellm") {
        let model = root_value(&lines, "model");
        if !model.as_deref().is_some_and(|m| ROUTER_GROUPS.contains(&m)) {
            set_root(&mut lines, "model", "grok", &[model.as_deref()]);
        }
    }
    set_root(
        &mut lines,
        "model_catalog_json",
        &catalog_path_str,
        &[None, Some(&catalog_path_str)],
    );

    let body = lines.concat();
    let body = body.trim_end_matches('\n');
    let extra = if write_clawbay {
        format!("{LITELLM_BLOCK}\n{CLAWBAY_BLOCK}")
    } else {
        LITELLM_BLOCK.to_string()
    };
    let mut new_text = if body.is_empty() {
        extra
    } else {
        format!("{body}\n\n{extra}")
    };
    if !new_text.ends_with('\n') {
        new_text.push('\n');
    }

    let catalog_text = catalog_json();
    let catalog_current = match fs::read_to_string(&catalog_path) {
        Ok(s) => Some(s),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            eprintln!(
                "mcp-bootstrap: cannot read {} ({err}); left alone",
                catalog_path.display()
            );
            return ExitCode::FAILURE;
        }
    };

    let owns_catalog =
        root_value(&lines, "model_catalog_json").as_deref() == Some(catalog_path_str.as_str());
    let catalog_same = catalog_current.as_deref() == Some(catalog_text.as_str());
    if new_text == text && (!owns_catalog || catalog_same) {
        return ExitCode::SUCCESS;
    }
    if owns_catalog && !catalog_same {
        if let Err(err) = atomic_write(&catalog_path, ".vogt-model-catalog.json.", &catalog_text) {
            eprintln!(
                "mcp-bootstrap: cannot write {} ({err})",
                catalog_path.display()
            );
            return ExitCode::FAILURE;
        }
    }
    if new_text == text {
        return ExitCode::SUCCESS;
    }
    write_or_fail(path, ".config.toml.", &new_text)
}

fn header_line(row: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"^\s*\[\[?\s*[\w.\-"' ]+\]\]?\s*(#.*)?$"#).unwrap());
    re.is_match(row.trim_end_matches('\n'))
}

fn key_of(row: &str) -> &str {
    let head = row.split('#').next().unwrap_or("");
    head.split_once('=').map(|(k, _)| k.trim()).unwrap_or("")
}

fn render_rows(rows: &[String]) -> String {
    let joined = rows.concat();
    let body = joined.trim_end_matches('\n');
    if body.is_empty() {
        String::new()
    } else {
        format!("{body}\n")
    }
}

fn cmd_driven_session() -> ExitCode {
    let (Ok(path_str), Ok(schema_max_str)) = (env_req("CODEX_CONFIG"), env_req("CODEX_SCHEMA_MAX"))
    else {
        return ExitCode::FAILURE;
    };
    let Ok(schema_max) = schema_max_str.parse::<i64>() else {
        eprintln!("mcp-bootstrap: invalid CODEX_SCHEMA_MAX={schema_max_str}");
        return ExitCode::FAILURE;
    };
    let path = Path::new(&path_str);
    let Ok(text) = read_optional(path) else {
        return ExitCode::FAILURE;
    };
    let Ok(parsed_existing) = parse_toml_or_err(path, &text) else {
        return ExitCode::FAILURE;
    };

    let root_entries: &[(&str, &str)] = &[(
        "project_doc_fallback_filenames",
        "project_doc_fallback_filenames = [\"CLAUDE.md\"]\n",
    )];
    let table_entries: &[(&str, &[(&str, &str)])] = &[
        (
            "tui",
            &[
                ("animations", "animations = false\n"),
                ("terminal_title", "terminal_title = [\"agent-state\"]\n"),
            ],
        ),
        ("features", &[("memories", "memories = true\n")]),
    ];

    let lines = split_lines_keepends(&text);
    let existing_vogt_tools = existing_tools(&parsed_existing, "vogt");
    let existing_cadastre_tools = existing_tools(&parsed_existing, "cadastre");
    let cadastre_read_tools = env::var("CADASTRE_READ_TOOLS").unwrap_or_default();

    let mut out: Vec<String> = Vec::new();
    let mut index = 0;
    let mut seen_tables: HashSet<&str> = HashSet::new();
    let mut seen_root: HashSet<&str> = HashSet::new();

    while index < lines.len() {
        let stripped = lines[index].trim();
        if let Some((tname, rows_spec)) = table_entries
            .iter()
            .find(|(name, _)| stripped == format!("[{name}]"))
        {
            seen_tables.insert(tname);
            let mut wanted: Vec<(&str, &str)> = rows_spec.to_vec();
            out.push(lines[index].clone());
            index += 1;
            while index < lines.len() && !header_line(&lines[index]) {
                let row = &lines[index];
                let k = key_of(row);
                if let Some(pos) = wanted.iter().position(|(wk, _)| *wk == k) {
                    out.push(wanted.remove(pos).1.to_string());
                } else {
                    out.push(row.clone());
                }
                index += 1;
            }
            while out.last().is_some_and(|r| r.trim().is_empty()) {
                out.pop();
            }
            for (_, v) in wanted {
                out.push(v.to_string());
            }
            if index < lines.len() && header_line(&lines[index]) {
                out.push("\n".to_string());
            }
            continue;
        }

        if let Some(&server) = APPROVED_SERVERS
            .iter()
            .find(|name| stripped == format!("[mcp_servers.{name}]"))
        {
            out.push(lines[index].clone());
            let table_start = out.len();
            index += 1;
            let mut present: Option<String> = None;
            let mut approval = false;
            let mut timeout_rows: HashMap<&str, Option<String>> =
                HashMap::from([("tool_timeout_sec", None), ("startup_timeout_sec", None)]);
            while index < lines.len() && !header_line(&lines[index]) {
                let row = &lines[index];
                let k = key_of(row);
                if SCHEMA_SERVERS.contains(&server) && k == "tool_input_schema_max_bytes" {
                    present = Some(row.clone());
                } else if server == "vogt"
                    && (k == "tool_timeout_sec" || k == "startup_timeout_sec")
                {
                    let key_static = if k == "tool_timeout_sec" {
                        "tool_timeout_sec"
                    } else {
                        "startup_timeout_sec"
                    };
                    timeout_rows.insert(key_static, Some(row.clone()));
                } else {
                    approval = approval || k == "default_tools_approval_mode";
                    out.push(row.clone());
                }
                index += 1;
            }
            while out.last().is_some_and(|r| r.trim().is_empty()) {
                out.pop();
            }
            if server == "cadastre" {
                let mut kept_tail = Vec::new();
                for r in out.drain(table_start..) {
                    let is_blanket_approve = key_of(&r) == "default_tools_approval_mode"
                        && r.split('#')
                            .next()
                            .unwrap_or("")
                            .split_once('=')
                            .is_some_and(|(_, v)| v.trim() == "\"approve\"");
                    if !is_blanket_approve {
                        kept_tail.push(r);
                    }
                }
                out.extend(kept_tail);
            } else if !approval {
                out.push(APPROVAL_ROW.to_string());
            }
            if server == "vogt" {
                for (key, wanted_val) in [
                    ("tool_timeout_sec", VOGT_TOOL_TIMEOUT),
                    ("startup_timeout_sec", VOGT_STARTUP_TIMEOUT),
                ] {
                    let row = timeout_rows.get(key).and_then(|v| v.as_ref());
                    let val = row
                        .and_then(|r| r.split_once('='))
                        .and_then(|(_, rhs)| rhs.split('#').next())
                        .and_then(|s| s.trim().parse::<f64>().ok())
                        .unwrap_or(0.0);
                    if let Some(r) = row.filter(|_| val >= wanted_val) {
                        out.push(r.clone());
                    } else {
                        out.push(format!("{key} = {}\n", wanted_val as u64));
                    }
                }
            }
            if !SCHEMA_SERVERS.contains(&server) {
                if index < lines.len() && header_line(&lines[index]) {
                    out.push("\n".to_string());
                }
                continue;
            }
            let mut keep = present;
            if let Some(ref p) = keep {
                if let Some(n) = p
                    .split_once('=')
                    .and_then(|(_, rhs)| rhs.trim().parse::<i64>().ok())
                {
                    if n < schema_max {
                        keep = None;
                    }
                }
            }
            while out.last().is_some_and(|r| r.trim().is_empty()) {
                out.pop();
            }
            out.push(
                keep.unwrap_or_else(|| format!("tool_input_schema_max_bytes = {schema_max}\n")),
            );
            if server == "vogt" {
                for tool in VOGT_SELF_TOOLS {
                    if !existing_vogt_tools.contains(*tool) {
                        out.push("\n".to_string());
                        out.push(format!("[mcp_servers.vogt.tools.{tool}]\n"));
                        out.push("approval_mode = \"approve\"\n".to_string());
                    }
                }
            }
            if server == "cadastre" {
                for tool in cadastre_read_tools.split_whitespace() {
                    if !existing_cadastre_tools.contains(tool) {
                        out.push("\n".to_string());
                        out.push(format!("[mcp_servers.cadastre.tools.{tool}]\n"));
                        out.push("approval_mode = \"approve\"\n".to_string());
                    }
                }
            }
            if index < lines.len() && header_line(&lines[index]) {
                out.push("\n".to_string());
            }
            continue;
        }

        let rk = key_of(&lines[index]);
        if let Some((k, rendered)) = root_entries.iter().find(|(k, _)| *k == rk) {
            seen_root.insert(k);
            out.push((*rendered).to_string());
            index += 1;
            continue;
        }
        out.push(lines[index].clone());
        index += 1;
    }

    let missing_root: Vec<String> = root_entries
        .iter()
        .filter(|(k, _)| !seen_root.contains(k))
        .map(|(_, v)| (*v).to_string())
        .collect();
    if !missing_root.is_empty() {
        let split_at = out.iter().position(|r| header_line(r)).unwrap_or(out.len());
        out.splice(split_at..split_at, missing_root);
    }

    let missing_tables: Vec<String> = table_entries
        .iter()
        .filter(|(name, _)| !seen_tables.contains(name))
        .map(|(name, rows)| {
            let mut s = format!("[{name}]\n");
            for (_, v) in *rows {
                s.push_str(v);
            }
            s
        })
        .collect();

    let new_text = if !missing_tables.is_empty() {
        let split_at = out.iter().position(|r| header_line(r)).unwrap_or(out.len());
        let head = render_rows(&out[..split_at]);
        let tail = render_rows(&out[split_at..]);
        let mut parts: Vec<String> = Vec::new();
        if !head.trim().is_empty() {
            parts.push(head.trim_end_matches('\n').to_string());
        }
        for mt in missing_tables {
            if !mt.trim().is_empty() {
                parts.push(mt.trim_end_matches('\n').to_string());
            }
        }
        if !tail.trim().is_empty() {
            parts.push(tail.trim_end_matches('\n').to_string());
        }
        format!("{}\n", parts.join("\n\n"))
    } else {
        render_rows(&out)
    };

    if new_text == text {
        return ExitCode::SUCCESS;
    }
    if let Err(err) = new_text.parse::<toml::Table>() {
        eprintln!(
            "mcp-bootstrap: rewritten {} would not parse ({err}); left alone",
            path.display()
        );
        return ExitCode::SUCCESS;
    }
    write_or_fail(path, ".config.toml.", &new_text)
}

fn cmd_read_crw_url(args: &[String]) -> ExitCode {
    let Some(path_str) = args.first() else {
        println!();
        return ExitCode::SUCCESS;
    };
    let url = fs::read_to_string(path_str)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|t| {
            t.get("mcp_servers")
                .and_then(|v| v.as_table())
                .and_then(|m| m.get("crw"))
                .and_then(|v| v.as_table())
                .and_then(|c| c.get("url"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default();
    println!("{url}");
    ExitCode::SUCCESS
}

/// CLI entrypoint for `vogt-session-agent codex-config <subcmd>`.
pub fn run_cli(args: &[String]) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("readonly-write") => cmd_readonly_write(),
        Some("disable-daemon") => cmd_disable_daemon(),
        Some("auto-compact") => cmd_auto_compact(),
        Some("litellm-provider") => cmd_litellm_provider(),
        Some("driven-session") => cmd_driven_session(),
        Some("read-crw-url") => cmd_read_crw_url(&args[1..]),
        _ => {
            eprintln!(
                "usage: vogt-session-agent codex-config <readonly-write|disable-daemon|auto-compact|litellm-provider|driven-session|read-crw-url>"
            );
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_line_matches_tables_not_values() {
        assert!(header_line("[features]\n"));
        assert!(header_line(
            "[mcp_servers.cadastre.tools.\"lookup\"] # ok\n"
        ));
        assert!(header_line("[[projects]]\n"));
        assert!(!header_line("terminal_title = [\"agent-state\"]\n"));
        assert!(!header_line("# [comment]\n"));
    }

    #[test]
    fn catalog_json_contains_grok_and_hidden_premium() {
        let parsed: serde_json::Value = serde_json::from_str(&catalog_json()).unwrap();
        let models = parsed["models"].as_array().unwrap();
        assert_eq!(models[0]["slug"], "grok");
        assert_eq!(models[0]["visibility"], "list");
        let premium = models.iter().find(|m| m["slug"] == "premium").unwrap();
        assert_eq!(premium["visibility"], "hide");
    }
}
