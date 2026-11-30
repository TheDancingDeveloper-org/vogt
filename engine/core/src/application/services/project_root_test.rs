//! `project.update` with `root_path` (WI-5008): who may move a project's
//! checkout, the checks the new path must pass (absolute, inside the engine's
//! workspace_root after symlinks, a git checkout of the project's remote), and
//! the audit row that names the old and new paths.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use serde_json::{json, Value};

use crate::adapters::engine::{EngineClient, Transport};
use crate::application::context::{build_context, Built};
use crate::application::projects;
use crate::config::VogtConfig;
use crate::core::{ActorKind, Principal, SequentialIds, StepClock};
use crate::errors::VogtError;
use crate::storage::interface::{DeclaredStore, ReadView};

use super::services_test::{moment, unique};

const REMOTE: &str = "https://github.com/acme/widget";

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "vogt-rootpath-{label}-{}-{}",
        std::process::id(),
        unique()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A git checkout at `dir` whose origin is `remote`.
fn checkout(dir: &Path, remote: &str) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q"]);
    git(dir, &["remote", "add", "origin", remote]);
}

/// An engine reporting `workspace_root`, and naming `eng-over` an oversight
/// session and `eng-work` a worker.
fn engine(workspace_root: &Path) -> EngineClient {
    let root = workspace_root.display().to_string();
    let transport: Transport = Arc::new(move |url, _headers, _body, method| {
        let path = url.split('?').next().unwrap_or(url);
        if method != "GET" {
            return (503, b"{}".to_vec());
        }
        if path == "http://engine/api/status" {
            let body = json!({"storage": {"workspace_root": root, "state_dir": "/s"}});
            return (200, body.to_string().into_bytes());
        }
        for (id, role) in [("eng-over", "oversight"), ("eng-work", "worker")] {
            if path == format!("http://engine/api/sessions/{id}") {
                let body = json!({
                    "id": id, "name": id, "role": role, "activity": "idle",
                    "alive": true, "cwd": "/w",
                });
                return (200, body.to_string().into_bytes());
            }
        }
        (404, b"{}".to_vec())
    });
    EngineClient::new("http://engine", None, Some(transport))
}

struct World {
    ws: PathBuf,
    outside: PathBuf,
    data_dir: PathBuf,
}

fn world() -> World {
    let tmp = scratch("w");
    let ws = tmp.join("Active");
    std::fs::create_dir_all(&ws).unwrap();
    let data_dir = tmp.join("data");
    let mut clock = Some(StepClock::new(moment()));
    let mut ids = Some(SequentialIds::new(Some(tmp.join("ids.json"))).unwrap());
    crate::application::instance::init(&data_dir, &mut clock, &mut ids).unwrap();
    let outside = tmp.join("repos").join("widget");
    checkout(&outside, REMOTE);
    let as_person = open(&data_dir, &ws, person(), Some(engine(&ws)));
    projects::register_op(
        &as_person,
        json!({
            "name": "widget",
            "root_path": outside.display().to_string(),
            "repo_url": REMOTE,
            "reason": "imported",
        }),
    )
    .unwrap();
    World {
        ws,
        outside,
        data_dir,
    }
}

fn person() -> Principal {
    Principal::new("local:test-user", ActorKind::Human, "Test").unwrap()
}

fn agent(engine_id: &str) -> Principal {
    Principal::new(&format!("agent:engine:{engine_id}"), ActorKind::Agent, "S").unwrap()
}

fn open(data_dir: &Path, _ws: &Path, who: Principal, client: Option<EngineClient>) -> Built {
    build_context(
        VogtConfig {
            data_dir: data_dir.to_path_buf(),
            ..VogtConfig::default()
        },
        Some(who),
        Some(StepClock::new(moment())),
        Some(SequentialIds::new(Some(data_dir.parent().unwrap().join("ids.json"))).unwrap()),
        None,
        client,
        None,
        None,
    )
    .unwrap()
}

fn as_who(world: &World, who: Principal) -> Built {
    open(&world.data_dir, &world.ws, who, Some(engine(&world.ws)))
}

fn update(built: &Built, root: &str) -> Result<Value, VogtError> {
    projects::update_op(
        built,
        json!({"slug": "widget", "root_path": root, "reason": "move into the workspace"}),
    )
}

fn stored_root(built: &Built) -> String {
    projects::get_op(built, json!({"slug": "widget"})).unwrap()["project"]["root_path"]
        .as_str()
        .unwrap()
        .to_string()
}

fn refused_with(result: Result<Value, VogtError>, needle: &str) {
    let error = result.expect_err("refused");
    assert!(error.to_string().contains(needle), "{error}");
}

#[test]
fn a_person_moves_the_checkout_into_the_workspace_and_it_is_audited() {
    let world = world();
    let inside = world.ws.join("widget");
    checkout(&inside, &format!("{REMOTE}.git"));
    let built = as_who(&world, person());
    let out = update(&built, &inside.display().to_string()).unwrap();
    assert_eq!(out["project"]["root_path"], inside.display().to_string());
    assert_eq!(stored_root(&built), inside.display().to_string());

    let Built::StepSequential(ctx) = &built else {
        panic!("expected a step clock");
    };
    let events = ctx
        .declared
        .read()
        .unwrap()
        .list_events(0, 50, None)
        .unwrap();
    let summary = &events
        .iter()
        .rev()
        .find(|event| event.kind == "project.updated")
        .expect("the move is audited")
        .summary;
    assert_eq!(
        summary["root_path"],
        json!({"from": world.outside.display().to_string(), "to": inside.display().to_string()})
    );
}

#[test]
fn an_oversight_session_may_move_it_and_a_worker_may_not() {
    let world = world();
    let inside = world.ws.join("widget");
    checkout(&inside, REMOTE);
    let target = inside.display().to_string();

    refused_with(
        update(&as_who(&world, agent("eng-work")), &target),
        "only a person, or an oversight session",
    );
    refused_with(
        update(&as_who(&world, agent("eng-unknown")), &target),
        "only a person, or an oversight session",
    );
    let oversight = as_who(&world, agent("eng-over"));
    update(&oversight, &target).unwrap();
    assert_eq!(stored_root(&oversight), target);
}

#[test]
fn paths_session_start_would_refuse_are_refused_here() {
    let world = world();
    let built = as_who(&world, person());

    refused_with(update(&built, "Active/widget"), "must be an absolute path");
    refused_with(
        update(&built, &world.outside.display().to_string()),
        "escapes workspace_root",
    );
    refused_with(
        update(&built, &world.ws.join("missing").display().to_string()),
        "is refused",
    );
    // A symlink inside the workspace that points out of it.
    let link = world.ws.join("sneaky");
    std::os::unix::fs::symlink(&world.outside, &link).unwrap();
    refused_with(
        update(&built, &link.display().to_string()),
        "escapes workspace_root via symlink",
    );
    assert_eq!(stored_root(&built), world.outside.display().to_string());
}

#[test]
fn the_path_must_be_a_checkout_of_the_projects_remote() {
    let world = world();
    let built = as_who(&world, person());

    let plain = world.ws.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    refused_with(
        update(&built, &plain.display().to_string()),
        "not a git checkout with an origin",
    );
    let other = world.ws.join("other");
    checkout(&other, "https://github.com/acme/gadget");
    refused_with(
        update(&built, &other.display().to_string()),
        "is a clone of https://github.com/acme/gadget",
    );
    assert_eq!(stored_root(&built), world.outside.display().to_string());
}

#[test]
fn no_engine_means_the_path_cannot_be_checked() {
    let world = world();
    let inside = world.ws.join("widget");
    checkout(&inside, REMOTE);
    let built = open(&world.data_dir, &world.ws, person(), None);
    refused_with(
        update(&built, &inside.display().to_string()),
        "no session engine is configured",
    );
}

thread_local! {
    static LOCAL_ORIGIN: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// The real cloner, pointed at a local bare repository instead of the forge.
fn clone_from_local(
    request: &crate::adapters::git::CloneRequest,
) -> Result<crate::adapters::git::CloneOutcome, VogtError> {
    let origin = LOCAL_ORIGIN.with(|origin| origin.borrow().clone()).unwrap();
    crate::adapters::git::clone_repository(&crate::adapters::git::CloneRequest {
        remote: origin.display().to_string(),
        destination: request.destination.clone(),
        token: None,
        helper_dir: request.helper_dir.clone(),
    })
}

/// A bare origin with one commit on `main`.
fn bare_origin(tmp: &Path) -> PathBuf {
    let seed = tmp.join("seed");
    std::fs::create_dir_all(&seed).unwrap();
    git(&seed, &["init", "-q", "-b", "main"]);
    git(&seed, &["config", "user.email", "seed@vogt.invalid"]);
    git(&seed, &["config", "user.name", "seed"]);
    std::fs::write(seed.join("README"), "r").unwrap();
    git(&seed, &["add", "README"]);
    git(&seed, &["commit", "-qm", "init"]);
    git(tmp, &["clone", "-q", "--bare", "seed", "origin.git"]);
    tmp.join("origin.git")
}

fn importing_world() -> (Built, PathBuf) {
    let tmp = scratch("import");
    let ws = tmp.join("Active");
    std::fs::create_dir_all(&ws).unwrap();
    LOCAL_ORIGIN.with(|origin| *origin.borrow_mut() = Some(bare_origin(&tmp)));
    let data_dir = tmp.join("data");
    let mut clock = Some(StepClock::new(moment()));
    let mut ids = Some(SequentialIds::new(Some(tmp.join("ids.json"))).unwrap());
    crate::application::instance::init(&data_dir, &mut clock, &mut ids).unwrap();
    let Built::StepSequential(mut ctx) = open(&data_dir, &ws, person(), Some(engine(&ws))) else {
        panic!("expected a step clock");
    };
    ctx.cloner = clone_from_local;
    (Built::StepSequential(ctx), ws)
}

#[test]
fn an_import_clones_under_the_engines_workspace_root() {
    let (built, ws) = importing_world();
    let out = projects::import_op(
        &built,
        json!({"repo": "acme/widget", "consolidate": false, "reason": "import"}),
    )
    .unwrap();
    let expected = ws.join("widget");
    assert_eq!(out["root_path"], expected.display().to_string());
    assert_eq!(out["project"]["root_path"], expected.display().to_string());
    assert!(expected.join(".git").exists());
    assert!(expected.join("README").exists());
    // The cwd check session_start applies accepts it.
    vogt_engine_contract::workspace_path::resolve_existing_allow_absolute(
        &ws,
        &expected.display().to_string(),
    )
    .unwrap();
}

#[test]
fn an_import_never_writes_into_an_occupied_directory() {
    let (built, ws) = importing_world();
    let occupied = ws.join("gadget");
    std::fs::create_dir_all(&occupied).unwrap();
    std::fs::write(occupied.join("notes.txt"), "mine").unwrap();
    let error = projects::import_op(
        &built,
        json!({"repo": "acme/gadget", "consolidate": false, "reason": "import"}),
    )
    .unwrap_err();
    assert!(matches!(error, VogtError::Conflict(_)), "{error:?}");
    assert_eq!(
        std::fs::read_to_string(occupied.join("notes.txt")).unwrap(),
        "mine"
    );
    assert!(!occupied.join(".git").exists());
}

#[test]
fn with_no_engine_an_import_uses_the_import_root() {
    let tmp = scratch("noengine");
    let data_dir = tmp.join("data");
    let mut clock = Some(StepClock::new(moment()));
    let mut ids = Some(SequentialIds::new(Some(tmp.join("ids.json"))).unwrap());
    crate::application::instance::init(&data_dir, &mut clock, &mut ids).unwrap();
    LOCAL_ORIGIN.with(|origin| *origin.borrow_mut() = Some(bare_origin(&tmp)));
    let Built::StepSequential(mut ctx) = open(&data_dir, &tmp, person(), None) else {
        panic!("expected a step clock");
    };
    ctx.cloner = clone_from_local;
    let built = Built::StepSequential(ctx);
    let out = projects::import_op(
        &built,
        json!({"repo": "acme/widget", "consolidate": false, "reason": "import"}),
    )
    .unwrap();
    assert_eq!(
        out["root_path"],
        data_dir.join("repos").join("widget").display().to_string()
    );
}
