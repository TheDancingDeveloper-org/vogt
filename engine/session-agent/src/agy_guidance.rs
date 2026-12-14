//! Workspace guidance for Antigravity (`agy`) pods (WI-5586).
//!
//! agy loads `AGENTS.md`/`GEMINI.md`, rules and skills from its working
//! directory up to the git root, and machine-wide ones from
//! `~/.gemini/config/`. The workspace's own guidance lives above the git root
//! (`~/Working/AGENTS.md`, `~/Working/.claude/…`), so agy saw none of it.
//!
//! This finds the files with the walk [`crate::codex_guidance`] uses, keeps
//! those above the checkout, and copies them to where agy looks:
//!
//! - `rules/vogt-<nn>-<name>.md`: each guidance file as a `trigger: always_on`
//!   rule. agy cuts a rule off at 24,000 bytes, so a longer file becomes
//!   several. Over its 20,000-token rules budget agy lists a rule by path.
//! - `skills/<name>/`: each skill directory. agy puts only the name and
//!   description in context until a skill is used.
//!
//! They are copies, not pointers into the workspace: agy asks before reading
//! outside its own folder, but reads its global configuration freely.
//! Everything written carries a marker. Only marked files are ever replaced or
//! removed, so a person's rules and skills, and those the image or a bundle
//! put there, stay as they are.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use crate::codex_guidance::{self as guidance, Read, Skill};

/// agy's global configuration directory under `HOME`.
const CONFIG_REL: &str = ".gemini/config";

/// agy truncates a rule file past this many bytes.
const MAX_RULE_BYTES: usize = 24_000;

/// In a rule's header: this file is ours to replace.
const RULE_MARK: &str = "<!-- vogt-staged:";

/// In a skill directory: this directory is ours to replace.
const SKILL_MARK: &str = ".vogt-staged";

const PREFIX: &str = "vogt-";

/// What one [`stage`] call left in agy's configuration.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Staged {
    pub rules: Vec<String>,
    pub skills: Vec<String>,
    /// Names left alone because something not ours already has them.
    pub kept: Vec<String>,
}

/// agy's global configuration directory for a pod whose `HOME` is `home`.
pub fn config_dir(home: &Path) -> PathBuf {
    home.join(CONFIG_REL)
}

/// Copy the guidance between `root` and the checkout holding `cwd` into
/// `config_dir`, and remove what an earlier call staged that is gone now.
/// A `cwd` outside `root` changes nothing.
pub fn stage(cwd: &Path, root: &Path, config_dir: &Path) -> io::Result<Staged> {
    let mut staged = Staged::default();
    if !cwd.starts_with(root) {
        return Ok(staged);
    }
    let Some(walk) = guidance::plan(cwd, Some(root)).map(guidance::Walk::above_checkout) else {
        return Ok(staged);
    };
    stage_rules(&walk, &config_dir.join("rules"), &mut staged)?;
    stage_skills(&walk, &config_dir.join("skills"), &mut staged)?;
    Ok(staged)
}

fn stage_rules(walk: &guidance::Walk, dir: &Path, staged: &mut Staged) -> io::Result<()> {
    for (name, text) in rule_files(walk) {
        let path = dir.join(&name);
        if exists(&path) && !owned_rule(&path) {
            staged.kept.push(name);
            continue;
        }
        crate::write_private_file_atomic(&path, ".vogt-rule", text.as_bytes())?;
        staged.rules.push(name);
    }
    prune(dir, &staged.rules, |path, name| {
        name.starts_with(PREFIX) && owned_rule(path)
    })
}

/// The rule files to write, in load order.
fn rule_files(walk: &guidance::Walk) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut paths = HashSet::new();
    let mut texts = HashSet::new();
    for path in guidance::candidates(walk) {
        if guidance::oversight_only(&path) {
            continue;
        }
        let Some(real) = guidance::confined(&path, &walk.allowed) else {
            continue;
        };
        // A CLAUDE.md that links to the AGENTS.md beside it is one file.
        if !paths.insert(real) {
            continue;
        }
        let text = match guidance::read_confined(&path, &walk.allowed) {
            Read::Text(text) => text.trim().to_string(),
            Read::TooLarge => format!(
                "`{}` is too large to load here. Read it when a task touches it.",
                path.display()
            ),
            Read::Refused => continue,
        };
        if text.is_empty() || !texts.insert(text.clone()) {
            continue;
        }
        let head = rule_header(&path);
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("rule");
        for part in split_lines(&text, MAX_RULE_BYTES.saturating_sub(head.len() + 1)) {
            let name = format!("{PREFIX}{:02}-{stem}.md", out.len());
            out.push((name, format!("{head}{part}\n")));
        }
    }
    out
}

fn rule_header(source: &Path) -> String {
    let source = source.display().to_string();
    // A JSON string is a YAML double-quoted scalar.
    let description = serde_json::Value::from(format!("Workspace guidance from {source}"));
    format!(
        "---\ntrigger: always_on\ndescription: {description}\n---\n\
         {RULE_MARK} copied from {source} at session start; edit it there -->\n\n"
    )
}

/// `text` in pieces of at most `max` bytes, cut after a newline where there
/// is one and never inside a character.
fn split_lines(text: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        let mut cut = max;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        if let Some(newline) = rest[..cut].rfind('\n') {
            cut = newline + 1;
        }
        if cut == 0 {
            break;
        }
        let (part, tail) = rest.split_at(cut);
        out.push(part);
        rest = tail;
    }
    out.push(rest);
    out
}

fn stage_skills(walk: &guidance::Walk, dir: &Path, staged: &mut Staged) -> io::Result<()> {
    for skill in guidance::skills(walk) {
        let dest = dir.join(&skill.name);
        if exists(&dest) && !owned_skill(&dest) {
            staged.kept.push(skill.name);
            continue;
        }
        copy_skill(&skill, walk, dir, &dest)?;
        staged.skills.push(skill.name);
    }
    prune(dir, &staged.skills, |path, _| owned_skill(path))
}

/// Copy a skill's directory beside its destination, then swap it in. Links
/// inside it are skipped, so nothing outside the skill comes along; a linked
/// `SKILL.md` was resolved and confined by the walk.
fn copy_skill(skill: &Skill, walk: &guidance::Walk, dir: &Path, dest: &Path) -> io::Result<()> {
    let tmp = dir.join(format!(".vogt-new-{}", skill.name));
    remove_dir(&tmp)?;
    std::fs::create_dir_all(&tmp)?;
    // First, so that a copy cut short is still recognised and pruned.
    std::fs::write(tmp.join(SKILL_MARK), skill.dir.display().to_string())?;
    let source = skill.dir.canonicalize()?;
    if guidance::within(&source, &walk.allowed) {
        let files = walkdir::WalkDir::new(&source)
            .min_depth(1)
            .into_iter()
            .filter_entry(|entry| !guidance::denied(Path::new(entry.file_name())));
        for entry in files {
            let entry = entry?;
            let Ok(rel) = entry.path().strip_prefix(&source) else {
                continue;
            };
            if entry.file_type().is_dir() {
                std::fs::create_dir_all(tmp.join(rel))?;
            } else if entry.file_type().is_file() && rel != Path::new(SKILL_MARK) {
                std::fs::copy(entry.path(), tmp.join(rel))?;
            }
        }
    }
    let manifest = tmp.join("SKILL.md");
    if !exists(&manifest) {
        std::fs::copy(&skill.path, manifest)?;
    }
    remove_dir(dest)?;
    std::fs::rename(&tmp, dest)
}

/// Remove the entries of `dir` that are `ours` and not in `current`.
fn prune(dir: &Path, current: &[String], ours: impl Fn(&Path, &str) -> bool) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if current.iter().any(|kept| kept == name) || !ours(&path, name) {
            continue;
        }
        if path.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Whether anything, a dangling link included, is at `path`.
fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn is_link(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
}

fn owned_rule(path: &Path) -> bool {
    !is_link(path)
        && std::fs::read_to_string(path)
            .is_ok_and(|text| text.lines().take(6).any(|line| line.starts_with(RULE_MARK)))
}

fn owned_skill(path: &Path) -> bool {
    !is_link(path) && path.join(SKILL_MARK).is_file()
}

fn remove_dir(path: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    struct Pod {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        repo: PathBuf,
        config: PathBuf,
    }

    impl Pod {
        /// A pod's tree: `Working/` with no git, the checkout at
        /// `Working/session`, and agy's configuration in `home`.
        fn empty() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap().join("Working");
            let repo = root.join("session");
            fs::create_dir_all(repo.join(".git")).unwrap();
            let config = config_dir(&tmp.path().join("home"));
            Self {
                _tmp: tmp,
                root,
                repo,
                config,
            }
        }

        fn new() -> Self {
            let pod = Self::empty();
            write(&pod.root.join("AGENTS.md"), "WORKSPACE_AGENTS");
            write(&pod.root.join("CLAUDE.md"), "WORKSPACE_CLAUDE");
            write(&pod.root.join(".claude/rules/redact.md"), "REDACT_RULE");
            write(&pod.skill("ci-log").join("SKILL.md"), "CI_LOG");
            write(&pod.repo.join("AGENTS.md"), "REPO_AGENTS");
            write(&pod.repo.join("CLAUDE.md"), "REPO_CLAUDE");
            pod
        }

        fn skill(&self, name: &str) -> PathBuf {
            self.root.join(".claude/skills").join(name)
        }

        fn stage(&self) -> Staged {
            stage(&self.repo, &self.root, &self.config).unwrap()
        }

        /// Every rule file's text, in name order.
        fn rules(&self) -> Vec<String> {
            let mut paths: Vec<_> = fs::read_dir(self.config.join("rules"))
                .map(|entries| entries.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            paths.sort();
            paths
                .iter()
                .map(|path| fs::read_to_string(path).unwrap())
                .collect()
        }
    }

    #[test]
    fn workspace_guidance_becomes_always_on_rules_and_skills() {
        let pod = Pod::new();
        let script = pod.skill("ci-log").join("scripts/run");
        write(&script, "#!/bin/sh");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let staged = pod.stage();
        assert_eq!(
            staged.rules,
            [
                "vogt-00-redact.md",
                "vogt-01-CLAUDE.md",
                "vogt-02-AGENTS.md"
            ]
        );
        assert_eq!(staged.skills, ["ci-log"]);
        assert!(staged.kept.is_empty());
        let rules = pod.rules();
        for rule in &rules {
            assert!(
                rule.starts_with("---\ntrigger: always_on\ndescription: \"Workspace"),
                "{rule}"
            );
        }
        let all = rules.concat();
        for text in ["WORKSPACE_AGENTS", "WORKSPACE_CLAUDE", "REDACT_RULE"] {
            assert_eq!(all.matches(text).count(), 1, "{text} in:\n{all}");
        }
        // agy reads the checkout itself.
        assert!(!all.contains("REPO_"), "{all}");
        let skill = pod.config.join("skills/ci-log");
        assert_eq!(
            fs::read_to_string(skill.join("SKILL.md")).unwrap(),
            "CI_LOG"
        );
        let meta = fs::metadata(skill.join("scripts/run")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o111, 0o111);
    }

    #[test]
    fn one_file_reached_twice_and_equal_text_are_staged_once() {
        let pod = Pod::new();
        fs::remove_file(pod.root.join("CLAUDE.md")).unwrap();
        symlink(pod.root.join("AGENTS.md"), pod.root.join("CLAUDE.md")).unwrap();
        write(&pod.root.join(".claude/rules/same.md"), "REDACT_RULE\n");
        assert_eq!(pod.stage().rules.len(), 2);
        let all = pod.rules().concat();
        assert_eq!(all.matches("WORKSPACE_AGENTS").count(), 1);
        assert_eq!(all.matches("REDACT_RULE").count(), 1);
    }

    #[test]
    fn rules_for_oversight_only_are_left_out_as_for_codex() {
        let pod = Pod::new();
        write(
            &pod.root.join(".claude/rules/operator-decisions.md"),
            "OVERSIGHT_RULE",
        );
        pod.stage();
        assert!(!pod.rules().concat().contains("OVERSIGHT_RULE"));
    }

    #[test]
    fn existing_files_in_the_config_are_kept() {
        let pod = Pod::new();
        let mine = [
            ("AGENTS.md", "MY_AGENTS"),
            ("mcp_config.json", "MY_MCP"),
            ("rules/mine.md", "MY_RULE"),
            ("rules/vogt-00-redact.md", "MY_SAME_NAME"),
            ("rules/vogt-99-old.md", "MY_PREFIX"),
            ("skills/ci-log/SKILL.md", "MY_CI_LOG"),
            ("skills/other/SKILL.md", "MY_OTHER"),
        ];
        for (path, text) in mine {
            write(&pod.config.join(path), text);
        }
        for _ in 0..2 {
            let staged = pod.stage();
            assert_eq!(staged.kept, ["vogt-00-redact.md", "ci-log"]);
            assert_eq!(staged.rules.len(), 2);
            for (path, text) in mine {
                assert_eq!(fs::read_to_string(pod.config.join(path)).unwrap(), text);
            }
        }
    }

    #[test]
    fn a_second_start_refreshes_its_own_files_and_drops_the_gone_ones() {
        let pod = Pod::new();
        write(&pod.skill("gone").join("SKILL.md"), "GONE");
        write(&pod.skill("ci-log").join("old.md"), "OLD");
        let first = pod.stage();
        assert_eq!(pod.stage(), first);
        write(&pod.root.join("AGENTS.md"), "NEW_AGENTS");
        fs::remove_file(pod.root.join(".claude/rules/redact.md")).unwrap();
        fs::remove_dir_all(pod.skill("gone")).unwrap();
        fs::remove_file(pod.skill("ci-log").join("old.md")).unwrap();
        pod.stage();
        let all = pod.rules().concat();
        assert!(all.contains("NEW_AGENTS"), "{all}");
        assert!(!all.contains("WORKSPACE_AGENTS"), "{all}");
        assert!(!all.contains("REDACT_RULE"), "{all}");
        assert_eq!(pod.rules().len(), 2);
        assert!(!pod.config.join("skills/gone").exists());
        assert!(!pod.config.join("skills/ci-log/old.md").exists());
    }

    #[test]
    fn no_guidance_above_the_checkout_writes_nothing() {
        let pod = Pod::empty();
        write(&pod.repo.join("AGENTS.md"), "REPO_AGENTS");
        write(&pod.repo.join(".claude/skills/own/SKILL.md"), "OWN");
        assert_eq!(pod.stage(), Staged::default());
        assert!(!pod.config.exists());
    }

    #[test]
    fn a_cwd_outside_the_workspace_changes_nothing() {
        let pod = Pod::new();
        pod.stage();
        let before = pod.rules();
        assert_eq!(
            stage(&pod.config, &pod.root, &pod.config).unwrap(),
            Staged::default()
        );
        assert_eq!(pod.rules(), before);
    }

    #[test]
    fn a_checkout_skill_does_not_hide_the_workspace_one() {
        let pod = Pod::new();
        write(
            &pod.repo.join(".claude/skills/ci-log/SKILL.md"),
            "REPO_SKILL",
        );
        assert_eq!(pod.stage().skills, ["ci-log"]);
        let text = fs::read_to_string(pod.config.join("skills/ci-log/SKILL.md")).unwrap();
        assert_eq!(text, "CI_LOG");
    }

    #[test]
    fn a_rule_over_agys_limit_is_split_without_losing_text() {
        let pod = Pod::new();
        let lines: String = (0..1500).map(|i| format!("line {i} é\n")).collect();
        let text = format!("{lines}{}", "x".repeat(12_000));
        assert!(text.len() > MAX_RULE_BYTES);
        write(&pod.root.join("AGENTS.md"), &text);
        pod.stage();
        let parts: Vec<String> = pod
            .rules()
            .into_iter()
            .filter(|rule| rule.contains("AGENTS.md at session start"))
            .collect();
        assert_eq!(parts.len(), 2);
        let mut joined = String::new();
        for part in &parts {
            assert!(part.len() <= MAX_RULE_BYTES, "{} bytes", part.len());
            let body = part.split_once("-->\n\n").unwrap().1;
            joined.push_str(body.strip_suffix('\n').unwrap());
        }
        assert_eq!(joined, text);
    }

    #[test]
    fn a_file_too_large_to_read_is_named() {
        let pod = Pod::new();
        let big = "y".repeat(guidance::MAX_FILE_BYTES as usize + 1);
        write(&pod.root.join("AGENTS.md"), &big);
        pod.stage();
        let all = pod.rules().concat();
        assert!(
            all.contains("AGENTS.md` is too large to load here"),
            "{all}"
        );
        assert!(!all.contains("yyyy"));
    }

    #[test]
    fn links_never_bring_in_files_from_elsewhere() {
        let pod = Pod::new();
        let outside = pod.root.parent().unwrap().join("elsewhere");
        let secret = outside.join("secret.md");
        write(&secret, "OUTSIDE_SECRET");
        write(&outside.join("SKILL.md"), "OUTSIDE_SKILL");
        symlink(&secret, pod.root.join(".claude/rules/leak.md")).unwrap();
        symlink(&secret, pod.skill("ci-log").join("leak.md")).unwrap();
        symlink(&outside, pod.skill("linked")).unwrap();
        write(&pod.skill("ci-log").join(".ssh/id"), "KEY");
        assert_eq!(pod.stage().skills, ["ci-log"]);
        assert!(!pod.rules().concat().contains("OUTSIDE_SECRET"));
        let skill = pod.config.join("skills/ci-log");
        assert!(!exists(&skill.join("leak.md")));
        assert!(!exists(&skill.join(".ssh")));
        // A destination that is a link is someone else's.
        symlink(&outside, pod.config.join("skills/second")).unwrap();
        write(&pod.skill("second").join("SKILL.md"), "SECOND");
        assert_eq!(pod.stage().kept, ["second"]);
        assert_eq!(
            fs::read_to_string(outside.join("SKILL.md")).unwrap(),
            "OUTSIDE_SKILL"
        );
    }
}
