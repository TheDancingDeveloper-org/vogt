//! Fail-closed helpers for `engine/deploy/policy-hook.sh`.
//!
//! Two subcommands are exposed via `vogt-session-agent policy-hook <subcmd>`:
//! - `decode`: extract `tool_input.command` from a PreToolUse JSON payload on
//!   stdin and emit lowercased, quote/backslash-stripped text (plus a
//!   `unicode_escape`-decoded pass), or the `"git"` sentinel when a hidden
//!   program, brace expansion, sourced script, or attached option is present.
//! - `offline-allow`: exit 0 only when the command is recognisably a harmless
//!   use of the ambiguous environment words (`set -euo pipefail`,
//!   `export FOO=bar`, `env FOO=bar cmd`) during an engine outage; exit 1 for
//!   everything else (fail closed).

use std::{
    io::{self, Read, Write},
    process::ExitCode,
    sync::OnceLock,
};

use regex::Regex;
use serde_json::Value;

const SENSITIVE: &[&str] = &[
    "TOKEN",
    "TOKENS",
    "SECRET",
    "SECRETS",
    "PASSWORD",
    "PASSWORDS",
    "PASSWD",
    "CREDENTIAL",
    "CREDENTIALS",
    "PRIVATE",
];

const INTERPRETERS: &[&str] = &[
    "python",
    "pypy",
    "node",
    "nodejs",
    "perl",
    "ruby",
    "irb",
    "awk",
    "gawk",
    "mawk",
    "nawk",
    "jq",
    "php",
    "lua",
    "luajit",
    "Rscript",
    "tclsh",
    "pwsh",
    "powershell",
];

const START_PATTERN: &str = r"(^|[;&|(){}`\n!]|\b(then|do|else|eval|exec|command|builtin|sudo|env|time|nohup|xargs))\s*(\w+=\S*\s+)*";

struct DecodeRegexes {
    start_exp: Regex,
    start_dot: Regex,
    wrapped: Regex,
    braced: Regex,
    attached: Regex,
}

fn decode_regexes() -> &'static DecodeRegexes {
    static RE: OnceLock<DecodeRegexes> = OnceLock::new();
    RE.get_or_init(|| DecodeRegexes {
        start_exp: Regex::new(&format!(r#"{START_PATTERN}["']*[$`]"#)).unwrap(),
        start_dot: Regex::new(&format!(r"{START_PATTERN}\.\s")).unwrap(),
        wrapped: Regex::new(
            r#"(^|[^\w-])(timeout|nice|stdbuf|setsid|ionice|doas|chronic|sudo|env|exec|command|builtin|nohup|time|xargs|watch|flock|su|script|busybox)\s+([^;&|\n]*?\s)?["']*[$`]"#,
        )
        .unwrap(),
        braced: Regex::new(&format!(r#"{START_PATTERN}["']*\S*\{{[^}}\s]*,"#)).unwrap(),
        attached: Regex::new(
            r"(^|[^\w-])(env|su|runuser|script|sudo|doas|busybox)\s+([^;&|\n]*?\s)?-[A-Za-z]*[Sc][^\s=]",
        )
        .unwrap(),
    })
}

struct AllowRegexes {
    versioned_interp: Regex,
    destructive: Regex,
    proc_glob: Regex,
    env_inline: Regex,
    var_expand: Regex,
    assign_prefix: Regex,
    assign_full: Regex,
    segment_split: Regex,
}

fn allow_regexes() -> &'static AllowRegexes {
    static RE: OnceLock<AllowRegexes> = OnceLock::new();
    RE.get_or_init(|| AllowRegexes {
        versioned_interp: Regex::new(r"^(python|pypy|perl|ruby|node|php|lua)[0-9.]+$").unwrap(),
        destructive: Regex::new(
            r"(^|[^A-Za-z0-9_-])(git|gh|rm|unlink|mv|shred|truncate|checkout|restore|reset|clean|stash|switch|bash|sh|zsh|dash|ksh|eval|xargs|source)([^A-Za-z0-9_-]|$)",
        )
        .unwrap(),
        proc_glob: Regex::new(r"(?i)/proc/\S*(environ|env[*?\[]|[*?\[])").unwrap(),
        env_inline: Regex::new(
            r"(?i)(os\.environ|os\.getenv|process\.env|%env|\benviron\b|\$ENV\b|ENVIRON)",
        )
        .unwrap(),
        var_expand: Regex::new(r"\$\{?(!?)([A-Za-z_][A-Za-z0-9_]*)").unwrap(),
        assign_prefix: Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").unwrap(),
        assign_full: Regex::new(r"(?s)^[A-Za-z_][A-Za-z0-9_]*(=.*)?$").unwrap(),
        segment_split: Regex::new(r"&&|\|\||[;&|\n(){}]").unwrap(),
    })
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        other => other.to_string(),
    }
}

fn extract_command(raw: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(raw).ok()?;
    let obj = payload.as_object()?;
    let cmd_val = match obj.get("tool_input") {
        None => return Some(String::new()),
        Some(ti) => {
            let ti_obj = ti.as_object()?;
            match ti_obj.get("command") {
                None => return Some(String::new()),
                Some(v) => v,
            }
        }
    };
    match cmd_val {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => Some(
            items
                .iter()
                .map(value_to_py_str)
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        _ => None,
    }
}

/// Approximate Python's `s.encode("latin-1", "backslashreplace").decode("unicode_escape")`.
/// Returns `Err(())` on malformed escapes so the caller fails closed.
fn unescape_unicode_escape(input: &str) -> Result<String, ()> {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(&next) = chars.peek() else {
            return Err(());
        };
        chars.next();
        match next {
            '\n' => {}
            '\\' => out.push('\\'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            'a' => out.push('\x07'),
            'b' => out.push('\x08'),
            'f' => out.push('\x0c'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'v' => out.push('\x0b'),
            '0'..='7' => {
                let mut val = (next as u32) - ('0' as u32);
                for _ in 0..2 {
                    if let Some(&d @ '0'..='7') = chars.peek() {
                        chars.next();
                        val = (val << 3) | ((d as u32) - ('0' as u32));
                    } else {
                        break;
                    }
                }
                let decoded = char::from_u32(val & 0x1ff).ok_or(())?;
                out.push(decoded);
            }
            'x' | 'u' | 'U' => {
                let count = match next {
                    'x' => 2,
                    'u' => 4,
                    _ => 8,
                };
                let mut val = 0u32;
                for _ in 0..count {
                    let digit = chars.next().ok_or(())?.to_digit(16).ok_or(())?;
                    val = (val << 4) | digit;
                }
                let decoded = char::from_u32(val).ok_or(())?;
                out.push(decoded);
            }
            'N' => {
                // Named Unicode escapes are rare; fail closed rather than guess.
                return Err(());
            }
            other => {
                out.push('\\');
                out.push(other);
            }
        }
    }
    Ok(out)
}

fn flatten_lower(text: &str) -> String {
    text.chars()
        .filter(|&c| c != '"' && c != '\'' && c != '\\')
        .flat_map(char::to_lowercase)
        .collect()
}

/// Decode a PreToolUse payload for the fast-path grep in `policy-hook.sh`.
/// Returns `None` when the payload cannot be parsed (caller emits `"git"` / exits 3).
pub fn decode_payload(raw: &str) -> Option<String> {
    let cmd = extract_command(raw)?;
    let cmd = cmd.replace("\\\n", "");
    let re = decode_regexes();
    if re.start_exp.is_match(&cmd)
        || re.start_dot.is_match(&cmd)
        || re.wrapped.is_match(&cmd)
        || re.braced.is_match(&cmd)
        || re.attached.is_match(&cmd)
    {
        return Some("git".to_string());
    }
    let unescaped = unescape_unicode_escape(&cmd).unwrap_or_else(|()| "git".to_string());
    Some(format!(
        "{}\n{}\n",
        flatten_lower(&cmd),
        flatten_lower(&unescaped)
    ))
}

fn is_interpreter(name: &str) -> bool {
    INTERPRETERS.contains(&name) || allow_regexes().versioned_interp.is_match(name)
}

fn is_credential(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if upper == "KEY" || SENSITIVE.contains(&upper.as_str()) {
        return true;
    }
    if upper.ends_with("_KEY") || upper.contains("_KEY_") {
        return true;
    }
    SENSITIVE
        .iter()
        .any(|w| upper.ends_with(&format!("_{w}")) || upper.contains(&format!("_{w}_")))
}

fn proc_read(text: &str) -> bool {
    let flat: String = text
        .chars()
        .filter(|&c| c != '"' && c != '\'' && c != '\\')
        .collect();
    if flat.contains("/proc/") {
        return true;
    }
    allow_regexes().proc_glob.is_match(&flat)
}

/// POSIX-mode `shlex.split(text, comments=False, posix=True)`.
/// Returns `None` on unclosed quotes or a trailing lone backslash.
fn shlex_split_posix(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut token = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            None => {
                if ch.is_ascii_whitespace() {
                    if in_token {
                        words.push(std::mem::take(&mut token));
                        in_token = false;
                    }
                } else if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                    in_token = true;
                } else if ch == '\\' {
                    let next = chars.next()?;
                    token.push(next);
                    in_token = true;
                } else {
                    token.push(ch);
                    in_token = true;
                }
            }
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    token.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    let next = chars.next()?;
                    if next == '"' || next == '\\' {
                        token.push(next);
                    } else {
                        token.push('\\');
                        token.push(next);
                    }
                } else {
                    token.push(ch);
                }
            }
            Some(_) => unreachable!(),
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_token {
        words.push(token);
    }
    Some(words)
}

fn strip_wrappers(words: &[String]) -> &[String] {
    let re = &allow_regexes().assign_prefix;
    let mut i = 0;
    while i < words.len() {
        let word = &words[i];
        if re.is_match(word) {
            i += 1;
            continue;
        }
        let name = word.rsplit('/').next().unwrap_or(word);
        if matches!(
            name,
            "sudo"
                | "doas"
                | "command"
                | "exec"
                | "nohup"
                | "builtin"
                | "setsid"
                | "chronic"
                | "busybox"
                | "time"
        ) {
            i += 1;
            continue;
        }
        if matches!(name, "nice" | "ionice" | "stdbuf") {
            i += 1;
            while i < words.len() && words[i].starts_with('-') {
                let takes = matches!(
                    words[i].as_str(),
                    "-n" | "--adjustment" | "-c" | "--class" | "-p" | "-t" | "-i" | "-o" | "-e"
                );
                i += 1;
                if takes && i < words.len() && !words[i].starts_with('-') {
                    i += 1;
                }
            }
            continue;
        }
        if name == "timeout" {
            i += 1;
            while i < words.len() && words[i].starts_with('-') {
                let takes = matches!(words[i].as_str(), "-s" | "--signal" | "-k" | "--kill-after");
                i += 1;
                if takes {
                    i += 1;
                }
            }
            if i < words.len() && !words[i].starts_with('-') {
                i += 1;
            }
            continue;
        }
        break;
    }
    &words[i.min(words.len())..]
}

fn env_runs_a_program(args: &[String], depth: usize) -> bool {
    let re = &allow_regexes().assign_prefix;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-" || arg.starts_with("--") {
            if arg == "--"
                || arg.starts_with("--unset=")
                || arg.starts_with("--chdir=")
                || arg == "--ignore-environment"
            {
                i += 1;
                continue;
            }
            if arg == "--unset" || arg == "--chdir" {
                i += 2;
                continue;
            }
            return false;
        }
        if let Some(flag) = arg.strip_prefix('-') {
            if !flag.is_empty() {
                if flag.contains('S') {
                    return false;
                }
                if flag == "u" || flag == "C" {
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
        }
        if re.is_match(arg) {
            i += 1;
            continue;
        }
        return depth < 8 && harmless(&args[i..].join(" "), depth + 1);
    }
    false
}

fn harmless(seg: &str, depth: usize) -> bool {
    if proc_read(seg) {
        return false;
    }
    let Some(words) = shlex_split_posix(seg) else {
        return false;
    };
    let words = strip_wrappers(&words);
    let Some(first) = words.first() else {
        return true;
    };
    let name = first.rsplit('/').next().unwrap_or(first);
    if is_interpreter(name) {
        return false;
    }
    let args = &words[1..];
    if matches!(name, "find" | "xargs" | "watch" | "parallel")
        && args
            .iter()
            .any(|w| is_interpreter(w.rsplit('/').next().unwrap_or(w)))
    {
        return false;
    }
    let flags: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| a.starts_with('-'))
        .collect();
    let operands: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| !a.starts_with('-') && !a.starts_with('+'))
        .collect();
    match name {
        "set" => {
            if args.is_empty() {
                return false;
            }
            let mut previous = "";
            for arg in args {
                if arg == "--" {
                    return true;
                }
                if arg.starts_with('-') || arg.starts_with('+') {
                    previous = arg;
                    continue;
                }
                if previous.contains('o') && !previous.starts_with('+') {
                    previous = "";
                    continue;
                }
                return false;
            }
            true
        }
        "export" | "readonly" | "local" | "declare" | "typeset" => {
            if flags.iter().any(|f| f[1..].contains('p')) {
                return false;
            }
            if operands.is_empty() {
                return !flags.is_empty()
                    && flags.iter().all(|f| {
                        !f[1..].is_empty() && f[1..].chars().all(|c| c == 'f' || c == 'F')
                    });
            }
            let assign_full = &allow_regexes().assign_full;
            operands.iter().all(|a| assign_full.is_match(a))
        }
        "env" => env_runs_a_program(args, depth),
        "printenv" => {
            !operands.is_empty()
                && operands
                    .iter()
                    .all(|a| !is_credential(a) && !a.contains('$') && !a.contains('`'))
        }
        "ps" => !args
            .iter()
            .any(|a| !a.starts_with('-') && a.chars().all(char::is_alphabetic) && a.contains('e')),
        _ => true,
    }
}

/// Return `true` only if the PreToolUse payload is recognisably safe to allow
/// offline during an engine outage (when forwarded solely for an env word).
pub fn is_offline_allowed(raw: &str) -> bool {
    let Some(cmd) = extract_command(raw) else {
        return false;
    };
    if cmd.trim().is_empty() {
        return false;
    }
    let re = allow_regexes();
    if re.destructive.is_match(&cmd)
        || proc_read(&cmd)
        || re.env_inline.is_match(&cmd)
        || cmd.contains("<<<")
    {
        return false;
    }
    for cap in re.var_expand.captures_iter(&cmd) {
        if let Some(m) = cap.get(2) {
            if is_credential(m.as_str()) {
                return false;
            }
        }
    }
    for segment in re.segment_split.split(&cmd) {
        if !segment.trim().is_empty() && !harmless(segment, 0) {
            return false;
        }
    }
    true
}

/// CLI entrypoint for `vogt-session-agent policy-hook <decode|offline-allow>`.
pub fn run_cli(args: &[String]) -> ExitCode {
    let mut input = String::new();
    if io::stdin().read_to_string(&mut input).is_err() {
        return ExitCode::from(2);
    }
    match args.first().map(String::as_str) {
        Some("decode") => match decode_payload(&input) {
            Some(out) => {
                let _ = io::stdout().write_all(out.as_bytes());
                ExitCode::SUCCESS
            }
            None => ExitCode::from(3),
        },
        Some("offline-allow") => {
            if is_offline_allowed(&input) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        _ => {
            let _ = writeln!(
                io::stderr(),
                "usage: vogt-session-agent policy-hook <decode|offline-allow>"
            );
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_obfuscated_and_sentinels() {
        let p = r#"{"tool_input":{"command":"ls\ngit status"}}"#;
        assert!(decode_payload(p).unwrap().contains("git status"));

        let p = r#"{"tool_input":{"command":"$'\\x72m' a.txt"}}"#;
        assert!(
            decode_payload(p).unwrap().contains("rm a.txt") || decode_payload(p).unwrap() == "git"
        );

        let p = serde_json::json!({"tool_input": {"command": "r\\\nm a.txt"}}).to_string();
        assert!(decode_payload(&p).unwrap().contains("rm a.txt"));

        let p = r#"{"tool_input":{"command":"$R a.txt"}}"#;
        assert_eq!(decode_payload(p).unwrap(), "git");

        let p = r#"{"tool_input":{"command":"{rm,a.txt}"}}"#;
        assert_eq!(decode_payload(p).unwrap(), "git");

        let p = serde_json::json!({"tool_input": {"command": "env -S\"rm a.txt\""}}).to_string();
        assert_eq!(decode_payload(&p).unwrap(), "git");

        let p = serde_json::json!({"tool_input": {"command": "echo \\x72m"}}).to_string();
        assert!(decode_payload(&p).unwrap().contains("echo rm"));

        assert!(decode_payload("not json").is_none());
    }

    #[test]
    fn offline_allow_matches_security_contract() {
        let ok = [
            "set -euo pipefail",
            "export FOO=bar",
            "export FOO=bar && echo hi",
            "env RUST_LOG=debug cargo test",
            "env -i PATH=/usr/bin cargo test",
            "printenv HOME",
            "ps aux",
            "set -- a b",
            "declare -f",
        ];
        for cmd in ok {
            let payload = serde_json::json!({"tool_input": {"command": cmd}}).to_string();
            assert!(is_offline_allowed(&payload), "expected allow for: {cmd}");
        }

        let deny = [
            "env",
            "set",
            "export",
            "export -p",
            "printenv",
            "printenv VOGT_HTTP_TOKEN",
            "ps e",
            "cat /proc/self/environ",
            "cat /proc/1/cmdline",
            "jq -n env",
            "ruby -e 'p ENV'",
            "find . -exec jq -n env \\;",
            "export FOO=$SECRET_KEY",
            "export FOO=bar && git status",
            "env -S 'echo hi'",
            "echo <<< hi",
            "export 'unclosed",
        ];
        for cmd in deny {
            let payload = serde_json::json!({"tool_input": {"command": cmd}}).to_string();
            assert!(!is_offline_allowed(&payload), "expected deny for: {cmd}");
        }
    }
}
