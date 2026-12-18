//! Kubernetes lifecycle support for opted-in session templates.
use crate::{
    config::SessionTemplate,
    error::{ApiError, Result},
    session_backend::SessionBackend,
    session_cache::{self, CacheProvisioner, HttpCacheProvisioner},
    session_tailnet::{self, HttpTailnetMinter, TailnetKey, TailnetMinter},
};
use k8s_openapi::api::core::v1::{
    Affinity, AppArmorProfile, Capabilities, ConfigMapEnvSource, ConfigMapVolumeSource, Container,
    EmptyDirVolumeSource, EnvFromSource, EnvVar, EnvVarSource, ExecAction, HostPathVolumeSource,
    Lifecycle, LifecycleHandler, NodeAffinity, NodeSelector, NodeSelectorRequirement,
    NodeSelectorTerm, PersistentVolumeClaimVolumeSource, Pod, PodSecurityContext, PodSpec,
    PreferredSchedulingTerm, ResourceRequirements, SeccompProfile, Secret, SecretEnvSource,
    SecretKeySelector, SecretVolumeSource, SecurityContext, Toleration, Volume, VolumeMount,
};
use k8s_openapi::{apimachinery::pkg::apis::meta::v1::OwnerReference, ByteString};
use kube::config::{KubeConfigOptions, Kubeconfig};
use kube::{
    api::{Api, DeleteParams, ListParams, LogParams, ObjectMeta, PostParams, Preconditions},
    Client, Config as KubeConfig,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use uuid::Uuid;
#[cfg(test)]
use vogt_engine_contract::source::LandingMode;
use vogt_engine_contract::source::{SourceDescriptor, SourceLocation};

/// What one session template changes about its pod. An unset field keeps the
/// deployment default; a set resource map is merged over the default map key
/// by key, so a policy that leaves out `ephemeral-storage` keeps its cap.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PodTemplatePolicy {
    #[serde(default)]
    pub resource_requests:
        Option<BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>>,
    #[serde(default)]
    pub resource_limits:
        Option<BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>>,
    #[serde(default)]
    pub node_selector: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub affinity: Option<Affinity>,
    /// How long this template's pods may run before the kubelet stops them
    /// (`activeDeadlineSeconds`). Unset keeps the deployment default.
    #[serde(default)]
    pub active_deadline_seconds: Option<i64>,
    /// Whether this template's pods get a tailnet sidecar of their own
    /// (WI-4715). Takes effect only while `ENGINE_POD_TAILNET` is on.
    #[serde(default)]
    pub tailnet: bool,
    /// This template's size limit on the work tree, workspace tree and private
    /// tool cache `emptyDir`s (WI-5564), over `ENGINE_POD_WORK_SIZE_LIMIT`.
    /// A Rust or C++ template whose `target/` outgrows the deployment's 30Gi
    /// sets it higher; an empty string leaves those volumes unbounded. When it
    /// raises the limit and the policy names no `ephemeral-storage` limit of
    /// its own, the pod's `ephemeral-storage` limit rises by the same amount,
    /// so the larger volume is not evicted by the pod-wide cap instead.
    #[serde(default)]
    pub work_size_limit: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PodConfig {
    pub namespace: String,
    pub kubeconfig: Option<std::path::PathBuf>,
    pub engine_endpoint: String,
    /// MCP endpoint used by agent clients inside a session pod.
    #[serde(default)]
    pub mcp_url: Option<String>,
    pub default_image: String,
    pub connect_timeout: Duration,
    /// How long a running pod may go without an agent heartbeat.
    #[serde(default = "default_heartbeat_timeout")]
    pub heartbeat_timeout: Duration,
    /// Default resource policy; values are copied verbatim into the pod.
    pub resource_requests:
        BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>,
    pub resource_limits: BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>,
    /// Labels every session pod must carry (`ENGINE_POD_NODE_SELECTOR`,
    /// comma-separated `KEY=VALUE`). A template policy may add keys; a key the
    /// deployment set cannot be given a different value.
    pub node_selector: BTreeMap<String, String>,
    /// The cache claim and node are deployment policy rather than pod logic.
    pub cache_pvc: String,
    pub cache_node: String,
    pub cache_env_config_map: String,
    pub cache_secret: String,
    pub kache_config_map: String,
    /// Per-template overrides, keyed by template name (WI-3166). A template
    /// with no entry gets the defaults above.
    #[serde(default)]
    pub template_policies: BTreeMap<String, PodTemplatePolicy>,
    /// Node directories mounted read-only as seeds beside the private cache
    /// (WI-3181). A `hostPath` is refused by the restricted Pod Security
    /// Standard, so these stay empty until the session namespace is relaxed
    /// for them; they are never writable (WI-3242).
    #[serde(default)]
    pub cargo_seed_host_path: Option<String>,
    #[serde(default)]
    pub pnpm_seed_host_path: Option<String>,
    /// A seed path must be at or under one of these directories (and never
    /// under a sensitive root, whatever is listed here).
    #[serde(default = "default_seed_allowed_prefixes")]
    pub seed_allowed_prefixes: Vec<String>,
    /// sccache S3-compatible endpoint, passed as `SCCACHE_ENDPOINT`. The
    /// credentials come from `cache_secret`, not from here.
    #[serde(default)]
    pub sccache_endpoint: Option<String>,
    /// The trusted kache provisioner (`ENGINE_POD_CACHE_PROVISIONER_URL`).
    /// When set, every pod gets a bucket and write key of its own and
    /// `cache_secret` must hold only the shared read-only key; unset, pods get
    /// the shared read-only key alone (WI-3242). See [`crate::session_cache`].
    #[serde(default)]
    pub cache_provisioner_url: Option<String>,
    /// File holding the engine's bearer for the provisioner (a projected
    /// ServiceAccount token); read on every call.
    #[serde(default)]
    pub cache_provisioner_token_file: Option<String>,
    pub cli: String,
    pub extra_ca_file: Option<String>,
    pub priority_class: Option<String>,
    /// Hostnames the scheduler should prefer, with a weight 1..=100 each
    /// (`ENGINE_POD_PREFERRED_NODES=winrarhost4:100,winrarhost1:50`, WI-3343).
    /// Added to every pod as preferred node affinity on top of the template
    /// policy's own; ignored by the scheduler while `cache_node` pins the pod
    /// by `nodeName`.
    #[serde(default)]
    pub preferred_nodes: Vec<(String, i32)>,
    /// Hostnames no session pod may land on (`ENGINE_POD_EXCLUDED_NODES`),
    /// ANDed into every required node-affinity term of the pod.
    #[serde(default)]
    pub excluded_nodes: Vec<String>,
    /// Tolerations for every session pod (`ENGINE_POD_TOLERATIONS`, a JSON
    /// array of Kubernetes tolerations), e.g. Node B's `estate/dedicated`.
    #[serde(default)]
    pub tolerations: Vec<Toleration>,
    pub service_account: String,
    /// Secret holding registry credentials for the session image, if private.
    #[serde(default)]
    pub image_pull_secret: Option<String>,
    /// How often the reconciler compares the cluster with the engine's
    /// sessions (`ENGINE_POD_RECONCILE_TIMEOUT`).
    #[serde(default = "default_reconcile_interval")]
    pub reconcile_interval: Duration,
    /// How long a pod may sit Pending (unschedulable, pulling) before its
    /// session is ended.
    #[serde(default = "default_pending_timeout")]
    pub pending_timeout: Duration,
    /// How long a pod the scheduler has reported `Unschedulable` may sit
    /// Pending before its session is ended with the scheduler's reason
    /// (`ENGINE_POD_UNSCHEDULABLE_TIMEOUT`). Never longer than
    /// `pending_timeout`: a pod still pulling its image keeps the longer wait.
    #[serde(default = "default_unschedulable_timeout")]
    pub unschedulable_timeout: Duration,
    /// How long a session pod may run before the kubelet terminates it
    /// (`activeDeadlineSeconds`, default 12 h). Zero leaves the deadline
    /// unset; a template policy may override it.
    #[serde(default = "default_session_deadline")]
    pub session_deadline: Duration,
    /// The size limit on a session pod's home, `/tmp` and run `emptyDir`
    /// volumes (`ENGINE_POD_TMP_SIZE_LIMIT`, default 10Gi). The kubelet evicts
    /// a pod that writes past it, so one session cannot fill the node's disk.
    /// Empty leaves these volumes unbounded.
    #[serde(default = "default_tmp_size_limit")]
    pub tmp_size_limit: Option<k8s_openapi::apimachinery::pkg::api::resource::Quantity>,
    /// The size limit on the `session-home` `emptyDir` alone
    /// (`ENGINE_POD_HOME_SIZE_LIMIT`). Unset it follows `tmp_size_limit`
    /// (10Gi); set, it is independent of it, so ops can raise home (build dirs under `$HOME`)
    /// without raising `/tmp` and the run dir. Empty leaves it unbounded.
    /// `None` (unset) follows `tmp_size_limit`; `Some(None)` is unbounded.
    #[serde(default)]
    pub home_size_limit: Option<Option<k8s_openapi::apimachinery::pkg::api::resource::Quantity>>,
    /// The size limit on the work tree, the workspace tree and the private
    /// tool cache `emptyDir`s (`ENGINE_POD_WORK_SIZE_LIMIT`, default 30Gi).
    /// These hold real build output (a Rust `target/` is tens of GiB), so they
    /// get a larger cap than the small volumes. Keep it under the pod's
    /// `ephemeral-storage` limit (40Gi by default). Empty leaves them unbounded.
    #[serde(default = "default_work_size_limit")]
    pub work_size_limit: Option<k8s_openapi::apimachinery::pkg::api::resource::Quantity>,
    /// How long an adopted pod's agent has to dial in again after an engine
    /// restart before the pod is given up as lost.
    #[serde(default = "default_reconnect_timeout")]
    pub reconnect_timeout: Duration,
    /// How long a pod with no live or hibernated session behind it may stay
    /// unowned, counted from the sweep that first found it so (not from its
    /// creation), before the reconciler deletes it (`ENGINE_POD_ORPHAN_TTL`,
    /// default 1 h, WI-4233). Only a pod covered by the session's latest
    /// salvage report is deleted. Zero never deletes orphans.
    #[serde(default = "default_orphan_ttl")]
    pub orphan_ttl: Duration,
    /// The read-only workspace tree every session pod gets (WI-3373/WI-3374);
    /// unset keeps the pre-feature spec.
    #[serde(default)]
    pub workspace: Option<PodWorkspace>,
    /// Names this engine deployment. Every pod it creates carries it as the
    /// `vogt.engine` label, and the reconciler lists and deletes only pods
    /// that carry its own, so engines sharing a namespace (dev and prod, or an
    /// old process during a rollout) never touch each other's pods. Keep it
    /// stable for a deployment and distinct between deployments.
    #[serde(default = "default_engine_id")]
    pub engine_id: String,
    /// Per-pod tailnet identity (`ENGINE_POD_TAILNET=1`, WI-4715): a template
    /// whose policy sets `tailnet: true` gets a tailscale sidecar with a key
    /// the engine mints for that pod. Unset keeps the pre-feature spec. Holds
    /// no credential; see [`crate::session_tailnet`].
    #[serde(default)]
    pub tailnet: Option<crate::session_tailnet::PodTailnet>,
    /// Where a session may be placed and what it may ask for (WI-5002),
    /// seeded from `ENGINE_POD_PLACEMENT` and changeable by a person while
    /// the engine runs. Clones share it.
    #[serde(skip)]
    pub placement: Arc<crate::pod_placement::LivePlacement>,
}
/// The read-only workspace tree every session pod gets (WI-3373) and the
/// writable per-pod clone beneath it (WI-3374). Off unless
/// `ENGINE_POD_WORKSPACE=1`: a deployment that does not opt in keeps the
/// pre-feature pod spec exactly.
///
/// The tree is the engine's own installed workspace (`source`), served to the
/// pod as a filtered tarball (WI-4127). The pod never clones a repository: the
/// private configuration repository and the Forgejo skills repository cannot
/// be read anonymously, and their credentials must not reach a session pod.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct PodWorkspace {
    /// Where the tree is mounted in the session container. The clone goes in
    /// `session/` beneath it, on its own writable emptyDir, so the workspace
    /// files are ancestors of the session's cwd as they are on a host.
    pub dir: String,
    /// Absolute path, on the engine's own filesystem, of the installed
    /// workspace tree to snapshot. The engine's `agent-workspace-config` init
    /// container writes it into the shared agent-config `emptyDir`.
    pub source: String,
    /// Cap on the uncompressed snapshot, enforced by the engine.
    pub max_bytes: u64,
}

/// The workspace tree's default mount path, beside the image's empty
/// `/home/vogt/Working` it replaces.
pub const DEFAULT_WORKSPACE_DIR: &str = "/home/vogt/Working";
/// Where the session's clone lives inside the workspace tree. The init
/// container creates it in the workspace volume, so the nested writable mount
/// has a mount point; the session container only ever sees it writable.
pub const WORKSPACE_SESSION_DIR: &str = "session";
/// Where design docs and other notes go inside the workspace tree
/// (`~/Working/notes`, as the `design-breakdown` skill says). The workspace
/// tree is mounted read-only, so this is its own nested writable emptyDir;
/// the init container creates the mount point. Pod-local: it goes with the pod.
pub const WORKSPACE_NOTES_DIR: &str = "notes";
const NOTES_VOLUME: &str = "session-notes";

impl PodWorkspace {
    /// The clone root: `<dir>/session`.
    pub fn session_dir(&self) -> String {
        format!("{}/{WORKSPACE_SESSION_DIR}", self.dir.trim_end_matches('/'))
    }

    /// The notes directory: `<dir>/notes`.
    pub fn notes_dir(&self) -> String {
        format!("{}/{WORKSPACE_NOTES_DIR}", self.dir.trim_end_matches('/'))
    }
}

/// A workspace mount is an absolute, normalised path strictly under the
/// session home: the home itself is the writable emptyDir the nested session
/// mount hangs from, and a path outside it would make the guidance walk and
/// the nested mount disagree with the image's layout.
fn validate_workspace_dir(raw: &str) -> Result<()> {
    let bad = |why: &str| {
        Err(ApiError::Config(format!(
            "ENGINE_POD_WORKSPACE_DIR {why}: {raw:?}"
        )))
    };
    let Some(rest) = raw.strip_prefix('/') else {
        return bad("must be an absolute path");
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() || rest.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return bad("must be a normalised path");
    }
    let path = format!("/{rest}");
    if path == HOME_MOUNT || !under(&path, HOME_MOUNT) {
        return bad("must be under the session home (/home/vogt)");
    }
    Ok(())
}

/// The engine-side source of the workspace snapshot is a normalised absolute
/// path. It is not required to exist yet at config time: the engine reports an
/// unavailable snapshot if the installed tree is missing.
fn validate_workspace_source(raw: &str) -> Result<()> {
    let bad = |why: &str| {
        Err(ApiError::Config(format!(
            "ENGINE_POD_WORKSPACE_SOURCE {why}: {raw:?}"
        )))
    };
    let Some(rest) = raw.strip_prefix('/') else {
        return bad("must be an absolute path");
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() || rest.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return bad("must be a normalised path");
    }
    Ok(())
}

/// Where a node's seed directories may live unless the deployment says so.
fn default_seed_allowed_prefixes() -> Vec<String> {
    [
        "/srv",
        "/mnt",
        "/data",
        "/opt",
        "/var/cache",
        "/var/lib/vogt",
    ]
    .map(String::from)
    .to_vec()
}

/// Node roots a seed can never be mounted from, even if an allowed prefix
/// would cover them.
const SENSITIVE_SEED_ROOTS: &[&str] = &[
    "/etc",
    "/proc",
    "/sys",
    "/dev",
    "/boot",
    "/root",
    "/run",
    "/var/run",
    "/var/lib/kubelet",
    "/var/lib/containerd",
    "/var/lib/docker",
];

fn under(path: &str, root: &str) -> bool {
    path == root || path.strip_prefix(root).is_some_and(|r| r.starts_with('/'))
}

/// A seed host path: absolute, normalised (no `.`/`..`/empty segments), not
/// `/`, outside the sensitive roots and under an allowed prefix.
fn validate_seed_path(name: &str, path: &str, allowed: &[String]) -> Result<()> {
    let bad = |why: &str| Err(ApiError::Config(format!("{name} {why}: {path:?}")));
    let Some(rest) = path.strip_prefix('/') else {
        return bad("must be an absolute path");
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if rest.is_empty() {
        return bad("must not be the node root");
    }
    if rest.split('/').any(|s| matches!(s, "" | "." | "..")) {
        return bad("must not contain empty, `.` or `..` segments");
    }
    let path = format!("/{rest}");
    if SENSITIVE_SEED_ROOTS.iter().any(|r| under(&path, r)) {
        return bad("is under a sensitive node directory");
    }
    if !allowed
        .iter()
        .any(|a| under(&path, a.trim_end_matches('/')))
    {
        return bad(&format!(
            "must be under one of ENGINE_POD_SEED_ALLOWED_PREFIXES ({})",
            allowed.join(", ")
        ));
    }
    Ok(())
}

/// The sccache endpoint: an http(s) URL with a host and no userinfo, so no
/// credential rides in the pod env (those come from the cache secret).
fn validate_sccache_endpoint(raw: &str) -> Result<()> {
    let bad = |why: &str| {
        Err(ApiError::Config(format!(
            "ENGINE_POD_SCCACHE_ENDPOINT {why}"
        )))
    };
    let Ok(url) = url::Url::parse(raw) else {
        return bad("is not a valid URL");
    };
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return bad("must be an http(s) URL with a host");
    }
    if !url.username().is_empty() || url.password().is_some() {
        return bad("must not carry credentials (userinfo)");
    }
    Ok(())
}

fn is_hostname_key(key: &str) -> bool {
    key == "kubernetes.io/hostname"
}

/// `nodeName` binds the pod to the cache node and skips the scheduler, so a
/// template's selector or affinity cannot move it; the kubelet then fails the
/// pod instead. Refuse a policy whose hostname constraint excludes that node.
fn check_policy_against_node(template: &str, p: &PodTemplatePolicy, node: &str) -> Result<()> {
    if node.is_empty() {
        return Ok(());
    }
    let conflict = |what: &str| {
        Err(ApiError::Config(format!(
            "ENGINE_POD_TEMPLATE_POLICIES[{template}]: {what} conflicts with \
             ENGINE_POD_CACHE_NODE={node}; the pod is pinned by nodeName, which \
             wins over scheduling"
        )))
    };
    if let Some(h) = p
        .node_selector
        .as_ref()
        .and_then(|s| s.get("kubernetes.io/hostname"))
    {
        if h != node {
            return conflict("node_selector kubernetes.io/hostname");
        }
    }
    let required = p
        .affinity
        .as_ref()
        .and_then(|a| a.node_affinity.as_ref())
        .and_then(|n| {
            n.required_during_scheduling_ignored_during_execution
                .as_ref()
        });
    if let Some(sel) = required {
        // Terms are ORed: the pod is only excluded if every term excludes it.
        let excluded = |t: &k8s_openapi::api::core::v1::NodeSelectorTerm| {
            let by_expr = t.match_expressions.iter().flatten().any(|e| {
                is_hostname_key(&e.key)
                    && match e.operator.as_str() {
                        "In" => !e.values.iter().flatten().any(|v| v == node),
                        "NotIn" => e.values.iter().flatten().any(|v| v == node),
                        _ => false,
                    }
            });
            let by_field = t.match_fields.iter().flatten().any(|e| {
                e.key == "metadata.name"
                    && match e.operator.as_str() {
                        "In" => !e.values.iter().flatten().any(|v| v == node),
                        "NotIn" => e.values.iter().flatten().any(|v| v == node),
                        _ => false,
                    }
            });
            by_expr || by_field
        };
        if !sel.node_selector_terms.is_empty() && sel.node_selector_terms.iter().all(excluded) {
            return conflict("required node affinity");
        }
    }
    Ok(())
}

fn hostname_requirement(operator: &str, nodes: &[String]) -> NodeSelectorRequirement {
    NodeSelectorRequirement {
        key: "kubernetes.io/hostname".into(),
        operator: operator.into(),
        values: Some(nodes.to_vec()),
    }
}

/// `key=value,key=value` labels every session pod must carry. A repeated key
/// is refused rather than silently keeping the last value.
fn parse_node_selector(raw: &str) -> Result<BTreeMap<String, String>> {
    let bad = |item: &str| {
        ApiError::Config(format!(
            "ENGINE_POD_NODE_SELECTOR: {item:?} is not KEY=VALUE"
        ))
    };
    let mut selector = BTreeMap::new();
    for item in raw.split(',').map(str::trim).filter(|i| !i.is_empty()) {
        let (key, value) = item.split_once('=').ok_or_else(|| bad(item))?;
        let (key, value) = (key.trim(), value.trim());
        if key.is_empty() || value.is_empty() {
            return Err(bad(item));
        }
        if selector
            .insert(key.to_string(), value.to_string())
            .is_some()
        {
            return Err(ApiError::Config(format!(
                "ENGINE_POD_NODE_SELECTOR: {key:?} is set more than once"
            )));
        }
    }
    Ok(selector)
}

/// `name:weight,name:weight` with weight 1..=100 (default 1 when omitted).
fn parse_preferred_nodes(raw: &str) -> Result<Vec<(String, i32)>> {
    let bad = |item: &str| {
        ApiError::Config(format!(
            "ENGINE_POD_PREFERRED_NODES: {item:?} is not NAME[:WEIGHT] with weight 1..=100"
        ))
    };
    raw.split(',')
        .map(str::trim)
        .filter(|i| !i.is_empty())
        .map(|item| {
            let (name, weight) = match item.split_once(':') {
                Some((n, w)) => (n.trim(), w.trim().parse::<i32>().map_err(|_| bad(item))?),
                None => (item, 1),
            };
            if name.is_empty() || !(1..=100).contains(&weight) {
                return Err(bad(item));
            }
            Ok((name.to_string(), weight))
        })
        .collect()
}

/// The pod's labels: the deployment's hard selector, plus any key a template
/// policy adds. Startup validation refuses a policy that changes a deployment
/// key, so this keeps the deployment's value on a collision.
fn merged_node_selector(
    cfg: &PodConfig,
    policy: Option<&PodTemplatePolicy>,
) -> BTreeMap<String, String> {
    let mut selector = cfg.node_selector.clone();
    if let Some(policy_selector) = policy.and_then(|p| p.node_selector.as_ref()) {
        for (key, value) in policy_selector {
            selector.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    selector
}

/// The pod's affinity: the template policy's, plus the deployment's preferred
/// nodes (one weighted term each) and excluded nodes (a `NotIn` hostname
/// expression added to every required term, since terms are ORed).
fn merged_affinity(cfg: &PodConfig, policy: Option<&PodTemplatePolicy>) -> Option<Affinity> {
    let mut affinity = policy.and_then(|p| p.affinity.clone());
    if cfg.preferred_nodes.is_empty() && cfg.excluded_nodes.is_empty() {
        return affinity;
    }
    let a = affinity.get_or_insert_with(Affinity::default);
    let n = a.node_affinity.get_or_insert_with(NodeAffinity::default);
    for (node, weight) in &cfg.preferred_nodes {
        n.preferred_during_scheduling_ignored_during_execution
            .get_or_insert_with(Vec::new)
            .push(PreferredSchedulingTerm {
                weight: *weight,
                preference: NodeSelectorTerm {
                    match_expressions: Some(vec![hostname_requirement(
                        "In",
                        std::slice::from_ref(node),
                    )]),
                    match_fields: None,
                },
            });
    }
    if !cfg.excluded_nodes.is_empty() {
        let exclude = hostname_requirement("NotIn", &cfg.excluded_nodes);
        let sel = n
            .required_during_scheduling_ignored_during_execution
            .get_or_insert_with(|| NodeSelector {
                node_selector_terms: Vec::new(),
            });
        if sel.node_selector_terms.is_empty() {
            sel.node_selector_terms.push(NodeSelectorTerm::default());
        }
        for term in &mut sel.node_selector_terms {
            term.match_expressions
                .get_or_insert_with(Vec::new)
                .push(exclude.clone());
        }
    }
    affinity
}

fn default_reconnect_timeout() -> Duration {
    Duration::from_secs(120)
}
fn default_orphan_ttl() -> Duration {
    Duration::from_secs(3600)
}
fn default_heartbeat_timeout() -> Duration {
    Duration::from_secs(60)
}
/// The label that marks which engine deployment owns a session pod.
pub const ENGINE_LABEL: &str = "vogt.engine";
/// The pod label a tier session carries, and its value (WI-4814). The label
/// is engine-owned: a caller's `spec.env` can never add it.
pub const TIER_LABEL: &str = "vogt.dev/tier";
pub const ESTATE_ADMIN_LABEL_VALUE: &str = "estate-admin";
pub const DEFAULT_ENGINE_ID: &str = "vogt-engine";
fn default_engine_id() -> String {
    DEFAULT_ENGINE_ID.into()
}
/// This engine's identity as the pod backend labels its pods: the sanitized
/// `ENGINE_POD_ENGINE_ID`, or the default. Read the same way as
/// [`PodConfig::from_lookup`], so it works when pods are not configured.
pub fn engine_identity_from_env() -> String {
    std::env::var("ENGINE_POD_ENGINE_ID")
        .or_else(|_| std::env::var("VOGT_ENGINE_POD_ENGINE_ID"))
        .map(|raw| sanitize_engine_id(raw.trim()))
        .unwrap_or_else(|_| DEFAULT_ENGINE_ID.into())
}
/// Make an operator-supplied engine id a valid label value (at most 63
/// characters of `[A-Za-z0-9._-]`, starting and ending alphanumeric); an id
/// that leaves nothing falls back to the default.
pub fn sanitize_engine_id(raw: &str) -> String {
    let kept: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(63)
        .collect();
    let kept = kept.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if kept.is_empty() {
        default_engine_id()
    } else {
        kept.to_string()
    }
}

/// Make a project identity safe to use as a Kubernetes label value (at most
/// 63 characters of `[A-Za-z0-9._-]`, starting and ending alphanumeric).
/// Repository identities may contain URL punctuation, so replace anything
/// outside the label alphabet rather than passing it through to the API.
pub fn sanitize_project_label(raw: &str) -> String {
    let kept: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(63)
        .collect();
    let kept = kept.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if kept.is_empty() {
        "project".into()
    } else {
        kept.to_string()
    }
}

fn source_url(source: &SourceDescriptor) -> &str {
    match &source.location {
        SourceLocation::Git { url, .. } => url,
        SourceLocation::Graft { endpoint, .. } => endpoint,
    }
}
/// The label selector for the pods this engine owns.
pub fn session_pod_selector(cfg: &PodConfig) -> String {
    format!("vogt.session,{ENGINE_LABEL}={}", cfg.engine_id)
}
/// Whether the pod carries this engine's label.
pub fn pod_is_ours(pod: &Pod, cfg: &PodConfig) -> bool {
    pod.metadata
        .labels
        .as_ref()
        .and_then(|l| l.get(ENGINE_LABEL))
        .is_some_and(|v| v == &cfg.engine_id)
}
fn default_reconcile_interval() -> Duration {
    Duration::from_secs(15)
}
fn default_pending_timeout() -> Duration {
    Duration::from_secs(600)
}
fn default_unschedulable_timeout() -> Duration {
    Duration::from_secs(120)
}
fn default_session_deadline() -> Duration {
    Duration::from_secs(12 * 60 * 60)
}
fn default_tmp_size_limit() -> Option<k8s_openapi::apimachinery::pkg::api::resource::Quantity> {
    Some(k8s_openapi::apimachinery::pkg::api::resource::Quantity(
        "10Gi".into(),
    ))
}
/// 30Gi, under the pod's default 40Gi `ephemeral-storage` limit, so one work
/// volume at its cap cannot on its own push the pod past that limit.
fn default_work_size_limit() -> Option<k8s_openapi::apimachinery::pkg::api::resource::Quantity> {
    Some(k8s_openapi::apimachinery::pkg::api::resource::Quantity(
        "30Gi".into(),
    ))
}
/// A Kubernetes quantity the `emptyDir` `sizeLimit` accepts: a whole or
/// decimal number with an optional binary (`Ki`..`Ei`) or decimal (`k`, `M`,
/// `G`, `T`, `P`, `E`) suffix. Anything else is refused at startup rather than
/// as an API error on every session pod.
fn is_size_quantity(value: &str) -> bool {
    let digits = value.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let suffix = &value[digits.len()..];
    let number_ok = !digits.is_empty()
        && digits.chars().all(|c| c.is_ascii_digit() || c == '.')
        && digits.chars().filter(|&c| c == '.').count() <= 1
        && digits.chars().any(|c| c.is_ascii_digit());
    let suffix_ok = matches!(
        suffix,
        "" | "Ki" | "Mi" | "Gi" | "Ti" | "Pi" | "Ei" | "k" | "M" | "G" | "T" | "P" | "E"
    );
    number_ok && suffix_ok
}
/// An `emptyDir` bounded by the deployment's `tmp_size_limit`, so a session
/// that fills it is evicted rather than filling the node's disk.
fn bounded_empty_dir(cfg: &PodConfig) -> EmptyDirVolumeSource {
    EmptyDirVolumeSource {
        size_limit: cfg.tmp_size_limit.clone(),
        ..Default::default()
    }
}
/// The `session-home` `emptyDir`, bounded by `home_size_limit`.
fn bounded_home_dir(cfg: &PodConfig) -> EmptyDirVolumeSource {
    EmptyDirVolumeSource {
        size_limit: cfg
            .home_size_limit
            .clone()
            .unwrap_or_else(|| cfg.tmp_size_limit.clone()),
        ..Default::default()
    }
}
/// An `emptyDir` for build output and the workspace tree, bounded by the
/// work limit ([`effective_work_size_limit`]) instead of the smaller
/// `tmp_size_limit`.
fn bounded_work_dir(
    limit: &Option<k8s_openapi::apimachinery::pkg::api::resource::Quantity>,
) -> EmptyDirVolumeSource {
    EmptyDirVolumeSource {
        size_limit: limit.clone(),
        ..Default::default()
    }
}
/// The image's checkpoint script (`deploy/graft-checkpoint.sh`, WI-5564).
const CHECKPOINT_COMMAND: &str = "/usr/local/bin/vogt-graft-checkpoint";
/// How long a stopping pod has for its preStop checkpoint before the kubelet
/// kills it. Kubernetes' default is 30s; a commit of a large slice over the
/// network needs more. The script bounds its own run below this.
const CHECKPOINT_GRACE_SECONDS: i64 = 90;
/// A preStop hook that commits the session's uncommitted graft work as a
/// draft on the server before the pod goes (WI-5564), so a deleted, hibernated
/// or deadline-stopped pod does not take that work with it. The script does
/// nothing in a pod without a graft workspace, and never fails the stop.
fn checkpoint_lifecycle() -> Lifecycle {
    Lifecycle {
        pre_stop: Some(LifecycleHandler {
            exec: Some(ExecAction {
                command: Some(vec![
                    CHECKPOINT_COMMAND.into(),
                    "--reason".into(),
                    "pre-stop".into(),
                ]),
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}
/// The work-volume limit for one template: its policy's `work_size_limit`
/// when set (empty is unbounded), else the deployment's.
fn effective_work_size_limit(
    cfg: &PodConfig,
    policy: Option<&PodTemplatePolicy>,
) -> Option<k8s_openapi::apimachinery::pkg::api::resource::Quantity> {
    match policy.and_then(|p| p.work_size_limit.as_deref()) {
        Some("") => None,
        Some(v) => Some(k8s_openapi::apimachinery::pkg::api::resource::Quantity(
            v.into(),
        )),
        None => cfg.work_size_limit.clone(),
    }
}
/// The container's limits: the deployment's merged with the policy's, with
/// `ephemeral-storage` raised by however much the policy's work limit exceeds
/// the deployment's (WI-5564), unless the policy set that limit itself. An
/// unbounded work volume leaves the pod-wide cap as the only bound, so it is
/// not raised then.
fn container_limits(cfg: &PodConfig, policy: Option<&PodTemplatePolicy>) -> ResourceMap {
    use crate::pod_placement::bytes;
    let mut limits = merge_resources(
        &cfg.resource_limits,
        policy.and_then(|p| p.resource_limits.as_ref()),
    );
    let policy_sets_eph = policy
        .and_then(|p| p.resource_limits.as_ref())
        .is_some_and(|l| l.contains_key("ephemeral-storage"));
    let extra = effective_work_size_limit(cfg, policy)
        .and_then(|q| bytes(&q.0))
        .zip(cfg.work_size_limit.as_ref().and_then(|q| bytes(&q.0)))
        .and_then(|(want, default)| want.checked_sub(default))
        .filter(|extra| *extra > 0);
    if let (false, Some(extra)) = (policy_sets_eph, extra) {
        if let Some(eph) = limits.get("ephemeral-storage").and_then(|q| bytes(&q.0)) {
            limits.insert(
                "ephemeral-storage".into(),
                k8s_openapi::apimachinery::pkg::api::resource::Quantity(format!(
                    "{}Mi",
                    (eph + extra) >> 20
                )),
            );
        }
    }
    limits
}
/// Reads one size-limit knob: unset keeps the default, empty disables the
/// limit, and anything that is not a quantity is a startup error.
fn parse_size_limit(
    name: &str,
    value: Option<String>,
    default: Option<k8s_openapi::apimachinery::pkg::api::resource::Quantity>,
) -> Result<Option<k8s_openapi::apimachinery::pkg::api::resource::Quantity>> {
    let Some(v) = value else {
        return Ok(default);
    };
    if !v.is_empty() && !is_size_quantity(&v) {
        return Err(ApiError::Config(format!(
            "{name} must be a quantity such as 10Gi, got {v:?}"
        )));
    }
    Ok((!v.is_empty()).then_some(k8s_openapi::apimachinery::pkg::api::resource::Quantity(v)))
}
impl Default for PodConfig {
    fn default() -> Self {
        Self {
            namespace: "vogt-sessions".into(),
            kubeconfig: None,
            engine_endpoint: "http://192.168.1.75:18197".into(),
            mcp_url: None,
            default_image: "ghcr.io/thedancingdeveloper-org/vogt-session:latest".into(),
            connect_timeout: Duration::from_secs(30),
            heartbeat_timeout: default_heartbeat_timeout(),
            resource_requests: BTreeMap::from([
                (
                    "cpu".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("100m".into()),
                ),
                (
                    "memory".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("256Mi".into()),
                ),
                (
                    "ephemeral-storage".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("10Gi".into()),
                ),
            ]),
            resource_limits: BTreeMap::from([
                (
                    "cpu".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("1".into()),
                ),
                (
                    "memory".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("1Gi".into()),
                ),
                (
                    "ephemeral-storage".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("40Gi".into()),
                ),
            ]),
            node_selector: BTreeMap::new(),
            cache_pvc: "session-cache-winrarhost1".into(),
            cache_node: "winrarhost1".into(),
            cache_env_config_map: "session-cache-env".into(),
            cache_secret: "kache-s3".into(),
            kache_config_map: "kache-config".into(),
            template_policies: BTreeMap::new(),
            cargo_seed_host_path: None,
            pnpm_seed_host_path: None,
            seed_allowed_prefixes: default_seed_allowed_prefixes(),
            sccache_endpoint: None,
            cache_provisioner_url: None,
            cache_provisioner_token_file: None,
            cli: "codex".into(),
            extra_ca_file: None,
            priority_class: Some("vogt-session".into()),
            preferred_nodes: Vec::new(),
            excluded_nodes: Vec::new(),
            tolerations: Vec::new(),
            service_account: "vogt-session".into(),
            image_pull_secret: None,
            reconcile_interval: default_reconcile_interval(),
            pending_timeout: default_pending_timeout(),
            unschedulable_timeout: default_unschedulable_timeout(),
            session_deadline: default_session_deadline(),
            tmp_size_limit: default_tmp_size_limit(),
            home_size_limit: None,
            work_size_limit: default_work_size_limit(),
            reconnect_timeout: default_reconnect_timeout(),
            orphan_ttl: default_orphan_ttl(),
            workspace: None,
            engine_id: default_engine_id(),
            tailnet: None,
            placement: Arc::default(),
        }
    }
}
impl PodConfig {
    /// Defaults overridden by `ENGINE_POD_*` settings, read through `get` so
    /// tests need not touch the process environment. An empty value for the
    /// priority class, a cache name, the pull secret or a resource list turns
    /// that item off. `endpoint` is the engine's own `agent_auth_public_url`,
    /// used when `ENGINE_POD_ENGINE_ENDPOINT` is unset.
    pub fn from_lookup(
        get: impl Fn(&str) -> Option<String>,
        endpoint: Option<String>,
    ) -> Result<Self> {
        let mut cfg = Self::default();
        // `VOGT_ENGINE_POD_*` is accepted as an alias (the smoke harness sets
        // it); `ENGINE_POD_*` wins when both are present.
        let text = |name: &str| {
            get(name)
                .or_else(|| get(&format!("VOGT_{name}")))
                .map(|v| v.trim().to_string())
        };
        let set = |name: &str, field: &mut String| {
            if let Some(v) = text(name).filter(|v| !v.is_empty()) {
                *field = v;
            }
        };
        // Cache names may be emptied: a namespace without the cache objects
        // (the smoke cluster) runs sessions with no cache.
        let set_or_empty = |name: &str, field: &mut String| {
            if let Some(v) = text(name) {
                *field = v;
            }
        };
        let optional = |name: &str, field: &mut Option<String>| {
            if let Some(v) = text(name) {
                *field = (!v.is_empty()).then_some(v);
            }
        };
        set("ENGINE_POD_NAMESPACE", &mut cfg.namespace);
        set("ENGINE_POD_IMAGE", &mut cfg.default_image);
        set("ENGINE_POD_SERVICE_ACCOUNT", &mut cfg.service_account);
        set("ENGINE_POD_CLI", &mut cfg.cli);
        set_or_empty("ENGINE_POD_CACHE_PVC", &mut cfg.cache_pvc);
        set_or_empty("ENGINE_POD_CACHE_NODE", &mut cfg.cache_node);
        set_or_empty(
            "ENGINE_POD_CACHE_ENV_CONFIG_MAP",
            &mut cfg.cache_env_config_map,
        );
        set_or_empty("ENGINE_POD_CACHE_SECRET", &mut cfg.cache_secret);
        set_or_empty("ENGINE_POD_KACHE_CONFIG_MAP", &mut cfg.kache_config_map);
        optional("ENGINE_POD_PRIORITY_CLASS", &mut cfg.priority_class);
        if let Some(v) = text("ENGINE_POD_NODE_SELECTOR") {
            cfg.node_selector = parse_node_selector(&v)?;
        }
        if let Some(v) = text("ENGINE_POD_PREFERRED_NODES") {
            cfg.preferred_nodes = parse_preferred_nodes(&v)?;
        }
        if let Some(v) = text("ENGINE_POD_EXCLUDED_NODES") {
            cfg.excluded_nodes = v
                .split(',')
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(String::from)
                .collect();
        }
        let placement =
            crate::pod_placement::policy_from_env(text("ENGINE_POD_PLACEMENT").as_deref())
                .map_err(ApiError::Config)?;
        cfg.placement = Arc::new(crate::pod_placement::LivePlacement::new(placement));
        if let Some(v) = text("ENGINE_POD_TOLERATIONS").filter(|v| !v.is_empty()) {
            cfg.tolerations = serde_json::from_str(&v).map_err(|e| {
                ApiError::Config(format!("ENGINE_POD_TOLERATIONS: invalid JSON: {e}"))
            })?;
        }
        optional("ENGINE_POD_IMAGE_PULL_SECRET", &mut cfg.image_pull_secret);
        optional("ENGINE_POD_EXTRA_CA_FILE", &mut cfg.extra_ca_file);
        optional(
            "ENGINE_POD_CACHE_PROVISIONER_URL",
            &mut cfg.cache_provisioner_url,
        );
        optional(
            "ENGINE_POD_CACHE_PROVISIONER_TOKEN_FILE",
            &mut cfg.cache_provisioner_token_file,
        );
        optional(
            "ENGINE_POD_CARGO_SEED_HOST_PATH",
            &mut cfg.cargo_seed_host_path,
        );
        optional(
            "ENGINE_POD_PNPM_SEED_HOST_PATH",
            &mut cfg.pnpm_seed_host_path,
        );
        optional("ENGINE_POD_SCCACHE_ENDPOINT", &mut cfg.sccache_endpoint);
        if let Some(v) = text("ENGINE_POD_TEMPLATE_POLICIES").filter(|v| !v.is_empty()) {
            cfg.template_policies = serde_json::from_str(&v).map_err(|e| {
                ApiError::Config(format!("ENGINE_POD_TEMPLATE_POLICIES: invalid JSON: {e}"))
            })?;
        }
        if let Some(v) = text("ENGINE_POD_RESOURCE_REQUESTS") {
            cfg.resource_requests = parse_resources("ENGINE_POD_RESOURCE_REQUESTS", &v)?;
        }
        if let Some(v) = text("ENGINE_POD_RESOURCE_LIMITS") {
            cfg.resource_limits = parse_resources("ENGINE_POD_RESOURCE_LIMITS", &v)?;
        }
        for (name, target) in [
            ("ENGINE_POD_CONNECT_TIMEOUT", &mut cfg.connect_timeout),
            ("ENGINE_POD_PENDING_TIMEOUT", &mut cfg.pending_timeout),
            (
                "ENGINE_POD_UNSCHEDULABLE_TIMEOUT",
                &mut cfg.unschedulable_timeout,
            ),
            ("ENGINE_POD_RECONNECT_TIMEOUT", &mut cfg.reconnect_timeout),
            ("ENGINE_POD_ORPHAN_TTL", &mut cfg.orphan_ttl),
            ("ENGINE_POD_RECONCILE_TIMEOUT", &mut cfg.reconcile_interval),
            ("ENGINE_POD_HEARTBEAT_TIMEOUT", &mut cfg.heartbeat_timeout),
        ] {
            if let Some(value) = text(name) {
                let secs: u64 = value.parse().map_err(|_| {
                    ApiError::Config(format!(
                        "{name} must be a whole number of seconds, got {value:?}"
                    ))
                })?;
                *target = Duration::from_secs(secs);
            }
        }
        if let Some(v) = text("ENGINE_POD_SESSION_DEADLINE_SECONDS") {
            let secs: u64 = v.parse().map_err(|_| {
                ApiError::Config(format!(
                    "ENGINE_POD_SESSION_DEADLINE_SECONDS must be a whole number of seconds, got {v:?}"
                ))
            })?;
            cfg.session_deadline = Duration::from_secs(secs);
        }
        cfg.tmp_size_limit = parse_size_limit(
            "ENGINE_POD_TMP_SIZE_LIMIT",
            text("ENGINE_POD_TMP_SIZE_LIMIT"),
            cfg.tmp_size_limit.take(),
        )?;
        if let Some(v) = text("ENGINE_POD_HOME_SIZE_LIMIT") {
            cfg.home_size_limit = Some(parse_size_limit(
                "ENGINE_POD_HOME_SIZE_LIMIT",
                Some(v),
                None,
            )?);
        }
        cfg.work_size_limit = parse_size_limit(
            "ENGINE_POD_WORK_SIZE_LIMIT",
            text("ENGINE_POD_WORK_SIZE_LIMIT"),
            cfg.work_size_limit.take(),
        )?;
        if let Some(v) = text("ENGINE_POD_ENGINE_ID") {
            cfg.engine_id = sanitize_engine_id(&v);
        }
        let insecure = match text("ENGINE_POD_ALLOW_INSECURE_ENDPOINT").as_deref() {
            None | Some("") | Some("false") | Some("0") => false,
            Some("true") | Some("1") => true,
            Some(other) => {
                return Err(ApiError::Config(format!(
                    "ENGINE_POD_ALLOW_INSECURE_ENDPOINT must be true or false, got {other:?}"
                )))
            }
        };
        match text("ENGINE_POD_ENGINE_ENDPOINT").filter(|v| !v.is_empty()) {
            Some(url) => {
                let url = url.trim_end_matches('/').to_string();
                let ok = url.starts_with("https://") || (insecure && url.starts_with("http://"));
                if !ok {
                    return Err(ApiError::Config(
                        "ENGINE_POD_ENGINE_ENDPOINT must be an https URL \
                         (plain http needs ENGINE_POD_ALLOW_INSECURE_ENDPOINT=true)"
                            .into(),
                    ));
                }
                cfg.engine_endpoint = url;
            }
            None => {
                if let Some(url) = endpoint {
                    cfg.engine_endpoint = url;
                }
            }
        }
        optional("ENGINE_POD_MCP_URL", &mut cfg.mcp_url);
        let workspace_enabled = match text("ENGINE_POD_WORKSPACE").as_deref() {
            None | Some("") | Some("false") | Some("0") => false,
            Some("true") | Some("1") => true,
            Some(other) => {
                return Err(ApiError::Config(format!(
                    "ENGINE_POD_WORKSPACE must be true or false, got {other:?}"
                )))
            }
        };
        if workspace_enabled {
            // The tree the engine snapshots: its own installed workspace, not
            // a pod-side clone. Required and absolute, so there is never a
            // guess about which directory is served.
            let source = text("ENGINE_POD_WORKSPACE_SOURCE")
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    ApiError::Config(
                        "ENGINE_POD_WORKSPACE_SOURCE is required when ENGINE_POD_WORKSPACE is enabled"
                            .into(),
                    )
                })?;
            validate_workspace_source(&source)?;
            let dir = text("ENGINE_POD_WORKSPACE_DIR")
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| DEFAULT_WORKSPACE_DIR.to_string());
            validate_workspace_dir(&dir)?;
            let max_bytes = match text("ENGINE_POD_WORKSPACE_MAX_BYTES").filter(|v| !v.is_empty()) {
                Some(value) => value.parse::<u64>().map_err(|_| {
                    ApiError::Config(format!(
                        "ENGINE_POD_WORKSPACE_MAX_BYTES must be a whole number of bytes, \
                         got {value:?}"
                    ))
                })?,
                None => crate::workspace_snapshot::DEFAULT_MAX_SNAPSHOT_BYTES,
            };
            if max_bytes == 0 || max_bytes > crate::workspace_snapshot::HARD_MAX_SNAPSHOT_BYTES {
                return Err(ApiError::Config(format!(
                    "ENGINE_POD_WORKSPACE_MAX_BYTES must be between 1 and {} bytes",
                    crate::workspace_snapshot::HARD_MAX_SNAPSHOT_BYTES
                )));
            }
            cfg.workspace = Some(PodWorkspace {
                dir,
                source,
                max_bytes,
            });
        }
        if let Some(v) = text("ENGINE_POD_SEED_ALLOWED_PREFIXES") {
            cfg.seed_allowed_prefixes = v
                .split(',')
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(String::from)
                .collect();
        }
        for (name, path) in [
            ("ENGINE_POD_CARGO_SEED_HOST_PATH", &cfg.cargo_seed_host_path),
            ("ENGINE_POD_PNPM_SEED_HOST_PATH", &cfg.pnpm_seed_host_path),
        ] {
            if let Some(path) = path {
                validate_seed_path(name, path, &cfg.seed_allowed_prefixes)?;
            }
        }
        if let Some(endpoint) = &cfg.sccache_endpoint {
            validate_sccache_endpoint(endpoint)?;
        }
        // nodeName wins over scheduling, so an excluded cache node could never
        // run a pod; refuse it rather than let the kubelet fail every pod.
        if cfg.excluded_nodes.contains(&cfg.cache_node) {
            return Err(ApiError::Config(format!(
                "ENGINE_POD_EXCLUDED_NODES lists ENGINE_POD_CACHE_NODE={}; the pod is \
                 pinned by nodeName, which wins over scheduling",
                cfg.cache_node
            )));
        }
        if let Some(hostname) = cfg.node_selector.get("kubernetes.io/hostname") {
            if cfg.excluded_nodes.contains(hostname) {
                return Err(ApiError::Config(format!(
                    "ENGINE_POD_NODE_SELECTOR sets kubernetes.io/hostname={hostname}, which \
                     ENGINE_POD_EXCLUDED_NODES also lists; the pod could never be scheduled"
                )));
            }
            if !cfg.cache_node.is_empty() && cfg.cache_node != *hostname {
                return Err(ApiError::Config(format!(
                    "ENGINE_POD_NODE_SELECTOR sets kubernetes.io/hostname={hostname} but \
                     ENGINE_POD_CACHE_NODE={}; the pod is pinned by nodeName, which wins \
                     over scheduling",
                    cfg.cache_node
                )));
            }
        }
        for (template, policy) in &cfg.template_policies {
            check_policy_against_node(template, policy, &cfg.cache_node)?;
            if let Some(hostname) = policy
                .node_selector
                .as_ref()
                .and_then(|selector| selector.get("kubernetes.io/hostname"))
            {
                if cfg.excluded_nodes.contains(hostname) {
                    return Err(ApiError::Config(format!(
                        "ENGINE_POD_TEMPLATE_POLICIES[{template}]: node_selector \
                         kubernetes.io/hostname={hostname}, which ENGINE_POD_EXCLUDED_NODES \
                         also lists; the pod could never be scheduled"
                    )));
                }
            }
            if let Some(selector) = &policy.node_selector {
                for (key, value) in selector {
                    if let Some(configured) = cfg.node_selector.get(key) {
                        if configured != value {
                            return Err(ApiError::Config(format!(
                                "ENGINE_POD_TEMPLATE_POLICIES[{template}]: node_selector \
                                 {key}={value} conflicts with ENGINE_POD_NODE_SELECTOR \
                                 {key}={configured}"
                            )));
                        }
                    }
                }
            }
            if let Some(v) = policy.work_size_limit.as_deref() {
                if !v.is_empty() && !is_size_quantity(v) {
                    return Err(ApiError::Config(format!(
                        "ENGINE_POD_TEMPLATE_POLICIES: {template}.work_size_limit \
                         must be a quantity such as 80Gi, got {v:?}"
                    )));
                }
            }
            if policy.active_deadline_seconds.is_some_and(|s| s <= 0) {
                return Err(ApiError::Config(format!(
                    "ENGINE_POD_TEMPLATE_POLICIES: {template}.active_deadline_seconds \
                     must be a positive number of seconds"
                )));
            }
        }
        let tailnet_enabled = match text("ENGINE_POD_TAILNET").as_deref() {
            None | Some("") | Some("false") | Some("0") => false,
            Some("true") | Some("1") => true,
            Some(other) => {
                return Err(ApiError::Config(format!(
                    "ENGINE_POD_TAILNET must be true or false, got {other:?}"
                )))
            }
        };
        if tailnet_enabled {
            let mut tailnet = crate::session_tailnet::PodTailnet::default();
            if let Some(image) = text("ENGINE_POD_TAILNET_IMAGE").filter(|v| !v.is_empty()) {
                tailnet.image = image;
            }
            if let Some(url) = text("ENGINE_POD_TAILNET_API_URL").filter(|v| !v.is_empty()) {
                if !(url.starts_with("https://") || (insecure && url.starts_with("http://"))) {
                    return Err(ApiError::Config(
                        "ENGINE_POD_TAILNET_API_URL must be an https URL \
                         (plain http needs ENGINE_POD_ALLOW_INSECURE_ENDPOINT=true)"
                            .into(),
                    ));
                }
                tailnet.api_url = url.trim_end_matches('/').to_string();
            }
            cfg.tailnet = Some(tailnet);
        }
        if let Some(url) = &cfg.cache_provisioner_url {
            if !(url.starts_with("https://") || (insecure && url.starts_with("http://"))) {
                return Err(ApiError::Config(
                    "ENGINE_POD_CACHE_PROVISIONER_URL must be an https URL \
                     (plain http needs ENGINE_POD_ALLOW_INSECURE_ENDPOINT=true)"
                        .into(),
                ));
            }
        }
        Ok(cfg)
    }

    /// The clone root a session pod uses: `<workspace>/session` when the
    /// workspace is on (WI-3374), else the image's `/work`.
    pub fn work_dir(&self) -> String {
        match &self.workspace {
            Some(workspace) => workspace.session_dir(),
            None => vogt_session_agent::DEFAULT_WORK_DIR.to_string(),
        }
    }

    /// `from_lookup` over the process environment.
    pub fn from_env(endpoint: Option<String>) -> Result<Self> {
        Self::from_lookup(|name| std::env::var(name).ok(), endpoint)
    }

    pub async fn client(&self) -> Result<Client> {
        let config = match self.kubeconfig.as_ref() {
            Some(path) => {
                let kubeconfig = Kubeconfig::read_from(path)
                    .map_err(|e| ApiError::Config(format!("reading kubeconfig: {e}")))?;
                KubeConfig::from_custom_kubeconfig(kubeconfig, &KubeConfigOptions::default())
                    .await
                    .map_err(|e| ApiError::Config(format!("kubernetes config: {e}")))
            }
            None => KubeConfig::infer()
                .await
                .map_err(|e| ApiError::Config(format!("kubernetes config: {e}"))),
        }?;
        Client::try_from(config).map_err(|e| ApiError::Config(format!("kubernetes client: {e}")))
    }
}
/// `cpu=100m,memory=256Mi` into a resource map; empty means none.
fn parse_resources(
    name: &str,
    value: &str,
) -> Result<BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>> {
    let mut out = BTreeMap::new();
    for pair in value.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (k, v) = pair
            .split_once('=')
            .filter(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty())
            .ok_or_else(|| {
                ApiError::Config(format!("{name}: expected name=quantity, got {pair:?}"))
            })?;
        out.insert(
            k.trim().to_string(),
            k8s_openapi::apimachinery::pkg::api::resource::Quantity(v.trim().to_string()),
        );
    }
    Ok(out)
}
/// Grace the engine gives a session pod it deletes. The agent has exited by
/// then, so this only bounds how long the pod lingers in `Terminating`, during
/// which its name cannot be reused by a wake.
const POD_DELETE_GRACE_SECONDS: u32 = 5;

/// The container the session agent (entrypoint and CLI) runs in.
pub const SESSION_CONTAINER: &str = "session-agent";
/// How many lines of that container's log a failed-session note keeps.
pub const LOG_TAIL_LINES: i64 = 50;
/// How long [`teardown_pod`] waits for a deleted pod to leave the cluster. Under
/// the 30 s a hibernate waits for the teardown, so a slow API is reported by
/// the teardown, not by the hibernate giving up first.
pub const POD_GONE_TIMEOUT: Duration = Duration::from_secs(20);
/// How often [`teardown_pod`] asks whether the pod is gone yet.
pub const POD_GONE_POLL: Duration = Duration::from_millis(250);

pub fn pod_name(id: Uuid) -> String {
    format!("vogt-session-{}", id.simple())
}
/// The Secret that carries one pod's single-use bootstrap credential. The
/// name has a random part, fresh for every pod the engine creates, so it can
/// never collide with a Secret an earlier pod of the session left behind and
/// the engine never has to delete a Secret (its Role grants `create` only).
pub fn bootstrap_secret_name(id: Uuid) -> String {
    let nonce = Uuid::new_v4().simple().to_string();
    format!("{}-{}-bootstrap", pod_name(id), &nonce[..8])
}
const BOOTSTRAP_VOLUME: &str = "bootstrap";

/// Where a session's own tool caches live: a per-pod `emptyDir`, so nothing a
/// session writes there can reach another session (WI-3242). `CARGO_HOME`
/// (config.toml, bin, credentials), npm, pnpm, pip, uv and XDG caches all sit
/// under it; a package cache that any session can write is code execution in
/// the next session that installs from it.
const PRIVATE_CACHE_VOLUME: &str = "session-cache";
const PRIVATE_CACHE_DIR: &str = "/cache";
/// The container root filesystem is read-only, so every path the entrypoint,
/// the agent CLIs and a coding session write to is a per-pod `emptyDir`: the
/// session user's home (and with it `CODEX_HOME`, `CLAUDE_CONFIG_DIR` and
/// `XDG_CONFIG_HOME`), `/tmp`, the clone and work tree, and the runtime
/// directory the bootstrap writes its token and MCP files to.
const HOME_MOUNT: &str = "/home/vogt";
const TMP_MOUNT: &str = "/tmp";
const RUNTIME_MOUNT: &str = "/run/vogt";
/// The session's temp directory (WI-4513). With `fsGroup` the kubelet makes
/// the `/tmp` emptyDir root:1000 mode 2777, world-writable without the sticky
/// bit, and the non-root pod cannot chmod it. Claude refuses to put its
/// cross-session messaging socket under such a directory, so an init
/// container makes this uid-1000 0700 directory on the same emptyDir (keeping
/// its size limit) and `TMPDIR` points every agent at it.
const SESSION_TMPDIR: &str = "/tmp/vogt";
/// Where the init container mounts the `/tmp` emptyDir's root (GH #1466). The
/// containers mount its [`TMP_SUBPATH`] directory at `/tmp` instead of the root,
/// because the kubelet makes the root 2777 and only root could chmod it; the
/// init container owns the subdirectory it makes, so it can set it 1777.
const TMP_VOLUME_ROOT: &str = "/run/session-tmp";
const TMP_SUBPATH: &str = "tmp";
const TMPDIR_INIT_CONTAINER: &str = "session-tmpdir";
/// Claude Code also refuses a socket directory with any such ancestor, even
/// under `TMPDIR`, but accepts an explicit `--messaging-socket-path` in a 0700
/// directory it owns; the session agent passes this one (WI-4513).
const CLAUDE_MESSAGING_SOCKET: &str = "/tmp/vogt/claude.sock";
/// The session's writable rustup home (WI-4514). The image bakes its
/// toolchains under the read-only [`BAKED_RUSTUP_HOME`]; the same init
/// container makes this directory on the private `/cache` emptyDir with a
/// symlink to each baked toolchain and a copy of its settings, and the agent
/// runs with auto-install on. A baked toolchain resolves through its symlink
/// with nothing downloaded; a version a repo pins that the image lacks installs
/// here on first use (about 0.6 GB minimal, 1.3 GB default profile, counted
/// against the `/cache` size limit and gone with the pod). A writable volume
/// shared between pods would save the download but is refused (WI-3242).
const SESSION_RUSTUP_HOME: &str = "/cache/rustup";
const BAKED_RUSTUP_HOME: &str = "/opt/rust/rustup";
/// The pod-local emptyDir that carries a pod's read-only workspace tree
/// (WI-3373) and the init container that builds it.
const WORKSPACE_VOLUME: &str = "session-workspace";
const WORKSPACE_INIT_CONTAINER: &str = "workspace-config";
/// The shared per-node claim, read-only. Sessions can read a seed an operator
/// put there but can never write it; nothing in the image reads it by default.
pub const SHARED_CACHE_VOLUME: &str = "session-cache-seed";
const SHARED_CACHE_DIR: &str = "/cache-ro";
/// Cache locations pinned in the container env. A container `env` entry beats
/// `envFrom`, so the cache ConfigMap cannot point a tool back at shared
/// storage. Every path is under [`PRIVATE_CACHE_DIR`].
const PRIVATE_CACHE_ENV: &[(&str, &str)] = &[
    ("CARGO_HOME", "/cache/cargo"),
    ("XDG_CACHE_HOME", "/cache/xdg"),
    ("NPM_CONFIG_CACHE", "/cache/npm"),
    ("npm_config_cache", "/cache/npm"),
    ("npm_config_store_dir", "/cache/pnpm-store"),
    ("PNPM_HOME", "/cache/pnpm"),
    ("PIP_CACHE_DIR", "/cache/pip"),
    ("UV_CACHE_DIR", "/cache/uv"),
    ("GOPATH", "/cache/go"),
    ("GOMODCACHE", "/cache/go/pkg/mod"),
    ("GOTMPDIR", "/cache/go/tmp"),
    ("GOCACHE", "/cache/go-build"),
    ("GOLANGCI_LINT_CACHE", "/cache/golangci-lint"),
];

/// Gradle/Kotlin daemon hygiene (WI-898), carried in the pod spec because the
/// `session-home` emptyDir hides anything the image put under `/home/vogt`
/// (a `~/.gradle/gradle.properties` would never be seen). Sources: Gradle
/// "Configuring the build environment" docs.
///
/// - `org.gradle.daemon.idletimeout` (ms) ends an idle daemon after 30
///   minutes instead of the 3 hour default.
/// - `org.gradle.jvmargs` sets the daemon's JVM arguments. The docs say
///   `GRADLE_OPTS` can pass it as a system property, and that system
///   properties outrank a project's `gradle.properties`. That is how the pod
///   caps the `-Xmx8G -XX:MaxMetaspaceSize=4G` the Flutter templates
///   (aus-price-scanner, farmeggs) ship, which this repo does not control.
///   It also lifts a smaller project value (mobile/ uses `-Xmx1536m`) to 4G;
///   that is a ceiling, not a reservation.
/// - `-Dorg.gradle.project.<name>` is the documented system-property form of
///   project property `<name>`; `kotlin.daemon.jvmargs` is the Kotlin Gradle
///   plugin's property for the Kotlin compile daemon (otherwise it inherits
///   the Gradle daemon's heap), capped at 3 GiB.
///
/// Not run against a real Gradle here (none in the build pod): confirm in a
/// deployed pod with `jps -v` after a build.
const GRADLE_OPTS: &str = "-Dorg.gradle.daemon.idletimeout=1800000 \
-Dorg.gradle.project.kotlin.daemon.jvmargs=-Xmx3g \
-Dorg.gradle.jvmargs=\"-Xmx4G -XX:MaxMetaspaceSize=1G\"";

/// Tool caps derived from a pod's memory limit (WI-4748, WI-5046).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ToolCaps {
    cargo_jobs: u64,
    gradle_mib: u64,
    kotlin_mib: u64,
    jvm_mib: u64,
    go_max_procs: u64,
    go_memlimit_mib: u64,
}

/// Bytes of a Kubernetes memory quantity (`1Gi`, `6144Mi`, `2G`, `500000`).
/// `None` for anything else: zero, a milli-suffix, a decimal (`1.5Gi`), an
/// exponent form (`1e9`), the `E`/`P`/`Pi`/`Ei` suffixes, or a value that
/// overflows `u64`. A pod whose limit is refused keeps today's fixed
/// `GRADLE_OPTS` and gets no derived caps.
fn memory_bytes(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let (digits, factor) = [
        ("Ti", 1u64 << 40),
        ("Gi", 1 << 30),
        ("Mi", 1 << 20),
        ("Ki", 1 << 10),
        ("T", 1_000_000_000_000),
        ("G", 1_000_000_000),
        ("M", 1_000_000),
        ("K", 1_000),
        ("k", 1_000),
    ]
    .into_iter()
    .find_map(|(suffix, f)| raw.strip_suffix(suffix).map(|d| (d, f)))
    .unwrap_or((raw, 1));
    let bytes = digits.parse::<u64>().ok()?.checked_mul(factor)?;
    (bytes > 0).then_some(bytes)
}

/// Whole CPUs of a Kubernetes CPU quantity (`2`, `1500m`, `0.5`), rounded
/// down and at least 1; `None` when it does not parse or is not positive.
fn cpu_limit_cores(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let cores = match raw.strip_suffix('m') {
        Some(milli) => milli.parse::<f64>().ok()? / 1000.0,
        None => raw.parse::<f64>().ok()?,
    };
    (cores.is_finite() && cores > 0.0).then(|| (cores.floor() as u64).max(1))
}

/// Splits 70% of the pod memory limit between the build tools, so a heavy
/// build cannot push the pod over its limit and get OOM-killed.
///
/// Shares of the limit: Gradle daemon heap 28%, Kotlin daemon heap 17%, any
/// other JVM (`JAVA_TOOL_OPTIONS`, e.g. Soot) 10%, cargo 15% at an estimated
/// 512 MiB per job, rounded down, at least one job and, when `cpu_cores` is
/// known, at most that many jobs. Each heap is at least 128 MiB.
///
/// Go builds and tests run in their own sessions (not alongside Gradle/cargo),
/// so Go gets its own budget from the same pod limits (WI-5046): `GOMAXPROCS`
/// is 1 per 3 GiB of pod memory (at least 1, capped at `cpu_cores` when
/// known), and `GOMEMLIMIT` splits 60% of the pod memory limit evenly across
/// those `GOMAXPROCS` workers (at least 512 MiB per process). On a 6 GiB pod
/// that yields `GOMAXPROCS=2` and `GOMEMLIMIT=1843MiB` (~3.6 GiB combined),
/// keeping `go build`/`go test`/`golangci-lint` below the 80% memory warning.
///
/// The 70% counts the three heaps and the cargo jobs only. Gradle's
/// `MaxMetaspaceSize=1G` and JVM native memory are not counted.
///
/// Returns `None` when the heaps and jobs would not fit in 70% of the limit
/// (below about 3.4 GiB, where the one-job minimum and the floors dominate):
/// the caller then keeps today's fixed `GRADLE_OPTS` ceilings and sets no
/// `JAVA_TOOL_OPTIONS`, `CARGO_BUILD_JOBS`, `GOMAXPROCS` or `GOMEMLIMIT`, as
/// for an unparsable limit.
///
/// | limit | cargo jobs | Gradle | Kotlin | other JVM | sum (jobs at 512 MiB) | Go (`GOMAXPROCS` / `GOMEMLIMIT`) |
/// |-------|-----------|--------|--------|-----------|-----------------------|----------------------------------|
/// | 1Gi   | -         | 4G fixed | 3G fixed | -         | fallback              | fallback                         |
/// | 2Gi   | -         | 4G fixed | 3G fixed | -         | fallback              | fallback                         |
/// | 6Gi   | 1         | 1720m  | 1044m  | 614m      | 3890m (63%)           | 2 / 1843MiB                      |
/// | 8Gi   | 2         | 2293m  | 1392m  | 819m      | 5528m (67%)           | 2 / 2457MiB                      |
///
/// With a 1-CPU limit the 8Gi row gets 1 cargo job and `GOMAXPROCS=1`.
fn derive_tool_caps(limit_bytes: u64, cpu_cores: Option<u64>) -> Option<ToolCaps> {
    const MIB: u64 = 1 << 20;
    let mib = limit_bytes / MIB;
    let heap = |percent: u64| (mib * percent / 100).max(128);
    let by_memory = (mib * 15 / 100 / 512).max(1);
    let go_by_memory = (mib / 3072).max(1);
    let go_max_procs = cpu_cores.map_or(go_by_memory, |c| go_by_memory.min(c.max(1)));
    let go_memlimit_mib = (mib * 60 / 100 / go_max_procs).max(512);
    let caps = ToolCaps {
        cargo_jobs: cpu_cores.map_or(by_memory, |c| by_memory.min(c.max(1))),
        gradle_mib: heap(28),
        kotlin_mib: heap(17),
        jvm_mib: heap(10),
        go_max_procs,
        go_memlimit_mib,
    };
    let total = caps.gradle_mib + caps.kotlin_mib + caps.jvm_mib + caps.cargo_jobs * 512;
    (total * 100 <= mib * 70).then_some(caps)
}

/// `GRADLE_OPTS` with the Gradle and Kotlin heaps taken from `caps`.
fn gradle_opts_for(caps: &ToolCaps) -> String {
    format!(
        "-Dorg.gradle.daemon.idletimeout=1800000 \
-Dorg.gradle.project.kotlin.daemon.jvmargs=-Xmx{}m \
-Dorg.gradle.jvmargs=\"-Xmx{}m -XX:MaxMetaspaceSize=1G\"",
        caps.kotlin_mib, caps.gradle_mib
    )
}

/// The memory and CPU limits the pod gets: the deployment default with the
/// template policy's map merged over it, as `pod_template` builds the
/// container.
fn effective_limits(
    cfg: &PodConfig,
    policy: Option<&PodTemplatePolicy>,
) -> (Option<u64>, Option<u64>) {
    let limits = merge_resources(
        &cfg.resource_limits,
        policy.and_then(|p| p.resource_limits.as_ref()),
    );
    (
        limits.get("memory").and_then(|q| memory_bytes(&q.0)),
        limits.get("cpu").and_then(|q| cpu_limit_cores(&q.0)),
    )
}

/// Adds the derived caps to `env`, leaving every name already set (by the
/// operator or the template) alone. No limit, one that does not parse, or one
/// too small for the caps to fit in 70% keeps the fixed `GRADLE_OPTS` and sets
/// nothing else.
fn push_tool_cap_env(env: &mut Vec<EnvVar>, limits: (Option<u64>, Option<u64>)) {
    let (limit_bytes, cpu_cores) = limits;
    let caps = limit_bytes.and_then(|l| derive_tool_caps(l, cpu_cores));
    let mut set = |name: &str, value: String| {
        if !env.iter().any(|e| e.name == name) {
            env.push(EnvVar {
                name: name.into(),
                value: Some(value),
                ..Default::default()
            });
        }
    };
    match caps {
        Some(caps) => {
            set("GRADLE_OPTS", gradle_opts_for(&caps));
            set("CARGO_BUILD_JOBS", caps.cargo_jobs.to_string());
            set("JAVA_TOOL_OPTIONS", format!("-Xmx{}m", caps.jvm_mib));
            set("GOMAXPROCS", caps.go_max_procs.to_string());
            set("GOMEMLIMIT", format!("{}MiB", caps.go_memlimit_mib));
        }
        None => set("GRADLE_OPTS", GRADLE_OPTS.into()),
    }
}

/// Re-derive the tool caps after a placement changed the pod's limits
/// (WI-5002): a cap the old limits derived is replaced; one the operator or
/// template set (a value the old limits would not give) is kept.
pub(crate) fn retune_tool_caps(
    env: &mut Vec<EnvVar>,
    before: (Option<u64>, Option<u64>),
    after: (Option<u64>, Option<u64>),
) {
    let mut derived = Vec::new();
    push_tool_cap_env(&mut derived, before);
    env.retain(|e| {
        !derived
            .iter()
            .any(|d| d.name == e.name && d.value == e.value)
    });
    push_tool_cap_env(env, after);
}

/// A pod as `pod_template` builds it for an ordinary agent session, for
/// tests outside this module.
#[cfg(test)]
pub(crate) fn test_pod(cfg: &PodConfig) -> Pod {
    let template = SessionTemplate {
        name: "pod".into(),
        description: "pod".into(),
        command: None,
        cwd: None,
        env: vec![],
        default_name: None,
        match_repo_names: vec![],
        match_path_prefixes: vec![],
        tags: vec![],
        backend: "pod".into(),
        host_capable: false,
        pod_capable: false,
        account: None,
    };
    pod_template(
        cfg,
        &template,
        Uuid::nil(),
        &SourceDescriptor {
            location: SourceLocation::Git {
                url: "https://example.test/o/demo.git".into(),
                repo: "demo".into(),
            },
            reference: "main".into(),
            landing: LandingMode::PushBranch,
        },
        &[],
        "session",
        None,
        None,
        None,
        None,
        vogt_session_agent::CODEX_APPROVAL_DEFAULT,
        &["bash".into()],
        None,
    )
}

/// Volumes in `pod` that a session can write and another session's pod can
/// also mount: any claim, host path, NFS or CSI source without both the
/// volume and the mount marked read-only. `emptyDir`, Secret, ConfigMap,
/// projected and downward-API volumes are per pod (or read-only by
/// construction) and never count. The engine refuses to create a pod that has
/// one, so a later change to the template cannot reopen WI-3242.
pub fn shared_writable_volumes(pod: &Pod) -> Vec<String> {
    let Some(spec) = pod.spec.as_ref() else {
        return Vec::new();
    };
    let volumes = spec.volumes.as_deref().unwrap_or_default();
    let mut flagged = Vec::new();
    for volume in volumes {
        let (shared, volume_read_only) = if let Some(pvc) = &volume.persistent_volume_claim {
            (true, pvc.read_only == Some(true))
        } else if volume.host_path.is_some()
            || volume.nfs.is_some()
            || volume.csi.is_some()
            || volume.cephfs.is_some()
            || volume.glusterfs.is_some()
            || volume.iscsi.is_some()
            || volume.fc.is_some()
            || volume.rbd.is_some()
            || volume.flex_volume.is_some()
        {
            // These have no per-volume read-only switch we can rely on across
            // sources, so only the mount can make them read-only.
            (true, true)
        } else if volume.empty_dir.is_some()
            || volume.secret.is_some()
            || volume.config_map.is_some()
            || volume.projected.is_some()
            || volume.downward_api.is_some()
            || volume.ephemeral.is_some()
        {
            (false, true)
        } else {
            // A source this check does not know is treated as shared.
            (true, false)
        };
        if !shared {
            continue;
        }
        let writable = spec
            .containers
            .iter()
            .chain(spec.init_containers.iter().flatten())
            .flat_map(|c| c.volume_mounts.iter().flatten())
            .any(|m| m.name == volume.name && m.read_only != Some(true))
            || !volume_read_only;
        if writable {
            flagged.push(volume.name.clone());
        }
    }
    flagged
}

/// The Secret name a pod's bootstrap volume refers to.
fn bootstrap_secret_name_in(pod: &Pod) -> Option<String> {
    pod.spec
        .as_ref()?
        .volumes
        .as_ref()?
        .iter()
        .find(|v| v.name == BOOTSTRAP_VOLUME)?
        .secret
        .as_ref()?
        .secret_name
        .clone()
}
/// Directory the bootstrap Secret is mounted at, and the file inside it.
const BOOTSTRAP_MOUNT_DIR: &str = "/run/vogt-bootstrap";
const BOOTSTRAP_TOKEN_KEY: &str = "token";
const BOOTSTRAP_TOKEN_PATH: &str = "/run/vogt-bootstrap/token";

/// The Secret holding a pod's bootstrap credential. `owner` is the pod as the
/// API server returned it (it has a uid); the owner reference makes the
/// garbage collector delete the Secret when the pod goes. It is immutable and
/// carries the session and engine labels so an orphan can be found.
pub fn bootstrap_secret(
    cfg: &PodConfig,
    id: Uuid,
    name: &str,
    token: &[u8],
    owner: &Pod,
) -> Secret {
    Secret {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(cfg.namespace.clone()),
            labels: Some(BTreeMap::from([
                ("vogt.session".into(), id.to_string()),
                ("vogt.kind".into(), "bootstrap".into()),
                (ENGINE_LABEL.into(), cfg.engine_id.clone()),
            ])),
            owner_references: Some(vec![OwnerReference {
                api_version: "v1".into(),
                kind: "Pod".into(),
                name: owner.metadata.name.clone().unwrap_or_else(|| pod_name(id)),
                uid: owner.metadata.uid.clone().unwrap_or_default(),
                ..Default::default()
            }]),
            ..Default::default()
        },
        type_: Some("Opaque".into()),
        immutable: Some(true),
        data: Some(BTreeMap::from([(
            BOOTSTRAP_TOKEN_KEY.to_string(),
            ByteString(token.to_vec()),
        )])),
        ..Default::default()
    }
}

/// The key inside a Claude pod's per-session OAuth-token Secret (WI-4832).
const CLAUDE_OAUTH_SECRET_KEY: &str = "token";

/// The name of a Claude pod's OAuth-token Secret, derived from the pod's own
/// (unique) bootstrap Secret name.
fn claude_oauth_secret_name_for(bootstrap_name: &str) -> String {
    format!("{bootstrap_name}-claude-oauth")
}

/// The env a Claude pod carries for its account's long-lived token: a
/// `secretKeyRef` into the per-session Secret, never a literal value, so
/// `get pods` shows no token (WI-4832).
fn claude_oauth_env(secret_name: &str) -> EnvVar {
    EnvVar {
        name: crate::claude_oauth_token::CLAUDE_CODE_OAUTH_TOKEN_ENV.into(),
        value_from: Some(EnvVarSource {
            secret_key_ref: Some(SecretKeySelector {
                name: secret_name.to_string(),
                key: CLAUDE_OAUTH_SECRET_KEY.into(),
                optional: Some(false),
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// The Secret name a pod's Claude token env refers to, if it has one.
fn claude_oauth_secret_name_in(pod: &Pod) -> Option<String> {
    pod.spec
        .as_ref()?
        .containers
        .iter()
        .flat_map(|c| c.env.iter().flatten())
        .find(|e| e.name == crate::claude_oauth_token::CLAUDE_CODE_OAUTH_TOKEN_ENV)?
        .value_from
        .as_ref()?
        .secret_key_ref
        .as_ref()
        .map(|r| r.name.clone())
}

/// The per-session Secret holding a Claude pod's account token, owned by the
/// pod so the garbage collector deletes it with the pod. Immutable; labelled
/// so an orphan can be found. `token` is the value, kept out of every log.
pub fn claude_oauth_secret(
    cfg: &PodConfig,
    id: Uuid,
    name: &str,
    token: &str,
    owner: &Pod,
) -> Secret {
    Secret {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(cfg.namespace.clone()),
            labels: Some(BTreeMap::from([
                ("vogt.session".into(), id.to_string()),
                ("vogt.kind".into(), "claude-oauth".into()),
                (ENGINE_LABEL.into(), cfg.engine_id.clone()),
            ])),
            owner_references: Some(vec![OwnerReference {
                api_version: "v1".into(),
                kind: "Pod".into(),
                name: owner.metadata.name.clone().unwrap_or_else(|| pod_name(id)),
                uid: owner.metadata.uid.clone().unwrap_or_default(),
                ..Default::default()
            }]),
            ..Default::default()
        },
        type_: Some("Opaque".into()),
        immutable: Some(true),
        data: Some(BTreeMap::from([(
            CLAUDE_OAUTH_SECRET_KEY.to_string(),
            ByteString(token.as_bytes().to_vec()),
        )])),
        ..Default::default()
    }
}

/// The argv a pod runs for a shell template with no command (WI-4521).
pub const POD_LOGIN_SHELL: [&str; 2] = ["bash", "-l"];

/// Whether `template` is a person's shell: tagged `shell`, as the built-in
/// Shell template and the deployment's default shell pod template are.
pub fn is_shell_template(template: &SessionTemplate) -> bool {
    template.tags.iter().any(|tag| tag == "shell")
}

/// The node-local seccomp profile agy's agent container runs under
/// (WI-4965), relative to the kubelet's seccomp root
/// (`/var/lib/kubelet/seccomp/`). Ops installs it on every node: it is
/// RuntimeDefault plus `clone`/`unshare` with `CLONE_NEWUSER`, which agy's
/// shell sandbox needs (operator decision dec_01M8MPJNE3RZ29ZA3Z9CKF816V).
pub const AGY_SECCOMP_PROFILE: &str = "profiles/vogt-agy-userns.json";

/// The agent container's own seccomp profile: [`AGY_SECCOMP_PROFILE`] for a
/// template tagged `agy`, otherwise `None`, which leaves the pod-level
/// RuntimeDefault in force. Only the agent container is relaxed; init and
/// sidecar containers keep the pod's profile.
pub fn agent_seccomp_profile(template: &SessionTemplate) -> Option<SeccompProfile> {
    template
        .tags
        .iter()
        .any(|tag| tag == "agy")
        .then(|| SeccompProfile {
            type_: "Localhost".into(),
            localhost_profile: Some(AGY_SECCOMP_PROFILE.into()),
        })
}

/// The node-local AppArmor profile agy's agent container runs under
/// (WI-4980). Ops loads it on every node: it is the cri-containerd default
/// profile plus the `userns,` rule, which Ubuntu's
/// `kernel.apparmor_restrict_unprivileged_userns=1` otherwise denies, so
/// agy's sandbox can write `uid_map`. A pod naming it fails to start on a
/// node where it is not loaded.
pub const AGY_APPARMOR_PROFILE: &str = "vogt-agy-userns";

/// The agent container's own AppArmor profile: [`AGY_APPARMOR_PROFILE`] for
/// a template tagged `agy`, otherwise `None`, which leaves the runtime
/// default in force. Only the agent container is relaxed; the pod level,
/// init and sidecar containers are unchanged.
pub fn agent_apparmor_profile(template: &SessionTemplate) -> Option<AppArmorProfile> {
    template
        .tags
        .iter()
        .any(|tag| tag == "agy")
        .then(|| AppArmorProfile {
            type_: "Localhost".into(),
            localhost_profile: Some(AGY_APPARMOR_PROFILE.into()),
        })
}

/// The key names inside a tier pod's per-session identity Secret.
const TIER_SECRET_CLIENT_ID_KEY: &str = "client-id";
const TIER_SECRET_CLIENT_SECRET_KEY: &str = "client-secret";

/// The tier's non-secret Infisical settings (API URL and environment) that a
/// tier pod gets as plain env (WI-4814).
fn tier_identity_literal_pairs() -> Vec<(String, String)> {
    ["INFISICAL_API_URL", "ENGINE_INFISICAL_ENV"]
        .into_iter()
        .filter_map(|source| {
            std::env::var_os(source)
                .map(|value| (source.to_string(), value.to_string_lossy().into_owned()))
        })
        .collect()
}

/// The tier's machine-identity client id and secret from the engine's
/// tier-only variables, keyed by the name they take inside the pod's Secret.
/// Values go only into the per-session Secret, never into a pod spec.
fn tier_identity_secret_data() -> Vec<(&'static str, String)> {
    [
        (
            "ENGINE_AGENT_AUTH_TIER_INFISICAL_CLIENT_ID",
            TIER_SECRET_CLIENT_ID_KEY,
        ),
        (
            "ENGINE_AGENT_AUTH_TIER_INFISICAL_CLIENT_SECRET",
            TIER_SECRET_CLIENT_SECRET_KEY,
        ),
    ]
    .into_iter()
    .filter_map(|(source, key)| {
        std::env::var_os(source).map(|value| (key, value.to_string_lossy().into_owned()))
    })
    .collect()
}

/// The name of a tier pod's identity Secret, derived from the pod's own
/// (unique) bootstrap Secret name.
fn tier_secret_name_for(bootstrap_name: &str) -> String {
    format!("{bootstrap_name}-tier")
}

/// The env a tier pod carries for tier-scoped identity passthrough (WI-4814).
/// A pod does not inherit the engine's environment, so the engine says what
/// the in-pod `agent-auth.sh` needs: the passthrough mode (otherwise it sees
/// the switch unset, goes brokered and strips the identity), the non-secret
/// settings as plain values, and the client id and secret only as
/// `secretKeyRef`s into the per-session Secret, so `get pods` shows no value.
fn tier_pod_env(
    passthrough_is_tier: bool,
    literals: &[(String, String)],
    secret_keys: &[&str],
    secret_name: &str,
) -> Vec<EnvVar> {
    if !passthrough_is_tier {
        return Vec::new();
    }
    let mut env = vec![EnvVar {
        name: "ENGINE_AGENT_AUTH_IDENTITY_PASSTHROUGH".into(),
        value: Some("tier".into()),
        ..Default::default()
    }];
    for (name, value) in literals {
        env.push(EnvVar {
            name: name.clone(),
            value: Some(value.clone()),
            ..Default::default()
        });
    }
    for (key, name) in [
        (TIER_SECRET_CLIENT_ID_KEY, "INFISICAL_CLIENT_ID"),
        (TIER_SECRET_CLIENT_SECRET_KEY, "INFISICAL_CLIENT_SECRET"),
    ] {
        if secret_keys.contains(&key) {
            env.push(EnvVar {
                name: name.into(),
                value_from: Some(EnvVarSource {
                    secret_key_ref: Some(SecretKeySelector {
                        name: secret_name.to_string(),
                        key: key.to_string(),
                        optional: Some(false),
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            });
        }
    }
    env
}

/// The Secret name a tier pod's identity env refers to, if it has one.
fn tier_secret_name_in(pod: &Pod) -> Option<String> {
    pod.spec
        .as_ref()?
        .containers
        .iter()
        .flat_map(|c| c.env.iter().flatten())
        // Either variable may be the only one configured; both point at the
        // same Secret, which must exist whenever either does.
        .find(|e| {
            matches!(
                e.name.as_str(),
                "INFISICAL_CLIENT_ID" | "INFISICAL_CLIENT_SECRET"
            ) && e.value_from.is_some()
        })?
        .value_from
        .as_ref()?
        .secret_key_ref
        .as_ref()
        .map(|r| r.name.clone())
}

/// The per-session Secret holding a tier pod's machine identity, owned by the
/// pod so the garbage collector deletes it with the pod (the engine's Role
/// grants `create` only). Immutable; labelled so an orphan can be found.
pub fn tier_identity_secret(
    cfg: &PodConfig,
    id: Uuid,
    name: &str,
    data: &[(&str, String)],
    owner: &Pod,
) -> Secret {
    Secret {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            namespace: Some(cfg.namespace.clone()),
            labels: Some(BTreeMap::from([
                ("vogt.session".into(), id.to_string()),
                ("vogt.kind".into(), "tier-identity".into()),
                (ENGINE_LABEL.into(), cfg.engine_id.clone()),
            ])),
            owner_references: Some(vec![OwnerReference {
                api_version: "v1".into(),
                kind: "Pod".into(),
                name: owner.metadata.name.clone().unwrap_or_else(|| pod_name(id)),
                uid: owner.metadata.uid.clone().unwrap_or_default(),
                ..Default::default()
            }]),
            ..Default::default()
        },
        type_: Some("Opaque".into()),
        immutable: Some(true),
        data: Some(
            data.iter()
                .map(|(k, v)| (k.to_string(), ByteString(v.as_bytes().to_vec())))
                .collect(),
        ),
        ..Default::default()
    }
}

fn pod_env(
    cfg: &PodConfig,
    source: &SourceDescriptor,
    source_env: &[(String, String)],
    id: Uuid,
    permission_mode: Option<&str>,
    codex_approval_policy: &str,
) -> Vec<EnvVar> {
    let mut env = vec![
        EnvVar {
            name: "VOGT_ENGINE_URL".into(),
            value: Some(cfg.engine_endpoint.clone()),
            ..Default::default()
        },
        EnvVar {
            name: "VOGT_SESSION_ID".into(),
            value: Some(id.to_string()),
            ..Default::default()
        },
        // The path only: the credential itself is in the per-session Secret.
        EnvVar {
            name: "VOGT_BOOTSTRAP_TOKEN_FILE".into(),
            value: Some(BOOTSTRAP_TOKEN_PATH.into()),
            ..Default::default()
        },
        EnvVar {
            name: "VOGT_SOURCE_JSON".into(),
            value: Some(serde_json::to_string(source).expect("source serializes")),
            ..Default::default()
        },
        EnvVar {
            name: "VOGT_CLI".into(),
            value: Some(cfg.cli.clone()),
            ..Default::default()
        },
        // The clone root: the entrypoint checks the project's source out here,
        // and a caller's cwd, carried through the bootstrap response, is a
        // path inside it (WI-3883). With a workspace tree (WI-3374) the clone
        // sits under it, so the workspace files are ancestors of the session.
        EnvVar {
            name: "VOGT_PROJECT".into(),
            value: Some(source.location.repo().to_string()),
            ..Default::default()
        },
        // Project memory is only carried when the deployment asked for it
        // (WI-3371); the value is safe to put in the spec, unlike a key.
        EnvVar {
            name: "ENGINE_POD_PERSIST_MEMORY".into(),
            value: Some(if crate::pod_salvage::persist_memory_enabled() {
                "1".into()
            } else {
                "0".into()
            }),
            ..Default::default()
        },
        EnvVar {
            name: "VOGT_CLONE_DIR".into(),
            value: Some(cfg.work_dir()),
            ..Default::default()
        },
        // The session's working directory. The bootstrap response replaces it
        // with the caller's cwd inside the clone; with no cwd it stays the
        // clone root.
        EnvVar {
            name: "VOGT_WORK_DIR".into(),
            value: Some(cfg.work_dir()),
            ..Default::default()
        },
    ];
    // The session agent gathers Codex guidance from the pod's own workspace
    // tree (WI-3374); the engine cannot read a per-pod emptyDir.
    if let Some(workspace) = &cfg.workspace {
        env.push(EnvVar {
            name: "VOGT_WORKSPACE_ROOT".into(),
            value: Some(workspace.dir.clone()),
            ..Default::default()
        });
    }
    // The session agent builds the pod's Codex line itself, so the posture the
    // engine validated and would have put on a host argv has to travel with
    // the pod (WI-3864). The default posture is the CLI default: leave the
    // variable out and the pod's own `Config` applies it.
    if let Some(mode) = permission_mode.map(str::trim) {
        if !mode.is_empty() && mode != "default" {
            env.push(EnvVar {
                name: "VOGT_PERMISSION_MODE".into(),
                value: Some(mode.to_string()),
                ..Default::default()
            });
        }
    }
    env.push(EnvVar {
        name: "VOGT_CODEX_APPROVAL_POLICY".into(),
        value: Some(codex_approval_policy.to_string()),
        ..Default::default()
    });
    if let Some(url) = &cfg.mcp_url {
        env.push(EnvVar {
            name: "VOGT_MCP_URL".into(),
            value: Some(url.clone()),
            ..Default::default()
        });
    }
    env.extend(source_env.iter().map(|(name, value)| EnvVar {
        name: name.clone(),
        value: Some(value.clone()),
        ..Default::default()
    }));
    if let Some(path) = &cfg.extra_ca_file {
        env.push(EnvVar {
            name: "VOGT_EXTRA_CA_FILE".into(),
            value: Some(path.clone()),
            ..Default::default()
        });
    }
    env
}
/// Convert Kubernetes state into the engine's terminal vocabulary. A missing
/// phase is deliberately pending: the API may return a pod before the
/// scheduler has assigned it.
/// Human-readable reason retained when a pod disappears or fails. Prefer the
/// controller reason/message, then the first terminated container message.
pub fn pod_reason(pod: &Pod) -> Option<String> {
    let status = pod.status.as_ref()?;
    if let Some(message) = status.message.as_deref().filter(|m| !m.trim().is_empty()) {
        return Some(message.to_string());
    }
    if let Some(reason) = status.reason.as_deref().filter(|r| !r.trim().is_empty()) {
        return Some(reason.to_string());
    }
    status
        .container_statuses
        .as_ref()?
        .iter()
        .filter_map(|container| container.state.as_ref())
        .filter_map(|state| state.terminated.as_ref())
        .find_map(|terminated| {
            terminated
                .message
                .clone()
                .or_else(|| terminated.reason.clone())
        })
}

pub fn pod_phase(pod: &Pod) -> &'static str {
    match pod.status.as_ref().and_then(|s| s.phase.as_deref()) {
        Some("Succeeded") => "exited",
        Some("Failed") => "errored",
        Some("Unknown") => "errored",
        Some("Running") => "running",
        Some("Pending") | None => "pending",
        Some(_) => "pending",
    }
}

/// The exit code the first terminated container reported, if any.
pub fn pod_exit_code(pod: &Pod) -> Option<i32> {
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .filter_map(|c| c.state.as_ref()?.terminated.as_ref())
        .map(|t| t.exit_code)
        .next()
}

/// Why a container is stuck waiting, when the kubelet gave up on it (a bad
/// image or config does not heal by waiting).
pub fn pod_fatal_waiting_reason(pod: &Pod) -> Option<String> {
    const FATAL: [&str; 5] = [
        "ErrImagePull",
        "ImagePullBackOff",
        "InvalidImageName",
        "CreateContainerConfigError",
        "CreateContainerError",
    ];
    pod.status
        .as_ref()?
        .container_statuses
        .as_ref()?
        .iter()
        .filter_map(|c| c.state.as_ref()?.waiting.as_ref())
        .find_map(|w| {
            let reason = w.reason.as_deref()?;
            FATAL.contains(&reason).then(|| match w.message.as_deref() {
                Some(m) if !m.trim().is_empty() => format!("{reason}: {m}"),
                _ => reason.to_string(),
            })
        })
}

/// The scheduler's reason a Pending pod has no node: the message of its
/// `PodScheduled=False` condition when the reason is `Unschedulable` (the
/// text of the `FailedScheduling` event, e.g. "0/4 nodes are available: ...").
pub fn pod_unschedulable_message(pod: &Pod) -> Option<String> {
    let condition = pod
        .status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| c.type_ == "PodScheduled" && c.status == "False")?;
    if condition.reason.as_deref() != Some("Unschedulable") {
        return None;
    }
    Some(match condition.message.as_deref().map(str::trim) {
        Some(m) if !m.is_empty() => m.to_string(),
        _ => "Unschedulable".to_string(),
    })
}

/// Whether the kubelet stopped this pod because it outlived its
/// `activeDeadlineSeconds`. The pod and the terminated container both carry
/// `DeadlineExceeded`; either is enough, and the reconciler gives such a
/// session its own end reason rather than the generic failure note.
pub fn pod_hit_active_deadline(pod: &Pod) -> bool {
    const DEADLINE_EXCEEDED: &str = "DeadlineExceeded";
    let Some(status) = pod.status.as_ref() else {
        return false;
    };
    if status.reason.as_deref() == Some(DEADLINE_EXCEEDED) {
        return true;
    }
    status.container_statuses.as_ref().is_some_and(|statuses| {
        statuses.iter().any(|container| {
            container
                .state
                .as_ref()
                .and_then(|state| state.terminated.as_ref())
                .and_then(|terminated| terminated.reason.as_deref())
                == Some(DEADLINE_EXCEEDED)
        })
    })
}

/// Extract a session id only from the engine-owned label, never from a pod
/// name supplied by an external caller.
pub fn session_id_from_pod(pod: &Pod) -> Option<Uuid> {
    pod.metadata
        .labels
        .as_ref()?
        .get("vogt.session")?
        .parse()
        .ok()
}

type ResourceMap = BTreeMap<String, k8s_openapi::apimachinery::pkg::api::resource::Quantity>;

/// The deployment defaults with a template policy's entries laid over them.
fn merge_resources(defaults: &ResourceMap, over: Option<&ResourceMap>) -> ResourceMap {
    let mut merged = defaults.clone();
    if let Some(over) = over {
        merged.extend(over.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    merged
}

/// The source a pod-backed session checks out (WI-3369): the project's own
/// descriptor when the session carries one, else the deployment's default.
/// The provider is picked from `registry` by the descriptor's kind, and a
/// source it cannot serve is refused before anything is created.
pub fn session_source(
    requested: Option<&SourceDescriptor>,
    registry: &crate::source_provider::SourceRegistry,
) -> std::result::Result<SourceDescriptor, String> {
    let source = match requested {
        Some(s) => s.clone(),
        None => {
            tracing::warn!(
                "session has no project source; using the deprecated deployment default"
            );
            registry
                .default_source()
                .ok_or("the session names no source and the deployment configures no default")?
        }
    };
    let provider = registry
        .for_source(&source)
        .map_err(|e| format!("project source cannot be served: {e}"))?;
    provider.validate(&source).map_err(|e| e.to_string())?;
    Ok(source)
}

/// The pod annotation that carries a session's age limit in seconds. The
/// limit is never `activeDeadlineSeconds`: Kubernetes cannot lift that from a
/// running pod, and a worker promoted to oversight or pinned awake must not
/// be ended at it (WI-4519). The reconciler enforces this one and checks the
/// session's role and pin at that moment.
pub const DEADLINE_ANNOTATION: &str = "vogt.session-deadline-seconds";

/// Drop the pod's age limit, for a session that must not be ended at a fixed
/// age (WI-4519).
pub fn clear_active_deadline(pod: &mut Pod) {
    if let Some(annotations) = pod.metadata.annotations.as_mut() {
        annotations.remove(DEADLINE_ANNOTATION);
    }
}

/// The pod's age limit from [`DEADLINE_ANNOTATION`], if it has one.
pub fn pod_deadline(pod: &Pod) -> Option<Duration> {
    let secs: u64 = pod
        .metadata
        .annotations
        .as_ref()?
        .get(DEADLINE_ANNOTATION)?
        .parse()
        .ok()?;
    (secs > 0).then(|| Duration::from_secs(secs))
}

#[expect(
    clippy::too_many_arguments,
    reason = "the parameters mirror the call's inputs; a params struct would churn every caller"
)]
pub fn pod_template(
    cfg: &PodConfig,
    template: &SessionTemplate,
    id: Uuid,
    source: &SourceDescriptor,
    source_env: &[(String, String)],
    kind: &str,
    account: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    permission_mode: Option<&str>,
    codex_approval_policy: &str,
    command: &[String],
    tier: Option<&str>,
) -> Pod {
    let mut labels = BTreeMap::from([
        ("vogt.session".into(), id.to_string()),
        ("vogt.kind".into(), kind.into()),
        (
            "vogt.project".into(),
            sanitize_project_label(source.location.repo()),
        ),
        (ENGINE_LABEL.into(), cfg.engine_id.clone()),
    ]);
    if let Some(account) = account {
        labels.insert("vogt.account".into(), account.into());
    }
    if tier.is_some() {
        labels.insert(TIER_LABEL.into(), ESTATE_ADMIN_LABEL_VALUE.into());
    }
    let bootstrap_name = bootstrap_secret_name(id);
    let image = template
        .env
        .iter()
        .find_map(|(k, v)| (k == "VOGT_SESSION_IMAGE").then_some(v.as_str()))
        .unwrap_or(&cfg.default_image);
    let mut env = pod_env(
        cfg,
        source,
        source_env,
        id,
        permission_mode,
        codex_approval_policy,
    );
    if let Some(tier) = tier {
        env.push(EnvVar {
            name: crate::pty::AGENT_AUTH_TIER_ENV.into(),
            value: Some(tier.into()),
            ..Default::default()
        });
        let secret_data = tier_identity_secret_data();
        let keys: Vec<&str> = secret_data.iter().map(|(k, _)| *k).collect();
        env.extend(tier_pod_env(
            crate::pty::tier_identity_passthrough_enabled(),
            &tier_identity_literal_pairs(),
            &keys,
            &tier_secret_name_for(&bootstrap_name),
        ));
    }
    if let Some(model) = model {
        env.push(EnvVar {
            name: "VOGT_MODEL".into(),
            value: Some(model.into()),
            ..Default::default()
        });
    }
    // The session agent builds the pod's Claude line itself (WI-3881), so the
    // effort the engine validated has to travel with the pod the same way the
    // model does.
    if let Some(effort) = effort {
        env.push(EnvVar {
            name: "VOGT_EFFORT".into(),
            value: Some(effort.into()),
            ..Default::default()
        });
    }
    env.push(EnvVar {
        name: "TMPDIR".into(),
        value: Some(SESSION_TMPDIR.into()),
        ..Default::default()
    });
    env.push(EnvVar {
        name: "VOGT_CLAUDE_MESSAGING_SOCKET".into(),
        value: Some(CLAUDE_MESSAGING_SOCKET.into()),
        ..Default::default()
    });
    env.push(EnvVar {
        name: "RUSTUP_HOME".into(),
        value: Some(SESSION_RUSTUP_HOME.into()),
        ..Default::default()
    });
    env.push(EnvVar {
        name: "RUSTUP_AUTO_INSTALL".into(),
        value: Some("1".into()),
        ..Default::default()
    });
    let policy = cfg.template_policies.get(&template.name);
    push_tool_cap_env(&mut env, effective_limits(cfg, policy));
    env.extend(PRIVATE_CACHE_ENV.iter().map(|(name, value)| EnvVar {
        name: (*name).into(),
        value: Some((*value).into()),
        ..Default::default()
    }));
    // A shell template with no command is a person's interactive shell
    // (WI-4521): the pod runs a login shell, never the deployment's agent CLI.
    // Left empty, the session agent would boot `cfg.cli` (Codex on vogt-dev)
    // in its driven posture. A tagless no-command template (the built-in Pod)
    // still boots the CLI.
    let login_shell = POD_LOGIN_SHELL.map(String::from);
    let command = if command.is_empty() && is_shell_template(template) {
        &login_shell[..]
    } else {
        command
    };
    // An agent template (`vogt-agent-auth run -- claude`) names the pod's CLI
    // instead of its argv (WI-3169): the session agent builds that CLI's
    // command line itself, with the driven-session policy, the MCP set and
    // the conversation, which a raw argv would leave out. Without this every
    // pod ran the deployment's `cli` whatever the template asked for.
    let agent = crate::agent_cli::agent_name(command)
        .filter(|name| matches!(name.as_str(), "claude" | "codex" | "opencode" | "agy"));
    if let Some(agent) = &agent {
        if let Some(cli) = env.iter_mut().find(|e| e.name == "VOGT_CLI") {
            cli.value = Some(agent.clone());
        }
    }
    // WI-4832: a Claude Code pod under an account with a long-lived token
    // gets it from a per-session Secret, so the pod needs no credentials
    // copy and has no refresh token to burn. Only the reference is in the spec.
    if crate::claude_oauth_token::token_for_session(account, Some(command), |name| {
        std::env::var(name).ok()
    })
    .is_some()
    {
        env.push(claude_oauth_env(&claude_oauth_secret_name_for(
            &bootstrap_name,
        )));
    }
    // Any other requested argv runs in the PTY (the session agent reads it);
    // the container command stays the image entrypoint.
    if !command.is_empty() && agent.is_none() {
        env.push(EnvVar {
            name: "VOGT_SESSION_COMMAND".into(),
            value: Some(serde_json::to_string(command).expect("argv serialises")),
            ..Default::default()
        });
    }
    if let Some(endpoint) = &cfg.sccache_endpoint {
        env.push(EnvVar {
            name: "SCCACHE_ENDPOINT".into(),
            value: Some(endpoint.clone()),
            ..Default::default()
        });
    }
    // Each cache object is optional: an empty name leaves it out.
    let mut env_from = Vec::new();
    if !cfg.cache_env_config_map.is_empty() {
        env_from.push(EnvFromSource {
            config_map_ref: Some(ConfigMapEnvSource {
                name: cfg.cache_env_config_map.clone(),
                optional: Some(false),
            }),
            ..Default::default()
        });
    }
    if !cfg.cache_secret.is_empty() {
        env_from.push(EnvFromSource {
            secret_ref: Some(SecretEnvSource {
                name: cfg.cache_secret.clone(),
                optional: Some(false),
            }),
            ..Default::default()
        });
    }
    let mut mounts = Vec::new();
    let mut volumes = Vec::new();
    let work_limit = effective_work_size_limit(cfg, policy);
    // The workspace tree (WI-3373) is a pod-local emptyDir built by an init
    // container and mounted read-only here. The session's clone keeps its own
    // writable emptyDir at `<dir>/session`, a nested mount beneath the
    // read-only tree, so the workspace files are ancestors of the session's
    // cwd exactly as they are on a host.
    if let Some(workspace) = &cfg.workspace {
        mounts.push(VolumeMount {
            name: WORKSPACE_VOLUME.into(),
            mount_path: workspace.dir.clone(),
            read_only: Some(true),
            ..Default::default()
        });
        volumes.push(Volume {
            name: WORKSPACE_VOLUME.into(),
            empty_dir: Some(bounded_work_dir(&work_limit)),
            ..Default::default()
        });
        // `~/Working/notes` must be writable although the tree is not (the
        // design-breakdown skill writes design docs there).
        mounts.push(VolumeMount {
            name: NOTES_VOLUME.into(),
            mount_path: workspace.notes_dir(),
            ..Default::default()
        });
        volumes.push(Volume {
            name: NOTES_VOLUME.into(),
            empty_dir: Some(bounded_empty_dir(cfg)),
            ..Default::default()
        });
    }
    // The tool caches are private to the pod: an emptyDir that goes with it.
    // The shared per-node claim is mounted read-only beside it, never at the
    // path a tool writes to (WI-3242).
    mounts.push(VolumeMount {
        name: PRIVATE_CACHE_VOLUME.into(),
        mount_path: PRIVATE_CACHE_DIR.into(),
        ..Default::default()
    });
    volumes.push(Volume {
        name: PRIVATE_CACHE_VOLUME.into(),
        empty_dir: Some(bounded_work_dir(&work_limit)),
        ..Default::default()
    });
    if !cfg.cache_pvc.is_empty() {
        mounts.push(VolumeMount {
            name: SHARED_CACHE_VOLUME.into(),
            mount_path: SHARED_CACHE_DIR.into(),
            read_only: Some(true),
            ..Default::default()
        });
        volumes.push(Volume {
            name: SHARED_CACHE_VOLUME.into(),
            persistent_volume_claim: Some(PersistentVolumeClaimVolumeSource {
                claim_name: cfg.cache_pvc.clone(),
                read_only: Some(true),
            }),
            ..Default::default()
        });
    }
    // Host seeds are read-only at both the volume and the mount, so they can
    // never be a path between sessions.
    for (name, host, dir, env_name) in [
        (
            "cargo-seed",
            &cfg.cargo_seed_host_path,
            "/cache-ro/cargo-seed",
            "VOGT_CARGO_SEED_DIR",
        ),
        (
            "pnpm-seed",
            &cfg.pnpm_seed_host_path,
            "/cache-ro/pnpm-seed",
            "VOGT_PNPM_SEED_DIR",
        ),
    ] {
        let Some(host) = host else { continue };
        mounts.push(VolumeMount {
            name: name.into(),
            mount_path: dir.into(),
            read_only: Some(true),
            // Submounts under the seed are read-only too where the runtime
            // supports it; older ones ignore the request.
            recursive_read_only: Some("IfPossible".into()),
            ..Default::default()
        });
        volumes.push(Volume {
            name: name.into(),
            host_path: Some(HostPathVolumeSource {
                path: host.clone(),
                type_: Some("Directory".into()),
            }),
            ..Default::default()
        });
        env.push(EnvVar {
            name: env_name.into(),
            value: Some(dir.into()),
            ..Default::default()
        });
    }
    if !cfg.kache_config_map.is_empty() {
        mounts.push(VolumeMount {
            name: "kache-config".into(),
            mount_path: "/etc/kache".into(),
            read_only: Some(true),
            ..Default::default()
        });
        volumes.push(Volume {
            name: "kache-config".into(),
            config_map: Some(ConfigMapVolumeSource {
                name: cfg.kache_config_map.clone(),
                ..Default::default()
            }),
            ..Default::default()
        });
    }
    // The root filesystem is read-only (F5b): the writable paths the
    // entrypoint and the agents need are per-pod emptyDirs, never shared
    // storage. CODEX_HOME, CLAUDE_CONFIG_DIR and XDG_CONFIG_HOME default
    // under HOME, so the home mount covers them too.
    // The work tree holds build output, so it takes the larger work limit;
    // home, `/tmp` and the run dir take the tmp limit.
    for (name, dir, empty_dir) in [
        (
            "session-home",
            HOME_MOUNT.to_string(),
            bounded_home_dir(cfg),
        ),
        ("session-tmp", TMP_MOUNT.to_string(), bounded_empty_dir(cfg)),
        (
            "session-work",
            cfg.work_dir(),
            bounded_work_dir(&work_limit),
        ),
        (
            "session-run",
            RUNTIME_MOUNT.to_string(),
            bounded_empty_dir(cfg),
        ),
    ] {
        mounts.push(VolumeMount {
            name: name.into(),
            sub_path: (name == "session-tmp").then(|| TMP_SUBPATH.into()),
            mount_path: dir,
            ..Default::default()
        });
        volumes.push(Volume {
            name: name.into(),
            empty_dir: Some(empty_dir),
            ..Default::default()
        });
    }
    // The bootstrap credential is a file, never a pod-spec value. The Secret
    // it names is created right after the pod (it needs the pod's uid to be
    // owned by it); the kubelet holds the container until the volume resolves.
    mounts.push(VolumeMount {
        name: BOOTSTRAP_VOLUME.into(),
        mount_path: BOOTSTRAP_MOUNT_DIR.into(),
        read_only: Some(true),
        ..Default::default()
    });
    volumes.push(Volume {
        name: BOOTSTRAP_VOLUME.into(),
        secret: Some(SecretVolumeSource {
            secret_name: Some(bootstrap_name.clone()),
            default_mode: Some(0o400),
            optional: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    });
    // A session pod is bounded by its template's policy or the deployment
    // default, so a wedged agent cannot hold a node until an operator
    // notices. Zero in the deployment config leaves it unset. The engine's
    // reconciler enforces it from an annotation, not the kubelet from
    // `activeDeadlineSeconds` (WI-4519).
    let active_deadline_seconds = policy.and_then(|p| p.active_deadline_seconds).or_else(|| {
        (!cfg.session_deadline.is_zero())
            .then(|| i64::try_from(cfg.session_deadline.as_secs()).unwrap_or(i64::MAX))
    });
    Pod {
        metadata: ObjectMeta {
            name: Some(pod_name(id)),
            namespace: Some(cfg.namespace.clone()),
            labels: Some(labels),
            annotations: Some(
                std::iter::once((
                    "vogt.project-url".to_string(),
                    source_url(source).to_string(),
                ))
                .chain(
                    active_deadline_seconds
                        .map(|s| (DEADLINE_ANNOTATION.to_string(), s.to_string())),
                )
                // The sidecar itself is added at create, and only once the
                // engine holds a key for it (WI-4715).
                .chain(
                    (cfg.tailnet.is_some() && policy.is_some_and(|p| p.tailnet)).then(|| {
                        (
                            crate::session_tailnet::TAILNET_ANNOTATION.to_string(),
                            crate::session_tailnet::TAILNET_REQUESTED.to_string(),
                        )
                    }),
                )
                .collect(),
            ),
            ..Default::default()
        },
        spec: Some(PodSpec {
            init_containers: Some(
                std::iter::once(tmpdir_init_container(image))
                    .chain(cfg.workspace.as_ref().map(|workspace| {
                        workspace_init_container(workspace, &cfg.engine_endpoint, id, image)
                    }))
                    .collect(),
            ),
            containers: vec![Container {
                name: SESSION_CONTAINER.into(),
                image: Some(image.into()),
                env: Some(env),
                env_from: Some(env_from),
                volume_mounts: Some(mounts),
                resources: Some({
                    let requests = merge_resources(
                        &cfg.resource_requests,
                        policy.and_then(|p| p.resource_requests.as_ref()),
                    );
                    let limits = container_limits(cfg, policy);
                    ResourceRequirements {
                        requests: (!requests.is_empty()).then_some(requests),
                        limits: (!limits.is_empty()).then_some(limits),
                        claims: None,
                    }
                }),
                security_context: Some(SecurityContext {
                    allow_privilege_escalation: Some(false),
                    read_only_root_filesystem: Some(true),
                    capabilities: Some(Capabilities {
                        drop: Some(vec!["ALL".into()]),
                        ..Default::default()
                    }),
                    seccomp_profile: agent_seccomp_profile(template),
                    app_armor_profile: agent_apparmor_profile(template),
                    ..Default::default()
                }),
                lifecycle: Some(checkpoint_lifecycle()),
                ..Default::default()
            }],
            termination_grace_period_seconds: Some(CHECKPOINT_GRACE_SECONDS),
            service_account_name: Some(cfg.service_account.clone()),
            automount_service_account_token: Some(false),
            security_context: Some(PodSecurityContext {
                run_as_non_root: Some(true),
                run_as_user: Some(1000),
                run_as_group: Some(1000),
                fs_group: Some(1000),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            node_selector: {
                let selector = merged_node_selector(cfg, policy);
                (!selector.is_empty()).then_some(selector)
            },
            affinity: merged_affinity(cfg, policy),
            tolerations: (!cfg.tolerations.is_empty()).then(|| cfg.tolerations.clone()),
            node_name: (!cfg.cache_node.is_empty()).then(|| cfg.cache_node.clone()),
            image_pull_secrets: cfg.image_pull_secret.as_ref().map(|name| {
                vec![k8s_openapi::api::core::v1::LocalObjectReference { name: name.clone() }]
            }),
            volumes: Some(volumes),
            priority_class_name: cfg.priority_class.clone(),
            restart_policy: Some("Never".into()),
            ..Default::default()
        }),
        ..Default::default()
    }
}
/// Makes the `/tmp` directory, mode 1777, on the `/tmp` emptyDir (GH #1466),
/// and [`SESSION_TMPDIR`] in it as the session user, mode 0700 (clearing the
/// setgid bit the directory inherits), before the session
/// container starts (WI-4513). It also layers [`SESSION_RUSTUP_HOME`] over the
/// image's baked toolchains, when the image has any (WI-4514).
fn tmpdir_init_container(image: &str) -> Container {
    // The paths the session container sees as `/tmp` and `SESSION_TMPDIR`.
    let tmp = format!("{TMP_VOLUME_ROOT}/{TMP_SUBPATH}");
    let session_tmpdir = format!(
        "{tmp}{}",
        SESSION_TMPDIR
            .strip_prefix(TMP_MOUNT)
            .unwrap_or(SESSION_TMPDIR)
    );
    Container {
        name: TMPDIR_INIT_CONTAINER.into(),
        image: Some(image.into()),
        command: Some(vec!["sh".into(), "-c".into()]),
        args: Some(vec![format!(
            "mkdir -p {tmp} && chmod 1777 {tmp} && chmod g-s {tmp} \
             && mkdir -p {session_tmpdir} && chmod 0700 {session_tmpdir} \
             && if [ -d {BAKED_RUSTUP_HOME}/toolchains ]; then \
             mkdir -p {SESSION_RUSTUP_HOME}/toolchains \
             && cp {BAKED_RUSTUP_HOME}/settings.toml {SESSION_RUSTUP_HOME}/ \
             && for t in {BAKED_RUSTUP_HOME}/toolchains/*; do \
             ln -sfn \"$t\" \"{SESSION_RUSTUP_HOME}/toolchains/${{t##*/}}\" || exit 1; done; fi"
        )]),
        volume_mounts: Some(vec![
            VolumeMount {
                name: "session-tmp".into(),
                mount_path: TMP_VOLUME_ROOT.into(),
                ..Default::default()
            },
            VolumeMount {
                name: PRIVATE_CACHE_VOLUME.into(),
                mount_path: PRIVATE_CACHE_DIR.into(),
                ..Default::default()
            },
        ]),
        resources: Some(ResourceRequirements {
            requests: Some(BTreeMap::from([
                (
                    "cpu".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("10m".into()),
                ),
                (
                    "memory".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("16Mi".into()),
                ),
            ])),
            limits: Some(BTreeMap::from([
                (
                    "cpu".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("100m".into()),
                ),
                (
                    "memory".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("32Mi".into()),
                ),
            ])),
            claims: None,
        }),
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            read_only_root_filesystem: Some(true),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".into()]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Fetches the engine's filtered workspace snapshot into the pod-local tree
/// (WI-3373/WI-3374, redesigned by WI-4127). It runs before the session
/// container and exits.
///
/// The credential is the pod's existing one-use bootstrap token, mounted from
/// the same per-pod Secret as before and presented from a 0600 curl config
/// file, never on a command line. The route's check does not consume it, so
/// the session container's bootstrap still works. A failed fetch is
/// best-effort: the session keeps the pre-workspace tree instead of failing to
/// boot.
const WORKSPACE_INIT_SCRIPT: &str = r#"set -eu
umask 077
root=${WORKSPACE_ROOT:?WORKSPACE_ROOT is required}
url=${WORKSPACE_SNAPSHOT_URL:?WORKSPACE_SNAPSHOT_URL is required}
token_file=${WORKSPACE_TOKEN_FILE:?WORKSPACE_TOKEN_FILE is required}
mkdir -p "$root/session" "$root/notes"
# Every "continuing without" path leaves its reason here; the session
# entrypoint prints it as a warning, since the tree is otherwise silently empty.
unavailable() {
  printf '%s\n' "$1" >"$root/.workspace-unavailable" 2>/dev/null || true
  chmod 644 "$root/.workspace-unavailable" 2>/dev/null || true
}
if [ ! -r "$token_file" ]; then
  echo 'workspace-init: bootstrap credential is not readable; continuing without the workspace tree' >&2
  unavailable "bootstrap credential is not readable"
  exit 0
fi
token=$(cat "$token_file")
if [ -z "$token" ]; then
  echo 'workspace-init: bootstrap credential is empty; continuing without the workspace tree' >&2
  unavailable "bootstrap credential is empty"
  exit 0
fi
archive=/tmp/workspace-snapshot.tar.gz
auth=/tmp/workspace-curl.conf
printf 'header = "Authorization: Bearer %s"\n' "$token" >"$auth"
chmod 600 "$auth"
unset token
# Retry a connection the engine has not started accepting yet (pod network
# not ready; curl 6/7/28/35/52/55/56), like the session entrypoint's bootstrap.
backoff_ms=250; waited_ms=0; max_wait_ms=15000
while :; do
  rc=0
  curl --silent --show-error --fail --connect-timeout 5 --max-time 120 --config "$auth" -o "$archive" "$url" || rc=$?
  [ "$rc" -eq 0 ] && break
  case "$rc" in 6|7|28|35|52|55|56) [ "$waited_ms" -lt "$max_wait_ms" ] || break ;; *) break ;; esac
  sleep "$(awk -v ms="$backoff_ms" 'BEGIN { printf "%.3f", ms / 1000 }')"
  waited_ms=$((waited_ms + backoff_ms)); backoff_ms=$((backoff_ms * 2)); [ "$backoff_ms" -le 2000 ] || backoff_ms=2000
done
rm -f "$auth"
if [ "$rc" -ne 0 ]; then
  rm -f "$archive"
  echo "workspace-init: could not fetch the workspace snapshot (curl exit $rc); continuing without it" >&2
  unavailable "could not fetch the workspace snapshot (curl exit $rc)"
  exit 0
fi
if ! tar -xzf "$archive" -C "$root" --no-same-owner --no-same-permissions; then
  rm -f "$archive"
  echo 'workspace-init: could not unpack the workspace snapshot; continuing without it' >&2
  unavailable "could not unpack the workspace snapshot"
  exit 0
fi
rm -f "$archive"
printf 'workspace-init: workspace tree ready at %s
' "$root" >&2
"#;

fn workspace_init_container(
    workspace: &PodWorkspace,
    engine_endpoint: &str,
    id: Uuid,
    image: &str,
) -> Container {
    let env = |name: &str, value: &str| EnvVar {
        name: name.into(),
        value: Some(value.into()),
        ..Default::default()
    };
    Container {
        name: WORKSPACE_INIT_CONTAINER.into(),
        image: Some(image.into()),
        // The image is the session image, so git, python3 and the installer's
        // shell are the pinned ones, and the admission policy that pins the
        // session image covers this container too.
        command: Some(vec!["sh".into(), "-c".into()]),
        args: Some(vec![WORKSPACE_INIT_SCRIPT.into()]),
        env: Some(vec![
            env("WORKSPACE_ROOT", &workspace.dir),
            env(
                "WORKSPACE_SNAPSHOT_URL",
                &format!(
                    "{}/api/agent-auth/sessions/{id}/workspace",
                    engine_endpoint.trim_end_matches('/')
                ),
            ),
            env("WORKSPACE_TOKEN_FILE", BOOTSTRAP_TOKEN_PATH),
        ]),
        volume_mounts: Some(vec![
            VolumeMount {
                name: WORKSPACE_VOLUME.into(),
                mount_path: workspace.dir.clone(),
                ..Default::default()
            },
            // The pod's existing one-use bootstrap token, read-only. It is
            // the same Secret the session container mounts; this adds no
            // workspace credential.
            VolumeMount {
                name: BOOTSTRAP_VOLUME.into(),
                mount_path: BOOTSTRAP_MOUNT_DIR.into(),
                read_only: Some(true),
                ..Default::default()
            },
            // Writable HOME for curl's temporary files; the container root is
            // read-only like the session container's.
            VolumeMount {
                name: "session-home".into(),
                mount_path: HOME_MOUNT.into(),
                ..Default::default()
            },
            VolumeMount {
                name: "session-tmp".into(),
                mount_path: TMP_MOUNT.into(),
                sub_path: Some(TMP_SUBPATH.into()),
                ..Default::default()
            },
        ]),
        resources: Some(ResourceRequirements {
            requests: Some(BTreeMap::from([
                (
                    "cpu".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("50m".into()),
                ),
                (
                    "memory".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("64Mi".into()),
                ),
                (
                    "ephemeral-storage".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("64Mi".into()),
                ),
            ])),
            limits: Some(BTreeMap::from([
                (
                    "cpu".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("500m".into()),
                ),
                (
                    "memory".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("256Mi".into()),
                ),
                (
                    "ephemeral-storage".into(),
                    k8s_openapi::apimachinery::pkg::api::resource::Quantity("512Mi".into()),
                ),
            ])),
            claims: None,
        }),
        security_context: Some(SecurityContext {
            allow_privilege_escalation: Some(false),
            read_only_root_filesystem: Some(true),
            capabilities: Some(Capabilities {
                drop: Some(vec!["ALL".into()]),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[derive(Clone)]
pub struct PodBackendFactory {
    pub cfg: Arc<PodConfig>,
    pub client: Client,
    /// The kache provisioner, when configured (WI-3242).
    pub cache: Option<Arc<dyn CacheProvisioner>>,
    /// Pod uid to the kache allocation it holds, so teardown can release it.
    /// Filled at create and from listed pods' labels (an adopted pod).
    allocations: Arc<dashmap::DashMap<String, String>>,
    /// Mints each tailnet pod's auth key (WI-4715); `None` when the
    /// deployment has the flag off or no OAuth secret.
    tailnet: Option<Arc<dyn TailnetMinter>>,
}
impl PodBackendFactory {
    pub async fn new(cfg: PodConfig) -> Result<Self> {
        let client = cfg.client().await?;
        let cache = HttpCacheProvisioner::from_config(&cfg)?
            .map(|p| Arc::new(p) as Arc<dyn CacheProvisioner>);
        let tailnet = match &cfg.tailnet {
            Some(tailnet) => {
                let minter =
                    HttpTailnetMinter::from_lookup(tailnet, |name| std::env::var(name).ok())?;
                if minter.is_none() {
                    tracing::warn!(
                        "ENGINE_POD_TAILNET is on but {} is not set; tailnet pods start \
                         without their sidecar",
                        session_tailnet::OAUTH_SECRET_ENV
                    );
                }
                minter.map(|m| Arc::new(m) as Arc<dyn TailnetMinter>)
            }
            None => None,
        };
        Ok(Self::from_parts(Arc::new(cfg), client, cache).with_tailnet(tailnet))
    }
    /// The factory with `minter` minting its tailnet pods' keys.
    pub fn with_tailnet(mut self, minter: Option<Arc<dyn TailnetMinter>>) -> Self {
        self.tailnet = minter;
        self
    }
    pub fn from_parts(
        cfg: Arc<PodConfig>,
        client: Client,
        cache: Option<Arc<dyn CacheProvisioner>>,
    ) -> Self {
        Self {
            cfg,
            client,
            cache,
            allocations: Arc::default(),
            tailnet: None,
        }
    }
    /// Mint the pod's tailnet key and give the pod its sidecar, when the
    /// template asked for one. A mint that fails never fails the session: the
    /// pod starts without the sidecar, marked `unavailable`, and the session's
    /// output and the audit log say why (the reason carries no secret).
    async fn prepare_tailnet(&self, id: Uuid, pod: &mut Pod) -> Option<(TailnetKey, String)> {
        if !session_tailnet::requested(pod) {
            return None;
        }
        let minted = match (&self.cfg.tailnet, &self.tailnet) {
            (Some(cfg), Some(minter)) => minter.mint(id).await.map(|key| (cfg, key)),
            (None, _) => Err(ApiError::Config("ENGINE_POD_TAILNET is off".into())),
            (Some(_), None) => Err(ApiError::Config(format!(
                "{} is not set",
                session_tailnet::OAUTH_SECRET_ENV
            ))),
        };
        match minted {
            Ok((cfg, key)) => {
                let name = session_tailnet::tailnet_secret_name(id);
                session_tailnet::attach(pod, cfg, id, &name);
                tracing::info!(
                    target: "vogt::audit", session_id = %id, key_id = %key.id,
                    node = %session_tailnet::node_hostname(id),
                    "minted the session pod's tailnet key"
                );
                Some((key, name))
            }
            Err(e) => {
                session_tailnet::mark(pod, session_tailnet::TAILNET_UNAVAILABLE);
                note_tailnet_unavailable(id, &e.to_string());
                None
            }
        }
    }
    /// Revoke a key whose pod will never use it; it would expire on its own,
    /// so a failure is only logged.
    async fn revoke_tailnet(&self, id: Uuid, key: &TailnetKey) {
        let Some(minter) = &self.tailnet else { return };
        if let Err(e) = minter.revoke(&key.id).await {
            tracing::warn!(
                target: "vogt::audit", session_id = %id, key_id = %key.id, error = %e,
                "could not revoke the unused tailnet key; it expires on its own"
            );
        }
    }
    /// Release a kache allocation; a failure is logged, the provisioner's
    /// sweep is the backstop.
    async fn release_cache(&self, id: Uuid, allocation: &str) {
        let Some(cache) = &self.cache else { return };
        match cache.release(allocation).await {
            Ok(()) => tracing::info!(
                target: "vogt::audit", session_id = %id, allocation,
                "released the session's kache allocation"
            ),
            Err(e) => tracing::warn!(
                target: "vogt::audit", session_id = %id, allocation, error = %e,
                "could not release the session's kache allocation; the provisioner sweep will"
            ),
        }
    }
    pub async fn create(&self, pod: Pod) -> Result<Pod> {
        let shared = shared_writable_volumes(&pod);
        if !shared.is_empty() {
            return Err(ApiError::Internal(format!(
                "refusing to create a session pod with a shared writable volume: {}",
                shared.join(", ")
            )));
        }
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.cfg.namespace);
        let params = PostParams::default();
        retry_quota_race(QUOTA_RACE_ATTEMPTS, quota_race_backoff, || {
            pods.create(&params, &pod)
        })
        .await
        .map_err(creation_error)
    }

    /// Create the session's pod, then the Secret that carries its bootstrap
    /// credential, owned by that pod so the cluster deletes it with the pod.
    /// The pod spec holds only the Secret's (unique) name; the pod waits in
    /// `ContainerCreating` until the Secret exists. If the Secret cannot be
    /// made the pod is removed, so none is left that can never boot. The
    /// engine never deletes a Secret: the garbage collector does.
    pub async fn create_resources(&self, id: Uuid, token: &[u8], pod: Pod) -> Result<Pod> {
        let name = bootstrap_secret_name_in(&pod).ok_or_else(|| {
            ApiError::BadRequest("session pod has no bootstrap secret volume".into())
        })?;
        // The session's own kache bucket and key, allocated before the pod so
        // a refusal creates nothing. At the provisioner's cap the pod runs
        // with the shared read-only key only.
        let mut pod = pod;
        let allocation = match &self.cache {
            Some(cache) => {
                let shared = shared_writable_volumes(&pod);
                if !shared.is_empty() {
                    return Err(ApiError::Internal(format!(
                        "refusing to create a session pod with a shared writable volume: {}",
                        shared.join(", ")
                    )));
                }
                match cache.allocate().await? {
                    Some(alloc) => {
                        session_cache::attach(&mut pod, &alloc.allocation_id);
                        tracing::info!(
                            target: "vogt::audit", session_id = %id,
                            allocation = %alloc.allocation_id,
                            "allocated the session's kache bucket"
                        );
                        Some(alloc)
                    }
                    None => {
                        tracing::warn!(
                            session = %id,
                            "the kache provisioner is at its cap; this pod gets the shared \
                             read-only cache key only"
                        );
                        None
                    }
                }
            }
            None => None,
        };
        let tailnet = self.prepare_tailnet(id, &mut pod).await;
        let auth = crate::agent_stream::global();
        auth.issue(id, token).await;
        let created = match self.create(pod).await {
            Ok(created) => created,
            Err(e) => {
                auth.withdraw(id).await;
                if let Some(alloc) = &allocation {
                    self.release_cache(id, &alloc.allocation_id).await;
                }
                if let Some((key, _)) = &tailnet {
                    self.revoke_tailnet(id, key).await;
                }
                return Err(e);
            }
        };
        let secret = bootstrap_secret(&self.cfg, id, &name, token, &created);
        let api = Api::<Secret>::namespaced(self.client.clone(), &self.cfg.namespace);
        let mut made = api
            .create(&PostParams::default(), &secret)
            .await
            .map(|_| ())
            .map_err(|e| format!("creating bootstrap secret: {e}"));
        if let (Ok(()), Some(alloc)) = (&made, &allocation) {
            let secret = session_cache::session_cache_secret(&self.cfg, id, alloc, &created);
            // The error names the Secret, never its data.
            made = api
                .create(&PostParams::default(), &secret)
                .await
                .map(|_| ())
                .map_err(|e| format!("creating session cache secret: {e}"));
        }
        if let (Ok(()), Some(tier_name)) = (&made, tier_secret_name_in(&created)) {
            let data = tier_identity_secret_data();
            let secret = tier_identity_secret(&self.cfg, id, &tier_name, &data, &created);
            // The error names the Secret, never its data.
            made = api
                .create(&PostParams::default(), &secret)
                .await
                .map(|_| ())
                .map_err(|e| format!("creating tier identity secret: {e}"));
        }
        if let (Ok(()), Some(secret_name)) = (&made, claude_oauth_secret_name_in(&created)) {
            // The pod names the account; the value is read here, not carried.
            let token = crate::claude_oauth_token::token_for(
                created
                    .metadata
                    .labels
                    .as_ref()
                    .and_then(|l| l.get("vogt.account"))
                    .map(String::as_str),
            );
            made = match token {
                Some(token) => {
                    let secret = claude_oauth_secret(&self.cfg, id, &secret_name, &token, &created);
                    // The error names the Secret, never its data.
                    api.create(&PostParams::default(), &secret)
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("creating claude oauth secret: {e}"))
                }
                None => Err("the account's Claude token is no longer configured".to_string()),
            };
        }
        if let (Ok(()), Some((key, name))) = (&made, &tailnet) {
            let secret = session_tailnet::tailnet_secret(&self.cfg, id, name, key, &created);
            // The error names the Secret, never its data.
            made = api
                .create(&PostParams::default(), &secret)
                .await
                .map(|_| ())
                .map_err(|e| format!("creating session tailnet secret: {e}"));
        }
        if let Err(e) = made {
            // No pod will ever present the bootstrap credential.
            auth.withdraw(id).await;
            if let Err(delete_error) = self.delete(id, created.metadata.uid.clone()).await {
                tracing::warn!(
                    session = %id,
                    error = %delete_error,
                    "removing the pod after its bootstrap secret failed also failed; \
                     it may be left behind"
                );
            }
            if let Some(alloc) = &allocation {
                self.release_cache(id, &alloc.allocation_id).await;
            }
            if let Some((key, _)) = &tailnet {
                self.revoke_tailnet(id, key).await;
            }
            return Err(ApiError::Internal(e));
        }
        if let (Some(alloc), Some(uid)) = (&allocation, &created.metadata.uid) {
            self.allocations
                .insert(uid.clone(), alloc.allocation_id.clone());
        }
        Ok(created)
    }

    /// Delete the session's pod. With `uid` the API server refuses (409) when
    /// the pod now under that name is a different one, so a decision made
    /// about an earlier pod cannot remove its replacement. The grace period is
    /// short (`POD_DELETE_GRACE_SECONDS`): the agent has already exited by the
    /// time the engine deletes, and the pod must leave `Terminating` quickly
    /// enough for a wake to create its replacement under the same name. A pod
    /// that is already gone is not an error.
    /// The pod's kache allocation, if it held one, is released once the pod
    /// is deleted (or already gone).
    pub async fn delete(&self, id: Uuid, uid: Option<String>) -> Result<()> {
        self.delete_pod(id, uid.clone()).await?;
        if let Some((_, allocation)) = uid.and_then(|uid| self.allocations.remove(&uid)) {
            self.release_cache(id, &allocation).await;
        }
        Ok(())
    }
    async fn delete_pod(&self, id: Uuid, uid: Option<String>) -> Result<()> {
        let params = DeleteParams {
            grace_period_seconds: Some(POD_DELETE_GRACE_SECONDS),
            preconditions: uid.map(|uid| Preconditions {
                uid: Some(uid),
                resource_version: None,
            }),
            ..Default::default()
        };
        match Api::<Pod>::namespaced(self.client.clone(), &self.cfg.namespace)
            .delete(&pod_name(id), &params)
            .await
        {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(status)) if status.code == 404 => Ok(()),
            Err(e) => Err(ApiError::internal_src("deleting session pod", e)),
        }
    }

    /// Whether the pod that carried `uid` has left the cluster: nothing is
    /// under the session's pod name, or what is there has a different uid (a
    /// replacement). Without a uid, only an empty name counts.
    pub async fn pod_gone(&self, id: Uuid, uid: Option<&str>) -> Result<bool> {
        let found = Api::<Pod>::namespaced(self.client.clone(), &self.cfg.namespace)
            .get_opt(&pod_name(id))
            .await
            .map_err(|e| ApiError::internal_src("reading session pod", e))?;
        Ok(match found {
            None => true,
            Some(pod) => uid.is_some_and(|uid| pod.metadata.uid.as_deref() != Some(uid)),
        })
    }
    pub async fn reconcile(&self) -> Result<Vec<Pod>> {
        let pods = Api::<Pod>::namespaced(self.client.clone(), &self.cfg.namespace)
            .list(&ListParams::default().labels(&session_pod_selector(&self.cfg)))
            .await
            .map_err(|e| ApiError::internal_src("listing session pods", e))?;
        // A pod adopted after an engine restart still holds its allocation.
        for pod in &pods.items {
            if let (Some(uid), Some(allocation)) =
                (&pod.metadata.uid, session_cache::allocation_of(pod))
            {
                self.allocations.entry(uid.clone()).or_insert(allocation);
            }
        }
        Ok(pods.items)
    }

    /// The last [`LOG_TAIL_LINES`] lines the session container wrote. A pod
    /// that exits without a message reports only "Error" in its status, so
    /// this is often the only place the cause of a failed session appears.
    pub async fn pod_log_tail(&self, id: Uuid) -> Result<String> {
        Api::<Pod>::namespaced(self.client.clone(), &self.cfg.namespace)
            .logs(
                &pod_name(id),
                &LogParams {
                    container: Some(SESSION_CONTAINER.into()),
                    tail_lines: Some(LOG_TAIL_LINES),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| ApiError::internal_src("reading session pod logs", e))
    }
}

/// Validate the first agent frame before associating a socket with a session.
/// Authentication remains separate from this parser: the HTTP bearer token is
/// checked by the route, while this prevents a valid token being replayed for
/// another session id.
pub fn validate_agent_hello(frame: &vogt_session_agent::Frame, expected: Uuid) -> Result<()> {
    match frame {
        vogt_session_agent::Frame::Hello { session_id, .. }
            if session_id == &expected.to_string() =>
        {
            Ok(())
        }
        vogt_session_agent::Frame::Hello { .. } => Err(ApiError::Unauthorized),
        _ => Err(ApiError::BadRequest(
            "agent stream must begin with hello".into(),
        )),
    }
}

/// Resume cursors are absolute byte offsets. Rejecting a cursor beyond the
/// observed stream avoids manufacturing output gaps after reconnect.
pub fn validate_resume_cursor(cursor: u64, next_offset: u64) -> Result<u64> {
    if cursor > next_offset {
        return Err(ApiError::BadRequest(
            "agent resume cursor is beyond the output stream".into(),
        ));
    }
    Ok(cursor)
}

/// How many times a pod create is tried when it loses a ResourceQuota race.
const QUOTA_RACE_ATTEMPTS: u32 = 4;

/// Whether a create lost the optimistic-concurrency race on the namespace's
/// ResourceQuota usage: a 409 Conflict ("the object has been modified"), not
/// a 409 AlreadyExists. Retrying it is what kubectl and client-go do.
fn is_quota_race(e: &kube::Error) -> bool {
    matches!(e, kube::Error::Api(status)
        if status.code == 409
            && status.reason != "AlreadyExists"
            && status.message.contains("the object has been modified"))
}

/// The wait before retry `attempt` (1-based): a growing base with jitter, so
/// concurrent creates that collided do not collide again in step.
fn quota_race_backoff(attempt: u32) -> Duration {
    let base = 50 * u64::from(attempt);
    let jitter = (Uuid::new_v4().as_u128() % 100) as u64;
    Duration::from_millis(base + jitter)
}

/// Run `create` until it succeeds, fails with anything but a quota race, or
/// has been tried `attempts` times (WI-4287).
async fn retry_quota_race<T, F, Fut>(
    attempts: u32,
    backoff: impl Fn(u32) -> Duration,
    mut create: F,
) -> std::result::Result<T, kube::Error>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<T, kube::Error>>,
{
    let mut attempt = 1;
    loop {
        match create().await {
            Err(e) if attempt < attempts && is_quota_race(&e) => {
                tracing::info!(attempt, error = %e,
                    "a session pod create lost a ResourceQuota race; retrying");
                tokio::time::sleep(backoff(attempt)).await;
                attempt += 1;
            }
            done => return done,
        }
    }
}

/// Map a refused pod creation to an API error. Only a ResourceQuota refusal
/// (a 403 whose message says the quota was exceeded) is a `Conflict`, carrying
/// the cluster's message, which names the quota and its limit (WI-4232), as is
/// a quota-update race that outlasted its retries (WI-4287). Any
/// other refusal, an RBAC 403 or an admission 422, is the engine's own fault:
/// it is logged in full and reaches the caller as a generic error that names
/// neither the service account nor the namespace.
/// Record on the session that its pod starts without a tailnet: the audit
/// log, and the session's own output when its stream is registered. `why`
/// names the failure (an HTTP status, a missing setting), never a secret.
fn note_tailnet_unavailable(id: Uuid, why: &str) {
    tracing::warn!(
        target: "vogt::audit",
        session = %id,
        reason = why,
        "session tailnet key unavailable; the pod starts without its tailnet sidecar"
    );
    if let Some(link) = crate::agent_stream::global().pod(id) {
        let note = format!(
            "\r\nsession tailnet unavailable: {why}; this pod has no tailnet sidecar, \
             so tailnet ssh and curl will fail in this session\r\n"
        );
        let _ = link.ingest(link.next_offset(), note.as_bytes());
    }
}

fn creation_error(e: kube::Error) -> ApiError {
    match &e {
        kube::Error::Api(status)
            if matches!(status.code, 403 | 422) && status.message.contains("exceeded quota") =>
        {
            ApiError::Conflict(format!(
                "the cluster refused the session pod: {}",
                status.message
            ))
        }
        // Still losing the quota race after every retry: a refusal the caller
        // can retry, so it fails the start rather than leaving it podless.
        kube::Error::Api(status) if is_quota_race(&e) => ApiError::Conflict(format!(
            "the cluster refused the session pod: {}",
            status.message
        )),
        kube::Error::Api(status) if matches!(status.code, 403 | 422) => {
            tracing::error!(code = status.code, message = %status.message,
                "the cluster refused to create a session pod");
            ApiError::Internal(format!(
                "the cluster refused to create the session pod (HTTP {})",
                status.code
            ))
        }
        _ => ApiError::internal_src("creating session pod", e),
    }
}

/// Creates and removes the pod behind a session. The Kubernetes
/// implementation is [`PodBackendFactory`]; tests substitute a fake that runs
/// the agent in-process.
pub trait PodLauncher: Send + Sync {
    /// Create the pod and return its uid. `token` is the one-shot bootstrap
    /// credential already registered with the stream; implementations only
    /// deliver it to the pod. The uid is what a later [`Self::delete`] and
    /// [`Self::gone`] name, so they apply to this pod and never its successor.
    fn create<'a>(&'a self, id: Uuid, token: &'a [u8], pod: Pod) -> CreateFuture<'a>;
    /// Delete the session's pod; `uid` (from the created or listed pod) makes
    /// the delete apply only to that exact pod.
    fn delete(&self, id: Uuid, uid: Option<String>) -> LaunchFuture<'_>;
    /// Whether the pod carrying `uid` is gone from the cluster (absent, or
    /// replaced by a pod with another uid). A deleted pod lingers in
    /// `Terminating` until then and its name cannot be reused.
    fn gone(&self, id: Uuid, uid: Option<String>) -> GoneFuture<'_>;
    /// Every pod in the sessions namespace that carries a session label and
    /// this engine's `vogt.engine` label.
    fn list(&self) -> ListFuture<'_>;
    /// The tail of the session container's log, for a diagnosis the pod's
    /// status does not carry. A launcher with no logs returns an empty string.
    fn log_tail(&self, id: Uuid) -> LogFuture<'_>;
}
pub type LogFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<String>> + Send + 'a>>;
pub type ListFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<Pod>>> + Send + 'a>>;
pub type LaunchFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>;
pub type CreateFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<String>>> + Send + 'a>>;
pub type GoneFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<bool>> + Send + 'a>>;

impl PodLauncher for PodBackendFactory {
    fn create<'a>(&'a self, id: Uuid, token: &'a [u8], pod: Pod) -> CreateFuture<'a> {
        Box::pin(async move {
            self.create_resources(id, token, pod)
                .await
                .map(|created| created.metadata.uid)
        })
    }
    fn delete(&self, id: Uuid, uid: Option<String>) -> LaunchFuture<'_> {
        Box::pin(PodBackendFactory::delete(self, id, uid))
    }
    fn gone(&self, id: Uuid, uid: Option<String>) -> GoneFuture<'_> {
        Box::pin(async move { self.pod_gone(id, uid.as_deref()).await })
    }
    fn list(&self) -> ListFuture<'_> {
        Box::pin(self.reconcile())
    }
    fn log_tail(&self, id: Uuid) -> LogFuture<'_> {
        Box::pin(PodBackendFactory::pod_log_tail(self, id))
    }
}

/// Delete the session pod that carries `uid` and wait, up to `limit`, until it
/// has left the cluster, so a wake that follows can create its replacement
/// under the same name. Returns whether the pod is confirmed gone.
///
/// The delete always carries the uid: a late teardown (a slow API, a retry
/// after a reconnect) must never remove the pod of a later incarnation. With
/// no uid there is nothing safe to name and the pod is left to the reconciler.
pub async fn teardown_pod(
    launcher: &dyn PodLauncher,
    id: Uuid,
    uid: Option<String>,
    limit: Duration,
    poll: Duration,
) -> bool {
    // No uid means the create returned none (WI-4233): look the pod up by
    // its session label instead of leaving it running unseen.
    let uid = match uid {
        Some(uid) => uid,
        None => match launcher.list().await {
            Ok(pods) => match pods
                .iter()
                .find(|p| session_id_from_pod(p) == Some(id))
                .and_then(|p| p.metadata.uid.clone())
            {
                Some(uid) => uid,
                None => return true,
            },
            Err(e) => {
                tracing::warn!(session = %id, error = %e,
                    "no pod uid is known for the stopped session and the pods could not be listed; \
                     the pod is left for the orphan reaper");
                return false;
            }
        },
    };
    if let Err(e) = launcher.delete(id, Some(uid.clone())).await {
        tracing::warn!(session = %id, error = %e,
            "deleting the stopped session's pod failed; the orphan reaper retries after the TTL");
        return false;
    }
    let wait = async {
        loop {
            match launcher.gone(id, Some(uid.clone())).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(e) => {
                    tracing::debug!(session = %id, error = %e, "reading the deleted session pod failed")
                }
            }
            tokio::time::sleep(poll).await;
        }
    };
    let gone = tokio::time::timeout(limit, wait).await.is_ok();
    if !gone {
        tracing::warn!(session = %id, "the deleted session pod is still terminating");
    }
    gone
}

/// The production launcher: connects to the cluster on first use, so an
/// engine with the flag on but no cluster still starts and local sessions
/// are unaffected.
pub struct KubeLauncher {
    cfg: PodConfig,
    factory: tokio::sync::OnceCell<PodBackendFactory>,
}
impl KubeLauncher {
    pub fn new(cfg: PodConfig) -> Self {
        Self {
            cfg,
            factory: tokio::sync::OnceCell::new(),
        }
    }
    pub fn config(&self) -> &PodConfig {
        &self.cfg
    }
    async fn factory(&self) -> Result<&PodBackendFactory> {
        self.factory
            .get_or_try_init(|| PodBackendFactory::new(self.cfg.clone()))
            .await
    }
}
impl PodLauncher for KubeLauncher {
    fn create<'a>(&'a self, id: Uuid, token: &'a [u8], pod: Pod) -> CreateFuture<'a> {
        Box::pin(async move { PodLauncher::create(self.factory().await?, id, token, pod).await })
    }
    fn delete(&self, id: Uuid, uid: Option<String>) -> LaunchFuture<'_> {
        Box::pin(async move { PodLauncher::delete(self.factory().await?, id, uid).await })
    }
    fn gone(&self, id: Uuid, uid: Option<String>) -> GoneFuture<'_> {
        Box::pin(async move { PodLauncher::gone(self.factory().await?, id, uid).await })
    }
    fn list(&self) -> ListFuture<'_> {
        Box::pin(async move { PodLauncher::list(self.factory().await?).await })
    }
    fn log_tail(&self, id: Uuid) -> LogFuture<'_> {
        Box::pin(async move { PodLauncher::log_tail(self.factory().await?, id).await })
    }
}

pub struct PodBackend {
    id: Uuid,
    link: std::sync::Arc<crate::agent_stream::PodLink>,
    size: parking_lot::Mutex<(u16, u16)>,
}
impl PodBackend {
    pub fn new(
        id: Uuid,
        link: std::sync::Arc<crate::agent_stream::PodLink>,
        size: (u16, u16),
    ) -> Self {
        // A raw 0 or 65535 must not reach `current_size()`, the engine's vt100
        // grid or the hibernation record (WI-4567).
        let size = crate::pty::clamp_pty_size(size.0, size.1);
        link.set_pty_size(size);
        Self {
            id,
            link,
            size: parking_lot::Mutex::new(size),
        }
    }
}
impl SessionBackend for PodBackend {
    fn write_input(&self, data: &[u8]) -> std::io::Result<()> {
        crate::agent_stream::global().send(
            self.id,
            vogt_session_agent::Frame::Input {
                data: data.to_vec(),
            },
        )
    }
    fn resize(&self, cols: u16, rows: u16) -> Result<()> {
        let (cols, rows) = crate::pty::clamp_pty_size(cols, rows);
        *self.size.lock() = (cols, rows);
        self.link.set_pty_size((cols, rows));
        crate::agent_stream::global()
            .send(self.id, vogt_session_agent::Frame::Resize { cols, rows })
            .map_err(|e| ApiError::Pty(format!("resize: {e}")))?;
        Ok(())
    }
    fn signal_stop(&self) -> Result<()> {
        self.link.request_stop();
        match crate::agent_stream::global().send(
            self.id,
            vogt_session_agent::Frame::Signal {
                signal: "kill".into(),
            },
        ) {
            Ok(()) => Ok(()),
            // No agent is attached, so there is no child to wait for: the
            // session ends now, and an agent that dials in later is told to
            // kill itself.
            Err(e) if e.kind() == std::io::ErrorKind::NotConnected => {
                self.link.finish(137);
                Ok(())
            }
            Err(e) => Err(ApiError::Pty(format!("stop: {e}"))),
        }
    }
    fn current_size(&self) -> Result<(u16, u16)> {
        let (cols, rows) = *self.size.lock();
        Ok((rows, cols))
    }
    fn wait(&self) -> std::io::Result<portable_pty::ExitStatus> {
        Ok(portable_pty::ExitStatus::with_exit_code(
            u32::try_from(self.link.wait_exit()).unwrap_or(1),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project_source(repo: &str, reference: &str) -> SourceDescriptor {
        SourceDescriptor {
            location: SourceLocation::Git {
                url: format!("https://example.test/o/{repo}.git"),
                repo: repo.into(),
            },
            reference: reference.into(),
            landing: LandingMode::PushBranch,
        }
    }

    /// A provider with a deployment default and checkout env, standing in
    /// for whichever providers a deployment registers.
    struct StubProvider;

    impl crate::source_provider::SourceProvider for StubProvider {
        fn kind(&self) -> vogt_engine_contract::source::SourceKind {
            vogt_engine_contract::source::SourceKind::Git
        }
        fn validate(
            &self,
            source: &SourceDescriptor,
        ) -> std::result::Result<(), crate::source_provider::SourceError> {
            if source.location.repo().is_empty() || source.location.repo().starts_with('-') {
                return Err(crate::source_provider::SourceError::InvalidSource(
                    "bad repo".into(),
                ));
            }
            Ok(())
        }
        fn default_source(&self) -> Option<SourceDescriptor> {
            Some(project_source("vogt", "rust-2"))
        }
        fn pod_env(&self, source: &SourceDescriptor) -> Vec<(String, String)> {
            vec![("STUB_SOURCE_REPO".into(), source.location.repo().into())]
        }
        fn checkout(
            &self,
            _: &SourceDescriptor,
            _: &std::path::Path,
            _: Option<&crate::source_provider::CredentialHandle>,
        ) -> std::result::Result<(), crate::source_provider::SourceError> {
            unimplemented!()
        }
        fn mint_credential<'a>(
            &'a self,
            _: &'a SourceDescriptor,
            _: &'a crate::source_provider::CredentialRequest,
        ) -> crate::source_provider::SourceFuture<'a, crate::source_provider::CredentialHandle>
        {
            unimplemented!()
        }
        fn revoke_credential<'a>(
            &'a self,
            _: &'a crate::source_provider::CredentialHandle,
        ) -> crate::source_provider::SourceFuture<'a, ()> {
            unimplemented!()
        }
        fn status(
            &self,
            _: &std::path::Path,
        ) -> std::result::Result<
            vogt_engine_contract::source::SourceStatus,
            crate::source_provider::SourceError,
        > {
            unimplemented!()
        }
        fn diff(
            &self,
            _: &std::path::Path,
        ) -> std::result::Result<String, crate::source_provider::SourceError> {
            unimplemented!()
        }
        fn log(
            &self,
            _: &std::path::Path,
            _: usize,
        ) -> std::result::Result<
            Vec<vogt_engine_contract::source::SourceLogEntry>,
            crate::source_provider::SourceError,
        > {
            unimplemented!()
        }
        fn save_unlanded(
            &self,
            _: &std::path::Path,
            _: &str,
        ) -> std::result::Result<
            vogt_engine_contract::source::SavedWork,
            crate::source_provider::SourceError,
        > {
            unimplemented!()
        }
        fn land(
            &self,
            _: &SourceDescriptor,
            _: &std::path::Path,
            _: &crate::source_provider::LandRequest,
        ) -> std::result::Result<
            vogt_engine_contract::source::LandOutcome,
            crate::source_provider::SourceError,
        > {
            unimplemented!()
        }
        fn report_landed(
            &self,
            _: &SourceDescriptor,
            _: &str,
        ) -> std::result::Result<
            Vec<vogt_engine_contract::source::SourceLogEntry>,
            crate::source_provider::SourceError,
        > {
            unimplemented!()
        }
    }

    fn default_source(_cfg: &PodConfig) -> SourceDescriptor {
        session_source(None, &registry()).unwrap()
    }

    fn source_env(source: &SourceDescriptor) -> Vec<(String, String)> {
        use crate::source_provider::SourceProvider;
        StubProvider.pod_env(source)
    }

    fn registry() -> crate::source_provider::SourceRegistry {
        let mut r = crate::source_provider::SourceRegistry::default();
        r.register(Arc::new(StubProvider));
        r
    }

    fn env_value(pod: &Pod, name: &str) -> Option<String> {
        pod.spec.as_ref()?.containers[0]
            .env
            .as_ref()?
            .iter()
            .find(|v| v.name == name)?
            .value
            .clone()
    }

    #[test]
    fn session_source_defaults_to_the_deployment_default() {
        let s = session_source(None, &registry()).unwrap();
        assert_eq!(s.location.repo(), "vogt");
        assert_eq!(s.reference, "rust-2");
    }

    #[test]
    fn session_source_uses_the_project_source() {
        let s =
            session_source(Some(&project_source("farmeggs", "backlog-1")), &registry()).unwrap();
        assert_eq!(s.location.repo(), "farmeggs");
        assert_eq!(s.reference, "backlog-1");
    }

    #[test]
    fn session_source_serves_a_git_project_through_the_default_registry() {
        let r = crate::source_provider::SourceRegistry::with_defaults();
        let s = session_source(Some(&project_source("r", "main")), &r).unwrap();
        assert_eq!(s.kind(), vogt_engine_contract::source::SourceKind::Git);
    }

    #[test]
    fn session_source_refuses_what_the_provider_refuses() {
        for bad in [project_source("", "l"), project_source("-r", "l")] {
            assert!(session_source(Some(&bad), &registry()).is_err());
        }
    }

    #[test]
    fn session_source_refuses_a_provider_the_engine_lacks() {
        let r = crate::source_provider::SourceRegistry::default();
        assert!(session_source(Some(&project_source("r", "main")), &r).is_err());
        assert!(session_source(None, &r).is_err());
    }

    #[test]
    fn two_projects_render_their_own_repo_line_and_label() {
        let cfg = PodConfig::default();
        let template = SessionTemplate {
            name: "t".into(),
            description: "t".into(),
            command: None,
            cwd: None,
            env: vec![],
            default_name: None,
            match_repo_names: vec![],
            match_path_prefixes: vec![],
            tags: vec![],
            backend: "pod".into(),
            host_capable: false,
            pod_capable: false,
            account: None,
        };
        for (repo, line) in [("vogt", "rust-2"), ("farmeggs", "backlog-1")] {
            let src = session_source(Some(&project_source(repo, line)), &registry()).unwrap();
            let pod = pod_template(
                &cfg,
                &template,
                Uuid::nil(),
                &src,
                &source_env(&src),
                "session",
                None,
                None,
                None,
                None,
                vogt_session_agent::CODEX_APPROVAL_DEFAULT,
                &[],
                None,
            );
            let carried: SourceDescriptor =
                serde_json::from_str(&env_value(&pod, "VOGT_SOURCE_JSON").unwrap()).unwrap();
            assert_eq!(carried, src);
            assert_eq!(env_value(&pod, "STUB_SOURCE_REPO").as_deref(), Some(repo));
            assert_eq!(
                pod.metadata.labels.as_ref().unwrap().get("vogt.project"),
                Some(&repo.to_string())
            );
        }
    }

    fn env_names(env: &[EnvVar]) -> Vec<&str> {
        env.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn a_tier_pod_carries_the_passthrough_mode_and_no_literal_identity_secret() {
        let literals = vec![(
            "INFISICAL_API_URL".to_string(),
            "https://i.example".to_string(),
        )];
        let env = tier_pod_env(
            true,
            &literals,
            &[TIER_SECRET_CLIENT_ID_KEY, TIER_SECRET_CLIENT_SECRET_KEY],
            "pod-x-tier",
        );
        // The in-pod agent-auth.sh needs the mode, or it goes brokered and
        // strips the tier identity.
        let mode = env
            .iter()
            .find(|e| e.name == "ENGINE_AGENT_AUTH_IDENTITY_PASSTHROUGH")
            .expect("mode carried");
        assert_eq!(mode.value.as_deref(), Some("tier"));
        for name in ["INFISICAL_CLIENT_ID", "INFISICAL_CLIENT_SECRET"] {
            let var = env.iter().find(|e| e.name == name).expect(name);
            assert!(var.value.is_none(), "{name} must not be a literal value");
            let key = var
                .value_from
                .as_ref()
                .and_then(|f| f.secret_key_ref.as_ref())
                .expect("a secretKeyRef");
            assert_eq!(key.name, "pod-x-tier");
        }
        assert_eq!(
            env.iter()
                .find(|e| e.name == "INFISICAL_API_URL")
                .and_then(|e| e.value.as_deref()),
            Some("https://i.example")
        );
    }

    #[test]
    fn a_pod_outside_tier_passthrough_carries_no_tier_identity_env() {
        // Non-tier pods never reach tier_pod_env's output (pod_template only
        // calls it for a tier spawn); a tier pod on a lane without tier
        // passthrough carries no mode and no identity either.
        assert!(tier_pod_env(
            false,
            &[("INFISICAL_API_URL".into(), "x".into())],
            &[TIER_SECRET_CLIENT_ID_KEY, TIER_SECRET_CLIENT_SECRET_KEY],
            "n",
        )
        .is_empty());
    }

    #[test]
    fn pod_template_sets_no_identity_env_on_an_ordinary_pod() {
        let cfg = PodConfig::default();
        let template = SessionTemplate {
            name: "t".into(),
            description: "t".into(),
            command: None,
            cwd: None,
            env: vec![],
            default_name: None,
            match_repo_names: vec![],
            match_path_prefixes: vec![],
            tags: vec![],
            backend: "pod".into(),
            host_capable: false,
            pod_capable: false,
            account: None,
        };
        let src = session_source(Some(&project_source("vogt", "rust-2")), &registry()).unwrap();
        let pod = pod_template(
            &cfg,
            &template,
            Uuid::nil(),
            &src,
            &source_env(&src),
            "session",
            None,
            None,
            None,
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
            &[],
            None,
        );
        let env: Vec<EnvVar> = pod
            .spec
            .unwrap()
            .containers
            .into_iter()
            .flat_map(|c| c.env.unwrap_or_default())
            .collect();
        let names = env_names(&env);
        for reserved in [
            "ENGINE_AGENT_AUTH_IDENTITY_PASSTHROUGH",
            "INFISICAL_CLIENT_ID",
            "INFISICAL_CLIENT_SECRET",
        ] {
            assert!(!names.contains(&reserved), "{reserved}");
        }
    }

    #[test]
    fn the_tier_identity_secret_is_owned_by_the_pod_and_found_from_its_env() {
        let cfg = PodConfig::default();
        let mut owner = Pod::default();
        owner.metadata.name = Some("vogt-session-x".into());
        owner.metadata.uid = Some("uid-1".into());
        let secret = tier_identity_secret(
            &cfg,
            Uuid::nil(),
            "vogt-session-x-tier",
            &[(TIER_SECRET_CLIENT_SECRET_KEY, "s3".into())],
            &owner,
        );
        let refs = secret.metadata.owner_references.as_ref().unwrap();
        assert_eq!(refs[0].uid, "uid-1");
        assert_eq!(refs[0].kind, "Pod");
        assert!(secret.data.as_ref().unwrap().contains_key("client-secret"));

        let pod = Pod {
            spec: Some(PodSpec {
                containers: vec![Container {
                    env: Some(tier_pod_env(
                        true,
                        &[],
                        &[TIER_SECRET_CLIENT_SECRET_KEY],
                        "vogt-session-x-tier",
                    )),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            tier_secret_name_in(&pod).as_deref(),
            Some("vogt-session-x-tier")
        );
        assert_eq!(tier_secret_name_in(&Pod::default()), None);

        // A config with only the client id still needs its Secret created, or
        // the pod sits in CreateContainerConfigError.
        let id_only = Pod {
            spec: Some(PodSpec {
                containers: vec![Container {
                    env: Some(tier_pod_env(
                        true,
                        &[],
                        &[TIER_SECRET_CLIENT_ID_KEY],
                        "vogt-session-x-tier",
                    )),
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            tier_secret_name_in(&id_only).as_deref(),
            Some("vogt-session-x-tier")
        );
    }

    /// WI-4832: a Claude pod under an account with a token gets it as a
    /// `secretKeyRef` into a per-session Secret, never a literal value.
    #[test]
    fn a_claude_pod_carries_its_account_token_as_a_secret_ref_only() {
        let cfg = PodConfig::default();
        let templates = SessionTemplate::default_templates();
        let template = templates
            .iter()
            .find(|t| t.name == "Claude Code (protected)")
            .unwrap();
        // A name no other test or deployment uses, so setting the variable
        // cannot leak into another test.
        let account = "wi4832pod";
        let var = crate::claude_oauth_token::engine_env_name(account);
        let build = |account: Option<&str>, command: &[String]| {
            pod_template(
                &cfg,
                template,
                Uuid::nil(),
                &default_source(&cfg),
                &[],
                "session",
                account,
                None,
                None,
                None,
                vogt_session_agent::CODEX_APPROVAL_DEFAULT,
                command,
                None,
            )
        };
        let command = template.command.clone().unwrap_or_default();
        let token_env = |pod: &Pod| {
            pod.spec.as_ref().unwrap().containers[0]
                .env
                .iter()
                .flatten()
                .find(|e| e.name == "CLAUDE_CODE_OAUTH_TOKEN")
                .cloned()
        };

        // No token configured: unchanged, no new env.
        std::env::remove_var(&var);
        assert!(token_env(&build(Some(account), &command)).is_none());

        std::env::set_var(&var, "sk-ant-oat-pod-secret-value");
        let pod = build(Some(account), &command);
        let env = token_env(&pod).expect("token env");
        assert_eq!(env.value, None, "no literal value in the pod spec");
        let key = env.value_from.unwrap().secret_key_ref.unwrap();
        assert_eq!(key.key, "token");
        assert!(
            key.name.ends_with("-bootstrap-claude-oauth"),
            "{}",
            key.name
        );
        assert_eq!(
            claude_oauth_secret_name_in(&pod).as_deref(),
            Some(key.name.as_str())
        );
        assert!(
            !serde_json::to_string(&pod)
                .unwrap()
                .contains("pod-secret-value"),
            "the token value must not appear anywhere in the pod spec"
        );
        // Another account, no account, a non-Claude command: nothing.
        assert!(token_env(&build(Some("other"), &command)).is_none());
        assert!(token_env(&build(None, &command)).is_none());
        assert!(token_env(&build(Some(account), &["codex".to_string()])).is_none());
        std::env::remove_var(&var);
    }

    /// WI-4832: the per-session Secret holds the value, is owned by the pod
    /// and immutable.
    #[test]
    fn the_claude_oauth_secret_holds_the_token_and_is_owned_by_the_pod() {
        let cfg = PodConfig::default();
        let owner = Pod {
            metadata: ObjectMeta {
                name: Some("p".into()),
                uid: Some("u".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        let secret = claude_oauth_secret(&cfg, Uuid::nil(), "p-claude-oauth", "tok", &owner);
        assert_eq!(secret.immutable, Some(true));
        assert_eq!(secret.data.as_ref().unwrap()["token"].0, b"tok");
        assert_eq!(
            secret.metadata.owner_references.as_ref().unwrap()[0].uid,
            "u"
        );
        assert_eq!(
            secret.metadata.labels.as_ref().unwrap()["vogt.kind"],
            "claude-oauth"
        );
    }

    #[test]
    fn a_tiered_pod_gets_the_tier_label_and_marker_env_only_when_tiered() {
        let cfg = PodConfig::default();
        let template = SessionTemplate {
            name: "t".into(),
            description: "t".into(),
            command: None,
            cwd: None,
            env: vec![],
            default_name: None,
            match_repo_names: vec![],
            match_path_prefixes: vec![],
            tags: vec![],
            backend: "pod".into(),
            host_capable: false,
            pod_capable: false,
            account: None,
        };
        let src = session_source(Some(&project_source("vogt", "rust-2")), &registry()).unwrap();
        let tiered = pod_template(
            &cfg,
            &template,
            Uuid::nil(),
            &src,
            &source_env(&src),
            "session",
            None,
            None,
            None,
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
            &[],
            Some("estate_admin"),
        );
        let labels = tiered.metadata.labels.as_ref().unwrap();
        assert_eq!(
            labels.get(TIER_LABEL).map(String::as_str),
            Some(ESTATE_ADMIN_LABEL_VALUE)
        );
        assert_eq!(
            env_value(&tiered, crate::pty::AGENT_AUTH_TIER_ENV).as_deref(),
            Some("estate_admin")
        );

        let ordinary = pod_template(
            &cfg,
            &template,
            Uuid::nil(),
            &src,
            &source_env(&src),
            "session",
            None,
            None,
            None,
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
            &[],
            None,
        );
        assert!(ordinary
            .metadata
            .labels
            .as_ref()
            .unwrap()
            .get(TIER_LABEL)
            .is_none());
        assert!(env_value(&ordinary, crate::pty::AGENT_AUTH_TIER_ENV).is_none());
    }

    #[test]
    fn agent_hello_and_resume_are_bound_to_session() {
        let id = Uuid::nil();
        let hello = vogt_session_agent::Frame::Hello {
            session_id: id.to_string(),
            files: false,
            graft_token: false,
        };
        assert!(validate_agent_hello(&hello, id).is_ok());
        assert!(validate_agent_hello(&hello, Uuid::new_v4()).is_err());
        assert_eq!(validate_resume_cursor(3, 5).unwrap(), 3);
        assert!(validate_resume_cursor(6, 5).is_err());
    }

    #[test]
    fn pod_phases_and_labels_are_safe() {
        let mut pod = Pod::default();
        assert_eq!(pod_phase(&pod), "pending");
        pod.metadata.labels = Some(BTreeMap::from([(
            "vogt.session".into(),
            Uuid::nil().to_string(),
        )]));
        assert_eq!(session_id_from_pod(&pod), Some(Uuid::nil()));
        pod.status = Some(k8s_openapi::api::core::v1::PodStatus {
            phase: Some("Failed".into()),
            ..Default::default()
        });
        assert_eq!(pod_phase(&pod), "errored");
        pod.status.as_mut().unwrap().message = Some("OOMKilled".into());
        assert_eq!(pod_reason(&pod).as_deref(), Some("OOMKilled"));
    }

    #[test]
    fn only_an_agy_template_gets_the_userns_seccomp_profile_on_its_agent_container() {
        let cfg = PodConfig::default();
        let mut template = SessionTemplate {
            name: "agy".into(),
            description: "agy".into(),
            command: None,
            cwd: None,
            env: vec![],
            default_name: None,
            match_repo_names: vec![],
            match_path_prefixes: vec![],
            tags: vec!["agent".into(), "agy".into()],
            backend: "pod".into(),
            host_capable: false,
            pod_capable: true,
            account: None,
        };
        let build = |template: &SessionTemplate| {
            pod_template(
                &cfg,
                template,
                Uuid::nil(),
                &project_source("demo", "rust-2"),
                &[],
                "agent",
                None,
                None,
                None,
                None,
                vogt_session_agent::CODEX_APPROVAL_DEFAULT,
                &[
                    "vogt-agent-auth".into(),
                    "run".into(),
                    "--".into(),
                    "agy".into(),
                ],
                None,
            )
        };
        let pod = build(&template);
        let spec = pod.spec.as_ref().unwrap();
        // The pod level, and so every other container, keeps RuntimeDefault.
        assert_eq!(
            spec.security_context
                .as_ref()
                .unwrap()
                .seccomp_profile
                .as_ref()
                .unwrap()
                .type_,
            "RuntimeDefault"
        );
        let agent = spec.containers[0].security_context.as_ref().unwrap();
        let profile = agent.seccomp_profile.as_ref().unwrap();
        assert_eq!(profile.type_, "Localhost");
        assert_eq!(
            profile.localhost_profile.as_deref(),
            Some(AGY_SECCOMP_PROFILE)
        );
        // Nothing else in the agent's security context moves.
        assert_eq!(agent.allow_privilege_escalation, Some(false));
        assert_eq!(agent.read_only_root_filesystem, Some(true));
        assert_eq!(
            agent.capabilities.as_ref().unwrap().drop.as_deref(),
            Some(&["ALL".to_string()][..])
        );
        assert_eq!(agent.capabilities.as_ref().unwrap().add, None);
        assert_eq!(agent.privileged, None);
        let apparmor = agent.app_armor_profile.as_ref().unwrap();
        assert_eq!(apparmor.type_, "Localhost");
        assert_eq!(
            apparmor.localhost_profile.as_deref(),
            Some(AGY_APPARMOR_PROFILE)
        );
        // The pod level carries no AppArmor profile.
        assert_eq!(
            spec.security_context.as_ref().unwrap().app_armor_profile,
            None
        );
        for c in spec
            .containers
            .iter()
            .skip(1)
            .chain(spec.init_containers.iter().flatten())
        {
            assert!(
                c.security_context
                    .as_ref()
                    .and_then(|s| s.seccomp_profile.as_ref())
                    .is_none(),
                "{} must not get the agy profile",
                c.name
            );
        }
        for c in spec
            .containers
            .iter()
            .skip(1)
            .chain(spec.init_containers.iter().flatten())
        {
            assert!(
                c.security_context
                    .as_ref()
                    .and_then(|s| s.app_armor_profile.as_ref())
                    .is_none(),
                "{} must not get the agy AppArmor profile",
                c.name
            );
        }

        template.tags = vec!["agent".into(), "claude".into()];
        let other = build(&template);
        let other = other.spec.as_ref().unwrap().containers[0]
            .security_context
            .as_ref()
            .unwrap();
        assert!(other.seccomp_profile.is_none());
        assert!(other.app_armor_profile.is_none());
    }

    #[test]
    fn pod_spec_has_session_identity_and_bootstrap_file_and_security_defaults() {
        let cfg = PodConfig {
            engine_endpoint: "http://192.168.1.75:18197".into(),
            ..Default::default()
        };
        let template = SessionTemplate {
            name: "pod".into(),
            description: "pod".into(),
            command: None,
            cwd: None,
            env: vec![],
            default_name: None,
            match_repo_names: vec![],
            match_path_prefixes: vec![],
            tags: vec![],
            backend: "pod".into(),
            host_capable: false,
            pod_capable: false,
            account: None,
        };
        let id = Uuid::nil();
        let pod = pod_template(
            &cfg,
            &template,
            id,
            &project_source("demo", "rust-2"),
            &[],
            "agent",
            Some("acct"),
            None,
            None,
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
            &["bash".into()],
            None,
        );
        let labels = pod.metadata.labels.clone().unwrap();
        assert_eq!(labels.get("vogt.session"), Some(&id.to_string()));
        assert_eq!(labels.get("vogt.account"), Some(&"acct".into()));
        let spec = pod.spec.as_ref().unwrap();
        assert_eq!(spec.service_account_name.as_deref(), Some("vogt-session"));
        assert_eq!(spec.automount_service_account_token, Some(false));
        assert_eq!(
            spec.security_context.as_ref().unwrap().run_as_non_root,
            Some(true)
        );
        assert_eq!(
            spec.security_context.as_ref().unwrap().run_as_user,
            Some(1000)
        );
        assert_eq!(
            spec.security_context.as_ref().unwrap().run_as_group,
            Some(1000)
        );
        assert_eq!(spec.security_context.as_ref().unwrap().fs_group, Some(1000));
        assert_eq!(
            spec.security_context
                .as_ref()
                .unwrap()
                .seccomp_profile
                .as_ref()
                .unwrap()
                .type_,
            "RuntimeDefault"
        );
        let container = &pod.spec.as_ref().unwrap().containers[0];
        assert!(container.command.is_none());
        let argv = container
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == "VOGT_SESSION_COMMAND")
            .unwrap();
        assert_eq!(argv.value.as_deref(), Some(r#"["bash"]"#));
        // No credential in the spec: only the path of the mounted file.
        let token_file = container
            .env
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == "VOGT_BOOTSTRAP_TOKEN_FILE")
            .unwrap();
        assert_eq!(
            token_file.value.as_deref(),
            Some("/run/vogt-bootstrap/token")
        );
        let security = container.security_context.as_ref().unwrap();
        assert_eq!(security.allow_privilege_escalation, Some(false));
        // Not an agy template: the pod-level RuntimeDefault applies.
        assert_eq!(security.seccomp_profile, None);
        assert_eq!(security.app_armor_profile, None);
        assert_eq!(
            security
                .capabilities
                .as_ref()
                .unwrap()
                .drop
                .as_ref()
                .unwrap(),
            &["ALL"]
        );
        let env = container.env.as_ref().unwrap();
        for name in [
            "VOGT_ENGINE_URL",
            "VOGT_SESSION_ID",
            "VOGT_BOOTSTRAP_TOKEN_FILE",
            "VOGT_SOURCE_JSON",
            "VOGT_CLI",
        ] {
            assert!(
                env.iter().any(|variable| variable.name == name),
                "missing {name}"
            );
        }
        assert!(
            !env.iter().any(
                |v| v.name.contains("BOOTSTRAP_TOKEN") && v.name != "VOGT_BOOTSTRAP_TOKEN_FILE"
            ),
            "a bootstrap credential is in the pod env"
        );
        assert!(env.iter().all(|v| v.value_from.is_none()));
        let resources = container.resources.as_ref().unwrap();
        assert_eq!(
            resources.requests.as_ref().unwrap()["ephemeral-storage"].0,
            "10Gi"
        );
        assert_eq!(
            resources.limits.as_ref().unwrap()["ephemeral-storage"].0,
            "40Gi"
        );
        assert_eq!(spec.node_name.as_deref(), Some("winrarhost1"));
        let mounts = container.volume_mounts.as_ref().unwrap();
        // /cache is a private emptyDir; the shared claim is read-only beside it.
        assert_eq!(mounts[0].name, "session-cache");
        assert_eq!(mounts[0].mount_path, "/cache");
        assert!(mounts[0].sub_path.is_none());
        assert_ne!(mounts[0].read_only, Some(true));
        assert_eq!(mounts[1].name, "session-cache-seed");
        assert_eq!(mounts[1].mount_path, "/cache-ro");
        assert_eq!(mounts[1].read_only, Some(true));
        assert_eq!(mounts[2].mount_path, "/etc/kache");
        let volumes = spec.volumes.as_ref().unwrap();
        assert!(volumes[0].empty_dir.is_some());
        assert!(volumes[0].persistent_volume_claim.is_none());
        let seed = volumes[1].persistent_volume_claim.as_ref().unwrap();
        assert_eq!(seed.claim_name, "session-cache-winrarhost1");
        assert_eq!(seed.read_only, Some(true));
        assert_eq!(volumes[2].config_map.as_ref().unwrap().name, "kache-config");
        // The bootstrap Secret is mounted read-only, mode 0400, and required.
        let mount = mounts.last().unwrap();
        assert_eq!(mount.name, "bootstrap");
        assert_eq!(mount.mount_path, "/run/vogt-bootstrap");
        assert_eq!(mount.read_only, Some(true));
        let secret = volumes.last().unwrap().secret.as_ref().unwrap();
        let name = secret.secret_name.as_deref().unwrap();
        assert!(
            name.starts_with(&format!("{}-", pod_name(id))) && name.ends_with("-bootstrap"),
            "{name}"
        );
        assert_eq!(secret.default_mode, Some(0o400));
        assert_eq!(secret.optional, Some(false));
        // The root filesystem is read-only (F5b); every writable path the
        // entrypoint and the agents use is a per-pod emptyDir.
        assert_eq!(security.read_only_root_filesystem, Some(true));
        assert_eq!(spec.active_deadline_seconds, None);
        assert_eq!(pod_deadline(&pod), Some(Duration::from_secs(12 * 60 * 60)));
        for (name, path) in [
            ("session-home", "/home/vogt"),
            ("session-tmp", "/tmp"),
            ("session-work", "/work"),
            ("session-run", "/run/vogt"),
        ] {
            let mount = mounts.iter().find(|mount| mount.name == name).unwrap();
            assert_eq!(mount.mount_path, path);
            assert_ne!(mount.read_only, Some(true), "{name} must be writable");
            let volume = volumes.iter().find(|volume| volume.name == name).unwrap();
            assert!(volume.empty_dir.is_some(), "{name} must be an emptyDir");
        }
    }

    #[test]
    fn project_label_is_kubernetes_safe_and_url_is_an_annotation() {
        let raw = "https://github.com/TheDancingDeveloper-org/vogt";
        let safe = sanitize_project_label(raw);
        assert!(safe.len() <= 63);
        assert!(safe
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')));
        assert!(safe.chars().next().unwrap().is_ascii_alphanumeric());
        assert!(safe.chars().last().unwrap().is_ascii_alphanumeric());

        let pod = pod_template(
            &PodConfig::default(),
            &SessionTemplate {
                name: "pod".into(),
                description: "pod".into(),
                command: None,
                cwd: None,
                env: vec![],
                default_name: None,
                match_repo_names: vec![],
                match_path_prefixes: vec![],
                tags: vec![],
                backend: "pod".into(),
                host_capable: false,
                pod_capable: false,
                account: None,
            },
            Uuid::nil(),
            &SourceDescriptor {
                location: SourceLocation::Git {
                    url: raw.into(),
                    repo: raw.into(),
                },
                reference: "main".into(),
                landing: LandingMode::PushBranch,
            },
            &[],
            "session",
            None,
            None,
            None,
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
            &[],
            None,
        );
        let metadata = pod.metadata;
        let labels = metadata.labels.unwrap();
        assert_eq!(labels["vogt.project"], safe);
        assert!(labels.values().all(|value| {
            value.len() <= 63
                && value
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                && value
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
                && value
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_ascii_alphanumeric())
        }));
        assert_eq!(metadata.annotations.unwrap()["vogt.project-url"], raw);
    }

    #[test]
    fn project_label_sanitizing_handles_long_and_odd_inputs() {
        assert_eq!(sanitize_project_label("---...___"), "project");
        let safe = sanitize_project_label(&"a".repeat(100));
        assert_eq!(safe.len(), 63);
        assert_eq!(safe, "a".repeat(63));
        assert_eq!(sanitize_project_label("org/repo.git"), "org-repo.git");
    }

    #[test]
    fn pod_env_carries_the_providers_source_env() {
        let cfg = PodConfig::default();
        let src = default_source(&cfg);
        let env = pod_env(
            &cfg,
            &src,
            &source_env(&src),
            Uuid::nil(),
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
        );
        let stub = env.iter().find(|v| v.name == "STUB_SOURCE_REPO");
        assert_eq!(stub.and_then(|v| v.value.as_deref()), Some("vogt"));
        assert!(pod_env(
            &cfg,
            &src,
            &[],
            Uuid::nil(),
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
        )
        .iter()
        .all(|v| v.name != "STUB_SOURCE_REPO"));
    }

    #[test]
    fn pod_env_includes_optional_ca_contract() {
        let cfg = PodConfig {
            extra_ca_file: Some("/etc/ssl/custom.pem".into()),
            ..Default::default()
        };
        let env = pod_env(
            &cfg,
            &default_source(&cfg),
            &[],
            Uuid::nil(),
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
        );
        assert_eq!(
            env.iter()
                .find(|v| v.name == "VOGT_EXTRA_CA_FILE")
                .unwrap()
                .value
                .as_deref(),
            Some("/etc/ssl/custom.pem")
        );
    }

    #[test]
    fn pod_env_includes_configured_mcp_url() {
        let cfg = PodConfig {
            mcp_url: Some("http://vogt-engine.vogt.svc:8910/mcp".into()),
            ..Default::default()
        };
        let env = pod_env(
            &cfg,
            &default_source(&cfg),
            &[],
            Uuid::nil(),
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
        );
        assert_eq!(
            env.iter()
                .find(|variable| variable.name == "VOGT_MCP_URL")
                .and_then(|variable| variable.value.as_deref()),
            Some("http://vogt-engine.vogt.svc:8910/mcp")
        );
    }

    fn cache_env(pod: &Pod) -> BTreeMap<String, String> {
        pod.spec.as_ref().unwrap().containers[0]
            .env
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(|v| Some((v.name.clone(), v.value.clone()?)))
            .collect()
    }

    #[test]
    fn tool_caches_are_pinned_inside_the_private_cache() {
        let pod = pod_template_for(&PodConfig::default());
        let env = cache_env(&pod);
        for name in [
            "CARGO_HOME",
            "XDG_CACHE_HOME",
            "NPM_CONFIG_CACHE",
            "npm_config_cache",
            "npm_config_store_dir",
            "PNPM_HOME",
            "PIP_CACHE_DIR",
            "UV_CACHE_DIR",
            "GOPATH",
            "GOMODCACHE",
            "GOTMPDIR",
            "GOCACHE",
            "GOLANGCI_LINT_CACHE",
        ] {
            let value = env.get(name).unwrap_or_else(|| panic!("{name} not pinned"));
            assert!(
                value.starts_with("/cache/"),
                "{name}={value} is outside the private cache"
            );
            assert!(
                !value.starts_with(SHARED_CACHE_DIR),
                "{name}={value} is on the shared claim"
            );
        }
        // The container env is what wins over the cache ConfigMap's envFrom.
        assert!(pod.spec.unwrap().containers[0]
            .env_from
            .as_ref()
            .unwrap()
            .iter()
            .any(
                |e| e.config_map_ref.as_ref().map(|c| c.name.as_str()) == Some("session-cache-env")
            ));
    }

    #[test]
    fn kache_cache_env_is_secret_backed_and_configured_read_only() {
        let pod = pod_template_for(&PodConfig::default());
        let spec = pod.spec.as_ref().unwrap();
        let container = &spec.containers[0];
        let env_from = container.env_from.as_ref().unwrap();
        assert!(env_from.iter().any(|source| {
            source
                .config_map_ref
                .as_ref()
                .is_some_and(|reference| reference.name == "session-cache-env")
        }));
        assert!(env_from.iter().any(|source| {
            source
                .secret_ref
                .as_ref()
                .is_some_and(|reference| reference.name == "kache-s3")
        }));
        assert!(spec.volumes.as_ref().unwrap().iter().any(|volume| {
            volume
                .config_map
                .as_ref()
                .is_some_and(|config| config.name == "kache-config")
        }));
        let kache_mount = container
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|mount| mount.name == "kache-config")
            .unwrap();
        assert_eq!(kache_mount.mount_path, "/etc/kache");
        assert_eq!(kache_mount.read_only, Some(true));
    }

    #[test]
    fn two_sessions_share_no_writable_volume() {
        let cfg = PodConfig::default();
        let a = pod_for(&cfg, Uuid::from_u128(1));
        let b = pod_for(&cfg, Uuid::from_u128(2));
        assert!(shared_writable_volumes(&a).is_empty());
        assert!(shared_writable_volumes(&b).is_empty());
        // A writable mount is a per-pod emptyDir, an RW claim never.
        let writable = |pod: &Pod| -> Vec<(String, String)> {
            let spec = pod.spec.as_ref().unwrap();
            let volumes = spec.volumes.as_ref().unwrap();
            spec.containers[0]
                .volume_mounts
                .as_ref()
                .unwrap()
                .iter()
                .filter(|m| m.read_only != Some(true))
                .map(|m| {
                    let v = volumes.iter().find(|v| v.name == m.name).unwrap();
                    assert!(
                        v.empty_dir.is_some() || v.secret.is_some(),
                        "{} is writable and not private",
                        m.name
                    );
                    (m.mount_path.clone(), m.name.clone())
                })
                .collect()
        };
        let writable_a = writable(&a);
        assert!(writable_a.iter().any(|(path, _)| path == "/cache"));
        assert_eq!(writable_a, writable(&b));
        // Nothing the pods mount read-write is the same claim.
        let claims = |pod: &Pod| -> Vec<String> {
            pod.spec
                .as_ref()
                .unwrap()
                .volumes
                .as_ref()
                .unwrap()
                .iter()
                .filter_map(|v| v.persistent_volume_claim.as_ref())
                .filter(|c| c.read_only != Some(true))
                .map(|c| c.claim_name.clone())
                .collect()
        };
        assert!(claims(&a).is_empty() && claims(&b).is_empty());
    }

    #[test]
    fn a_shared_writable_volume_is_refused() {
        let mut pod = pod_template_for(&PodConfig::default());
        assert!(shared_writable_volumes(&pod).is_empty());
        // The old shape: the claim mounted read-write at /cache.
        {
            let spec = pod.spec.as_mut().unwrap();
            for v in spec.volumes.as_mut().unwrap() {
                if v.name == SHARED_CACHE_VOLUME {
                    v.persistent_volume_claim.as_mut().unwrap().read_only = Some(false);
                }
            }
        }
        assert_eq!(shared_writable_volumes(&pod), vec![SHARED_CACHE_VOLUME]);
        // Read-only on the volume but writable on the mount is also refused.
        let mut pod = pod_template_for(&PodConfig::default());
        for m in pod.spec.as_mut().unwrap().containers[0]
            .volume_mounts
            .as_mut()
            .unwrap()
        {
            if m.name == SHARED_CACHE_VOLUME {
                m.read_only = None;
            }
        }
        assert_eq!(shared_writable_volumes(&pod), vec![SHARED_CACHE_VOLUME]);
        // A host path is shared however it is mounted, unless the mount is read-only.
        let mut pod = pod_template_for(&PodConfig::default());
        let spec = pod.spec.as_mut().unwrap();
        spec.volumes.as_mut().unwrap().push(Volume {
            name: "host".into(),
            host_path: Some(k8s_openapi::api::core::v1::HostPathVolumeSource {
                path: "/var/cache".into(),
                type_: None,
            }),
            ..Default::default()
        });
        spec.containers[0]
            .volume_mounts
            .as_mut()
            .unwrap()
            .push(VolumeMount {
                name: "host".into(),
                mount_path: "/host".into(),
                ..Default::default()
            });
        assert_eq!(shared_writable_volumes(&pod), vec!["host"]);
    }

    /// A mocked kube API: serves one pod (list and delete) and records every
    /// request's method, URI and body. A delete whose `preconditions.uid` does
    /// not match the pod's uid is refused with 409, as the API server does.
    mod mock_kube {
        use super::*;
        use std::sync::Mutex;

        pub type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

        pub fn client(pods: Vec<Pod>) -> (Client, Seen, Arc<Mutex<Vec<Pod>>>) {
            let seen: Seen = Arc::default();
            let store = Arc::new(Mutex::new(pods));
            let (log, state) = (seen.clone(), store.clone());
            let service = tower::service_fn(move |req: hyper::Request<kube::client::Body>| {
                let (log, state) = (log.clone(), state.clone());
                async move {
                    let (parts, body) = req.into_parts();
                    let body =
                        String::from_utf8_lossy(&body.collect_bytes().await.unwrap()).into_owned();
                    let uri = parts.uri.to_string();
                    log.lock()
                        .unwrap()
                        .push((parts.method.to_string(), uri.clone(), body.clone()));
                    let json = |status: u16, value: serde_json::Value| {
                        Ok::<_, std::convert::Infallible>(
                            hyper::Response::builder()
                                .status(status)
                                .header("content-type", "application/json")
                                .body(kube::client::Body::from(value.to_string().into_bytes()))
                                .unwrap(),
                        )
                    };
                    if parts.method == hyper::Method::GET && parts.uri.path().contains("/pods/") {
                        let name = parts.uri.path().rsplit('/').next().unwrap();
                        let found = state
                            .lock()
                            .unwrap()
                            .iter()
                            .find(|p| p.metadata.name.as_deref() == Some(name))
                            .cloned();
                        return match found {
                            Some(pod) => json(200, serde_json::to_value(pod).unwrap()),
                            None => json(
                                404,
                                serde_json::json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"NotFound","code":404,"message":"not found"}),
                            ),
                        };
                    }
                    if parts.method == hyper::Method::GET {
                        let items = state.lock().unwrap().clone();
                        return json(
                            200,
                            serde_json::json!({
                                "apiVersion": "v1", "kind": "PodList",
                                "metadata": {}, "items": items,
                            }),
                        );
                    }
                    let want: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    let want = want["preconditions"]["uid"].as_str();
                    let mut pods = state.lock().unwrap();
                    let name = uri.rsplit('/').next().unwrap().split('?').next().unwrap();
                    let Some(at) = pods
                        .iter()
                        .position(|p| p.metadata.name.as_deref() == Some(name))
                    else {
                        return json(
                            404,
                            serde_json::json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"NotFound","code":404,"message":"not found"}),
                        );
                    };
                    if want.is_some() && want != pods[at].metadata.uid.as_deref() {
                        return json(
                            409,
                            serde_json::json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"Conflict","code":409,"message":"uid precondition failed"}),
                        );
                    }
                    let gone = pods.remove(at);
                    json(200, serde_json::to_value(gone).unwrap())
                }
            });
            (Client::new(service, "vogt-sessions"), seen, store)
        }
    }

    fn named(id: Uuid, engine: &str, uid: &str) -> Pod {
        let mut pod = Pod::default();
        pod.metadata.name = Some(pod_name(id));
        pod.metadata.uid = Some(uid.into());
        pod.metadata.labels = Some(BTreeMap::from([
            ("vogt.session".into(), id.to_string()),
            (ENGINE_LABEL.into(), engine.into()),
        ]));
        pod
    }

    /// WI-3169: an agent template's argv picks the pod's CLI, and the
    /// session agent builds the command line, so the posture is not lost.
    #[test]
    fn an_agent_template_command_names_the_pod_cli() {
        let cfg = PodConfig::default();
        let template = SessionTemplate {
            name: "Claude Code (protected)".into(),
            description: "claude".into(),
            command: None,
            cwd: None,
            env: vec![],
            default_name: None,
            match_repo_names: vec![],
            match_path_prefixes: vec![],
            tags: vec![],
            backend: "pod".into(),
            host_capable: false,
            pod_capable: false,
            account: None,
        };
        let env_of = |command: &[String]| {
            let pod = pod_template(
                &cfg,
                &template,
                Uuid::nil(),
                &default_source(&cfg),
                &[],
                "session",
                None,
                None,
                None,
                None,
                vogt_session_agent::CODEX_APPROVAL_DEFAULT,
                command,
                None,
            );
            pod.spec.unwrap().containers[0]
                .env
                .clone()
                .unwrap()
                .into_iter()
                .map(|e| (e.name, e.value.unwrap_or_default()))
                .collect::<BTreeMap<_, _>>()
        };
        let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();

        let env = env_of(&argv(&["vogt-agent-auth", "run", "--", "claude"]));
        assert_eq!(env["VOGT_CLI"], "claude");
        assert!(!env.contains_key("VOGT_SESSION_COMMAND"));

        let env = env_of(&argv(&["opencode"]));
        assert_eq!(env["VOGT_CLI"], "opencode");

        let env = env_of(&[]);
        assert_eq!(
            env["VOGT_CLI"], cfg.cli,
            "no command keeps the deployment CLI"
        );

        let env = env_of(&argv(&["bash", "-l"]));
        assert_eq!(env["VOGT_CLI"], cfg.cli);
        assert_eq!(env["VOGT_SESSION_COMMAND"], r#"["bash","-l"]"#);
    }

    /// The pod env a built-in template gets on a pod deployment, as a start
    /// with no command of its own and the given posture builds it.
    fn builtin_pod_env(name: &str, permission_mode: Option<&str>) -> BTreeMap<String, String> {
        let cfg = PodConfig::default();
        let templates = SessionTemplate::default_templates_on("pod");
        let template = templates.iter().find(|t| t.name == name).unwrap();
        let pod = pod_template(
            &cfg,
            template,
            Uuid::nil(),
            &default_source(&cfg),
            &[],
            "session",
            None,
            None,
            None,
            permission_mode,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
            template.command.as_deref().unwrap_or(&[]),
            None,
        );
        pod.spec.unwrap().containers[0]
            .env
            .clone()
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.value.unwrap_or_default()))
            .collect()
    }

    /// WI-4521: the built-in Shell template on a pod deployment opens a login
    /// shell in the pod. Before the fix its empty command left the session
    /// agent to boot the deployment's CLI (Codex on vogt-dev).
    #[test]
    fn a_shell_template_pod_runs_a_login_shell_not_the_agent() {
        let env = builtin_pod_env("Shell", None);
        assert_eq!(env["VOGT_SESSION_COMMAND"], r#"["bash","-l"]"#);
        assert!(!env.contains_key("VOGT_PERMISSION_MODE"), "{env:?}");
        // The built-in Pod template, tagged `pod`, still boots the CLI.
        let env = builtin_pod_env("Pod", None);
        assert!(!env.contains_key("VOGT_SESSION_COMMAND"), "{env:?}");
    }

    /// WI-4521: raw-command templates run their own argv in the pod.
    #[test]
    fn raw_command_templates_run_their_own_argv_in_the_pod() {
        for name in ["Node Dev", "Rust Build"] {
            let env = builtin_pod_env(name, None);
            assert_eq!(env["VOGT_SESSION_COMMAND"], r#"["bash"]"#, "{name}");
        }
    }

    /// WI-4521 guard: a pod carries the bypass posture only when the start
    /// asked for it; no other posture, and no template, turns into bypass.
    #[test]
    fn a_pod_carries_bypass_only_when_the_start_asked_for_it() {
        for template in SessionTemplate::default_templates_on("pod") {
            for mode in [None, Some("default"), Some("accept-edits")] {
                let env = builtin_pod_env(&template.name, mode);
                assert_ne!(
                    env.get("VOGT_PERMISSION_MODE").map(String::as_str),
                    Some("bypass"),
                    "{} {mode:?}",
                    template.name
                );
            }
        }
        let env = builtin_pod_env("Shell", Some("bypass"));
        assert_eq!(env["VOGT_PERMISSION_MODE"], "bypass");
    }

    /// WI-4130: the shipped Claude Code and opencode templates build a pod
    /// spec that names their CLI and carries no credential value: the account
    /// is a label, and the bootstrap token is a mounted file path. A pod
    /// without an account bundle still starts; it reports signed out rather
    /// than failing in the entrypoint.
    #[test]
    fn an_agy_agent_command_names_the_cli_instead_of_passing_argv() {
        let cfg = PodConfig::default();
        let template = SessionTemplate::default_templates()
            .into_iter()
            .find(|t| t.name == "OpenCode (protected)")
            .unwrap();
        let argv: Vec<String> = ["vogt-agent-auth", "run", "--", "agy"]
            .map(String::from)
            .to_vec();
        let pod = pod_template(
            &cfg,
            &template,
            Uuid::nil(),
            &default_source(&cfg),
            &[],
            "session",
            None,
            None,
            None,
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
            &argv,
            None,
        );
        let env = pod.spec.as_ref().unwrap().containers[0]
            .env
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|e| (e.name, e.value.unwrap_or_default()))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(env["VOGT_CLI"], "agy");
        assert!(!env.contains_key("VOGT_SESSION_COMMAND"), "{env:?}");
    }

    #[test]
    fn claude_and_opencode_templates_build_pod_specs_without_credentials() {
        let cfg = PodConfig::default();
        let templates = SessionTemplate::default_templates();
        for (name, cli, account) in [
            ("Claude Code (protected)", "claude", Some("acct2")),
            ("OpenCode (protected)", "opencode", None),
        ] {
            let template = templates.iter().find(|t| t.name == name).unwrap();
            assert!(template.supports_pod(), "{name} must be pod-capable");
            let pod = pod_template(
                &cfg,
                template,
                Uuid::nil(),
                &default_source(&cfg),
                &[],
                "session",
                account,
                None,
                None,
                None,
                vogt_session_agent::CODEX_APPROVAL_DEFAULT,
                template.command.as_deref().unwrap_or(&[]),
                None,
            );
            let container = &pod.spec.as_ref().unwrap().containers[0];
            let env = container
                .env
                .clone()
                .unwrap_or_default()
                .into_iter()
                .map(|e| (e.name, e.value.unwrap_or_default()))
                .collect::<BTreeMap<_, _>>();
            assert_eq!(env["VOGT_CLI"], cli, "{name}");
            assert!(
                !env.contains_key("VOGT_SESSION_COMMAND"),
                "{name}: the agent's argv is built in the pod"
            );
            assert_eq!(
                env["VOGT_BOOTSTRAP_TOKEN_FILE"], BOOTSTRAP_TOKEN_PATH,
                "{name}: only the credential's path is in the spec"
            );
            for secret_name in [
                "VOGT_HTTP_TOKEN",
                "VOGT_BOOTSTRAP_TOKEN",
                "CLAUDE_CONFIG_DIR",
                "ANTHROPIC_API_KEY",
                "OPENAI_API_KEY",
            ] {
                assert!(
                    !env.contains_key(secret_name),
                    "{name}: {secret_name} must not be in the pod spec"
                );
            }
            if let Some(account) = account {
                assert_eq!(
                    pod.metadata.labels.as_ref().unwrap().get("vogt.account"),
                    Some(&account.to_string())
                );
            }
            let bootstrap = pod
                .spec
                .as_ref()
                .unwrap()
                .volumes
                .as_ref()
                .unwrap()
                .iter()
                .find(|v| v.name == BOOTSTRAP_VOLUME)
                .unwrap();
            assert!(
                bootstrap.secret.is_some(),
                "{name}: the token is a Secret mount"
            );
        }
    }

    /// WI-3864, WI-3881: the pod's session agent builds the agent line itself,
    /// so the launch inputs the engine validated have to reach it in the env.
    /// The default posture is left out so the pod's own default applies.
    #[test]
    fn a_pod_carries_the_codex_posture_the_engine_validated() {
        let cfg = PodConfig::default();
        let template = SessionTemplate {
            name: "Codex (protected)".into(),
            description: "codex".into(),
            command: None,
            cwd: None,
            env: vec![],
            default_name: None,
            match_repo_names: vec![],
            match_path_prefixes: vec![],
            tags: vec![],
            backend: "pod".into(),
            host_capable: false,
            pod_capable: false,
            account: None,
        };
        let env_of =
            |model: Option<&str>, effort: Option<&str>, mode: Option<&str>, approval: &str| {
                let pod = pod_template(
                    &cfg,
                    &template,
                    Uuid::nil(),
                    &default_source(&cfg),
                    &[],
                    "session",
                    None,
                    model,
                    effort,
                    mode,
                    approval,
                    &[
                        "vogt-agent-auth".into(),
                        "run".into(),
                        "--".into(),
                        "codex".into(),
                    ],
                    None,
                );
                pod.spec.unwrap().containers[0]
                    .env
                    .clone()
                    .unwrap()
                    .into_iter()
                    .map(|e| (e.name, e.value.unwrap_or_default()))
                    .collect::<BTreeMap<_, _>>()
            };

        let env = env_of(None, None, None, "never");
        assert_eq!(env["VOGT_CODEX_APPROVAL_POLICY"], "never");
        assert!(!env.contains_key("VOGT_MODEL"));
        assert!(!env.contains_key("VOGT_EFFORT"));
        assert!(
            !env.contains_key("VOGT_PERMISSION_MODE"),
            "the default posture is the pod's own default"
        );

        let env = env_of(
            Some("claude-opus-4-6"),
            Some("high"),
            Some("accept-edits"),
            "on-request",
        );
        assert_eq!(env["VOGT_MODEL"], "claude-opus-4-6");
        assert_eq!(env["VOGT_EFFORT"], "high");
        assert_eq!(env["VOGT_PERMISSION_MODE"], "accept-edits");
        assert_eq!(env["VOGT_CODEX_APPROVAL_POLICY"], "on-request");

        let env = env_of(None, None, Some("default"), "never");
        assert!(!env.contains_key("VOGT_PERMISSION_MODE"));
    }

    #[test]
    fn pods_carry_the_engine_label_and_the_selector_names_it() {
        let cfg = PodConfig {
            engine_id: "vogt-dev".into(),
            ..Default::default()
        };
        let template = SessionTemplate {
            name: "pod".into(),
            description: "pod".into(),
            command: None,
            cwd: None,
            env: vec![],
            default_name: None,
            match_repo_names: vec![],
            match_path_prefixes: vec![],
            tags: vec![],
            backend: "pod".into(),
            host_capable: false,
            pod_capable: false,
            account: None,
        };
        let pod = pod_template(
            &cfg,
            &template,
            Uuid::nil(),
            &project_source("demo", "rust-2"),
            &[],
            "session",
            None,
            None,
            None,
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
            &[],
            None,
        );
        assert_eq!(
            pod.metadata.labels.as_ref().unwrap().get(ENGINE_LABEL),
            Some(&"vogt-dev".to_string())
        );
        assert!(pod_is_ours(&pod, &cfg));
        assert!(!pod_is_ours(&pod, &PodConfig::default()));
        assert_eq!(
            session_pod_selector(&cfg),
            "vogt.session,vogt.engine=vogt-dev"
        );
    }

    #[test]
    fn engine_ids_become_valid_label_values() {
        assert_eq!(sanitize_engine_id("vogt-prod"), "vogt-prod");
        assert_eq!(sanitize_engine_id("  prod/eu 1 "), "prod-eu-1");
        assert_eq!(sanitize_engine_id("---"), DEFAULT_ENGINE_ID);
        assert_eq!(sanitize_engine_id(""), DEFAULT_ENGINE_ID);
        assert_eq!(sanitize_engine_id(&"a".repeat(100)).len(), 63);
    }

    #[tokio::test]
    async fn the_list_request_carries_the_engine_selector() {
        let (client, seen, _) = mock_kube::client(vec![]);
        let cfg = PodConfig {
            engine_id: "vogt-dev".into(),
            ..Default::default()
        };
        let factory = PodBackendFactory::from_parts(Arc::new(cfg), client, None);
        factory.reconcile().await.unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "GET");
        assert!(
            seen[0]
                .1
                .contains("labelSelector=vogt.session%2Cvogt.engine%3Dvogt-dev"),
            "selector missing from {}",
            seen[0].1
        );
    }

    #[tokio::test]
    async fn a_stale_decision_cannot_delete_a_recreated_pod() {
        let id = Uuid::new_v4();
        // The sweep listed uid-old; the pod was then recreated under the same
        // name with a new uid.
        let (client, seen, store) =
            mock_kube::client(vec![named(id, DEFAULT_ENGINE_ID, "uid-new")]);
        let factory = PodBackendFactory::from_parts(Arc::new(PodConfig::default()), client, None);

        assert!(factory.delete(id, Some("uid-old".into())).await.is_err());
        assert_eq!(store.lock().unwrap().len(), 1, "the new pod survives");
        let sent = seen.lock().unwrap()[0].2.clone();
        assert!(sent.contains("\"uid\":\"uid-old\""), "body: {sent}");

        // With the uid of the pod that is there, the delete goes through.
        factory.delete(id, Some("uid-new".into())).await.unwrap();
        assert!(store.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_pod_delete_has_a_short_grace_and_a_missing_pod_is_not_an_error() {
        let id = Uuid::new_v4();
        let (client, seen, store) = mock_kube::client(vec![named(id, DEFAULT_ENGINE_ID, "uid-1")]);
        let factory = PodBackendFactory::from_parts(Arc::new(PodConfig::default()), client, None);
        factory.delete(id, Some("uid-1".into())).await.unwrap();
        assert!(store.lock().unwrap().is_empty());
        let sent = seen.lock().unwrap()[0].2.clone();
        assert!(
            sent.contains(&format!(
                "\"gracePeriodSeconds\":{POD_DELETE_GRACE_SECONDS}"
            )),
            "a delete without a grace period leaves the pod Terminating for 30 s: {sent}"
        );
        // Deleting what is already gone succeeds.
        factory.delete(id, Some("uid-1".into())).await.unwrap();
    }

    #[tokio::test]
    async fn a_pod_is_gone_when_absent_or_replaced_by_another_uid() {
        let id = Uuid::new_v4();
        let (client, _, store) = mock_kube::client(vec![named(id, DEFAULT_ENGINE_ID, "uid-new")]);
        let factory = PodBackendFactory::from_parts(Arc::new(PodConfig::default()), client, None);
        assert!(!factory.pod_gone(id, Some("uid-new")).await.unwrap());
        assert!(!factory.pod_gone(id, None).await.unwrap());
        assert!(factory.pod_gone(id, Some("uid-old")).await.unwrap());
        store.lock().unwrap().clear();
        assert!(factory.pod_gone(id, Some("uid-new")).await.unwrap());
        assert!(factory.pod_gone(id, None).await.unwrap());
    }

    /// A launcher that records deletes and reports the pod gone after
    /// `polls_until_gone` questions (or never, with `None`).
    struct Lingering {
        deletes: std::sync::Mutex<Vec<(Uuid, Option<String>)>>,
        asked: std::sync::atomic::AtomicUsize,
        polls_until_gone: Option<usize>,
    }
    impl PodLauncher for Lingering {
        fn create<'a>(&'a self, _: Uuid, _: &'a [u8], _: Pod) -> CreateFuture<'a> {
            Box::pin(async { Ok(None) })
        }
        fn delete(&self, id: Uuid, uid: Option<String>) -> LaunchFuture<'_> {
            Box::pin(async move {
                self.deletes.lock().unwrap().push((id, uid));
                Ok(())
            })
        }
        fn gone(&self, _: Uuid, _: Option<String>) -> GoneFuture<'_> {
            Box::pin(async move {
                let asked = self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                Ok(self.polls_until_gone.is_some_and(|n| asked >= n))
            })
        }
        fn list(&self) -> ListFuture<'_> {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn log_tail(&self, _: Uuid) -> LogFuture<'_> {
            Box::pin(async { Ok(String::new()) })
        }
    }
    fn lingering(polls_until_gone: Option<usize>) -> Lingering {
        Lingering {
            deletes: Default::default(),
            asked: Default::default(),
            polls_until_gone,
        }
    }

    #[tokio::test]
    async fn teardown_deletes_by_uid_and_waits_until_the_pod_is_gone() {
        let id = Uuid::new_v4();
        let launcher = lingering(Some(3));
        let gone = teardown_pod(
            &launcher,
            id,
            Some("uid-1".into()),
            Duration::from_secs(5),
            Duration::from_millis(5),
        )
        .await;
        assert!(gone);
        assert_eq!(
            *launcher.deletes.lock().unwrap(),
            vec![(id, Some("uid-1".to_string()))]
        );
        assert_eq!(launcher.asked.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn teardown_is_bounded_when_the_pod_never_goes() {
        let launcher = lingering(None);
        let started = std::time::Instant::now();
        let gone = teardown_pod(
            &launcher,
            Uuid::new_v4(),
            Some("uid-1".into()),
            Duration::from_millis(100),
            Duration::from_millis(10),
        )
        .await;
        assert!(!gone);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn teardown_never_deletes_a_pod_by_name_alone() {
        let launcher = lingering(Some(1));
        let gone = teardown_pod(
            &launcher,
            Uuid::new_v4(),
            None,
            Duration::from_secs(1),
            Duration::from_millis(5),
        )
        .await;
        assert!(gone);
        assert!(launcher.deletes.lock().unwrap().is_empty());
    }

    /// A mocked kube API for creation: pods get a uid; the Secret endpoint
    /// answers as `secret_status` says (201, 409 first-time, 403, ...).
    /// Records (method, path, body).
    mod mock_create {
        use super::*;
        use std::sync::Mutex;

        pub type Seen = Arc<Mutex<Vec<(String, String, String)>>>;

        /// `secret_posts` lists the status for each successive Secret POST.
        pub fn client(secret_posts: Vec<u16>) -> (Client, Seen) {
            let seen: Seen = Arc::default();
            let log = seen.clone();
            let queue = Arc::new(Mutex::new(secret_posts.into_iter()));
            let service = tower::service_fn(move |req: hyper::Request<kube::client::Body>| {
                let (log, queue) = (log.clone(), queue.clone());
                async move {
                    let (parts, body) = req.into_parts();
                    let body =
                        String::from_utf8_lossy(&body.collect_bytes().await.unwrap()).into_owned();
                    let path = parts.uri.path().to_string();
                    log.lock().unwrap().push((
                        parts.method.to_string(),
                        path.clone(),
                        body.clone(),
                    ));
                    let json = |status: u16, value: serde_json::Value| {
                        Ok::<_, std::convert::Infallible>(
                            hyper::Response::builder()
                                .status(status)
                                .header("content-type", "application/json")
                                .body(kube::client::Body::from(value.to_string().into_bytes()))
                                .unwrap(),
                        )
                    };
                    let failure = |code: u16| serde_json::json!({"kind":"Status","apiVersion":"v1","status":"Failure","reason":"x","code":code,"message":"no"});
                    if parts.method == hyper::Method::POST && path.ends_with("/pods") {
                        let mut pod: serde_json::Value = serde_json::from_str(&body).unwrap();
                        pod["metadata"]["uid"] = "uid-pod".into();
                        return json(201, pod);
                    }
                    if parts.method == hyper::Method::POST && path.ends_with("/secrets") {
                        let status = queue.lock().unwrap().next().unwrap_or(201);
                        return if status == 201 {
                            json(201, serde_json::from_str(&body).unwrap())
                        } else {
                            json(status, failure(status))
                        };
                    }
                    // Deletes (pod or secret).
                    json(
                        200,
                        serde_json::json!({"kind":"Status","apiVersion":"v1","status":"Success"}),
                    )
                }
            });
            (Client::new(service, "vogt-sessions"), seen)
        }
    }

    fn pod_for(cfg: &PodConfig, id: Uuid) -> Pod {
        let mut pod = pod_template_for(cfg);
        pod.metadata.name = Some(pod_name(id));
        pod
    }

    #[tokio::test]
    async fn a_pod_with_a_shared_writable_volume_is_never_sent_to_the_cluster() {
        let id = Uuid::new_v4();
        let cfg = PodConfig::default();
        let (client, seen) = mock_create::client(vec![]);
        let factory = PodBackendFactory::from_parts(Arc::new(cfg.clone()), client, None);
        let mut pod = pod_for(&cfg, id);
        for v in pod.spec.as_mut().unwrap().volumes.as_mut().unwrap() {
            if let Some(pvc) = v.persistent_volume_claim.as_mut() {
                pvc.read_only = Some(false);
            }
        }
        let err = factory
            .create_resources(id, b"t", pod)
            .await
            .expect_err("a shared writable claim must be refused");
        assert!(err.to_string().contains("shared writable volume"), "{err}");
        assert!(seen.lock().unwrap().is_empty(), "the cluster was called");
    }

    #[tokio::test]
    async fn the_bootstrap_secret_is_created_owned_by_the_pod_and_the_spec_has_no_token() {
        let id = Uuid::new_v4();
        let cfg = PodConfig {
            engine_id: "vogt-dev".into(),
            ..Default::default()
        };
        let (client, seen) = mock_create::client(vec![]);
        let factory = PodBackendFactory::from_parts(Arc::new(cfg.clone()), client, None);
        factory
            .create_resources(id, b"s3cret-bootstrap", pod_for(&cfg, id))
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        let kinds: Vec<_> = seen
            .iter()
            .map(|(m, p, _)| (m.as_str(), p.as_str()))
            .collect();
        assert_eq!(
            kinds,
            [
                ("POST", "/api/v1/namespaces/vogt-sessions/pods"),
                ("POST", "/api/v1/namespaces/vogt-sessions/secrets"),
            ],
            "the pod first (the Secret needs its uid), then the Secret"
        );
        // The pod body carries the Secret's name and no token anywhere.
        assert!(
            !seen[0].2.contains("s3cret-bootstrap"),
            "token in the pod spec: {}",
            seen[0].2
        );
        let secret: Secret = serde_json::from_str(&seen[1].2).unwrap();
        // The Secret is the one the pod's volume names.
        let pod: Pod = serde_json::from_str(&seen[0].2).unwrap();
        assert_eq!(
            secret.metadata.name,
            bootstrap_secret_name_in(&pod),
            "the Secret is not the one the pod mounts"
        );
        let owner = &secret.metadata.owner_references.as_ref().unwrap()[0];
        assert_eq!(
            (owner.kind.as_str(), owner.name.as_str(), owner.uid.as_str()),
            ("Pod", pod_name(id).as_str(), "uid-pod")
        );
        let labels = secret.metadata.labels.as_ref().unwrap();
        assert_eq!(labels["vogt.session"], id.to_string());
        assert_eq!(labels[ENGINE_LABEL], "vogt-dev");
        assert_eq!(
            secret.data.as_ref().unwrap()["token"].0,
            b"s3cret-bootstrap"
        );
        assert_eq!(secret.immutable, Some(true));
    }

    #[tokio::test]
    async fn a_pod_whose_secret_cannot_be_created_is_removed() {
        let id = Uuid::new_v4();
        let cfg = PodConfig::default();
        let (client, seen) = mock_create::client(vec![403]);
        let factory = PodBackendFactory::from_parts(Arc::new(cfg.clone()), client, None);
        assert!(factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .is_err());
        let seen = seen.lock().unwrap();
        let last = seen.last().unwrap();
        assert_eq!(last.0, "DELETE");
        assert!(
            last.1.ends_with(&format!("/pods/{}", pod_name(id))),
            "{}",
            last.1
        );
        assert!(
            last.2.contains("\"uid\":\"uid-pod\""),
            "uid precondition: {}",
            last.2
        );
    }

    #[tokio::test]
    async fn a_bootstrap_token_whose_pod_was_not_made_is_withdrawn() {
        let id = Uuid::new_v4();
        let cfg = PodConfig::default();
        let (client, _seen) = mock_create::client(vec![403]);
        let factory = PodBackendFactory::from_parts(Arc::new(cfg.clone()), client, None);
        assert!(factory
            .create_resources(id, b"unused-token", pod_for(&cfg, id))
            .await
            .is_err());
        assert!(
            !crate::agent_stream::global()
                .consume(id, b"unused-token")
                .await,
            "the token outlived the failed pod create"
        );
    }

    #[tokio::test]
    async fn each_pod_gets_its_own_secret_name_and_the_engine_never_deletes_a_secret() {
        let id = Uuid::new_v4();
        let cfg = PodConfig::default();
        let (client, seen) = mock_create::client(vec![]);
        let factory = PodBackendFactory::from_parts(Arc::new(cfg.clone()), client, None);
        // Two pods of the same session, as after a wake: the earlier pod's
        // Secret may still be waiting for the garbage collector.
        let (first, second) = (pod_for(&cfg, id), pod_for(&cfg, id));
        assert_ne!(
            bootstrap_secret_name_in(&first),
            bootstrap_secret_name_in(&second)
        );
        factory.create_resources(id, b"t", first).await.unwrap();
        factory.create_resources(id, b"t", second).await.unwrap();
        let seen = seen.lock().unwrap();
        assert!(
            seen.iter().all(|(m, _, _)| m == "POST"),
            "a request other than create: {seen:?}"
        );
        let names: Vec<String> = seen
            .iter()
            .filter(|(_, p, _)| p.ends_with("/secrets"))
            .map(|(_, _, b)| {
                serde_json::from_str::<Secret>(b)
                    .unwrap()
                    .metadata
                    .name
                    .unwrap()
            })
            .collect();
        assert_eq!(names.len(), 2);
        assert_ne!(names[0], names[1]);
    }

    #[tokio::test]
    async fn a_failed_secret_create_deletes_only_the_pod() {
        let id = Uuid::new_v4();
        let cfg = PodConfig::default();
        let (client, seen) = mock_create::client(vec![409]);
        let factory = PodBackendFactory::from_parts(Arc::new(cfg.clone()), client, None);
        assert!(factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .is_err());
        let seen = seen.lock().unwrap();
        let deletes: Vec<_> = seen.iter().filter(|(m, _, _)| m == "DELETE").collect();
        assert_eq!(deletes.len(), 1);
        assert!(deletes[0].1.contains("/pods/"), "{}", deletes[0].1);
    }

    fn cached_factory(
        secret_posts: Vec<u16>,
        prov: Arc<crate::session_cache::tests::FakeProvisioner>,
    ) -> (PodBackendFactory, mock_create::Seen, PodConfig) {
        let cfg = PodConfig::default();
        let (client, seen) = mock_create::client(secret_posts);
        let factory = PodBackendFactory::from_parts(
            Arc::new(cfg.clone()),
            client,
            Some(prov as Arc<dyn CacheProvisioner>),
        );
        (factory, seen, cfg)
    }

    #[tokio::test]
    async fn a_pod_gets_its_own_kache_key_in_an_owned_secret_and_releases_it_at_delete() {
        use crate::session_cache::tests::{FakeProvisioner, ALLOC_ID};
        let id = Uuid::new_v4();
        let prov = Arc::new(FakeProvisioner::default());
        let (factory, seen, cfg) = cached_factory(vec![], prov.clone());
        let created = factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .unwrap();
        {
            let seen = seen.lock().unwrap();
            let paths: Vec<_> = seen.iter().map(|(m, p, _)| format!("{m} {p}")).collect();
            assert_eq!(
                paths,
                [
                    "POST /api/v1/namespaces/vogt-sessions/pods",
                    "POST /api/v1/namespaces/vogt-sessions/secrets",
                    "POST /api/v1/namespaces/vogt-sessions/secrets",
                ]
            );
            let pod: Pod = serde_json::from_str(&seen[0].2).unwrap();
            assert!(!seen[0].2.contains("s3ssion-secret"), "key in the pod spec");
            assert_eq!(
                pod.metadata.labels.as_ref().unwrap()[crate::session_cache::ALLOCATION_LABEL],
                ALLOC_ID
            );
            let env_from = pod.spec.unwrap().containers[0].env_from.clone().unwrap();
            let last = env_from.last().unwrap().secret_ref.as_ref().unwrap();
            assert_eq!(last.name, format!("vogt-session-cache-{ALLOC_ID}"));
            let secret: Secret = serde_json::from_str(&seen[2].2).unwrap();
            assert_eq!(secret.metadata.name.as_deref(), Some(last.name.as_str()));
            assert_eq!(secret.metadata.owner_references.unwrap()[0].uid, "uid-pod");
        }
        assert!(prov.released.lock().unwrap().is_empty());
        factory.delete(id, created.metadata.uid).await.unwrap();
        assert_eq!(*prov.released.lock().unwrap(), [ALLOC_ID]);
    }

    #[tokio::test]
    async fn a_failed_cache_secret_deletes_the_pod_then_releases_the_allocation() {
        use crate::session_cache::tests::{FakeProvisioner, ALLOC_ID};
        let id = Uuid::new_v4();
        let prov = Arc::new(FakeProvisioner::default());
        // The bootstrap Secret is made; the cache Secret is refused.
        let (factory, seen, cfg) = cached_factory(vec![201, 403], prov.clone());
        let err = factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .expect_err("no pod without its cache secret");
        assert!(!err.to_string().contains("s3ssion"), "{err}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.last().unwrap().0, "DELETE");
        assert!(seen.last().unwrap().1.contains("/pods/"));
        assert_eq!(*prov.released.lock().unwrap(), [ALLOC_ID]);
    }

    #[tokio::test]
    async fn a_refused_allocation_creates_nothing_and_the_cap_runs_without_a_bucket() {
        use crate::session_cache::tests::FakeProvisioner;
        let id = Uuid::new_v4();
        let prov = FakeProvisioner::answering(Err(ApiError::Internal("HTTP 403".into())));
        let (factory, seen, cfg) = cached_factory(vec![], prov.clone());
        assert!(factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .is_err());
        assert!(seen.lock().unwrap().is_empty(), "the cluster was called");

        let prov = FakeProvisioner::answering(Ok(None));
        let (factory, seen, cfg) = cached_factory(vec![], prov.clone());
        factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "pod and bootstrap secret only: {seen:?}");
        let pod: Pod = serde_json::from_str(&seen[0].2).unwrap();
        assert!(crate::session_cache::allocation_of(&pod).is_none());
    }

    #[tokio::test]
    async fn an_adopted_pods_allocation_is_released_at_its_teardown() {
        use crate::session_cache::tests::{FakeProvisioner, ALLOC_ID};
        let id = Uuid::new_v4();
        let mut pod = named(id, DEFAULT_ENGINE_ID, "uid-1");
        crate::session_cache::attach(&mut pod, ALLOC_ID);
        let (client, _seen, _store) = mock_kube::client(vec![pod]);
        let prov = Arc::new(FakeProvisioner::default());
        let factory = PodBackendFactory::from_parts(
            Arc::new(PodConfig::default()),
            client,
            Some(prov.clone() as Arc<dyn CacheProvisioner>),
        );
        factory.reconcile().await.unwrap();
        factory.delete(id, Some("uid-1".into())).await.unwrap();
        assert_eq!(*prov.released.lock().unwrap(), [ALLOC_ID]);
    }

    #[test]
    fn the_provisioner_url_is_read_and_must_be_https() {
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_PROVISIONER_URL", "https://prov.svc:8443"),
                ("ENGINE_POD_CACHE_PROVISIONER_TOKEN_FILE", "/run/prov/token"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(
            cfg.cache_provisioner_url.as_deref(),
            Some("https://prov.svc:8443")
        );
        assert_eq!(
            cfg.cache_provisioner_token_file.as_deref(),
            Some("/run/prov/token")
        );
        assert!(PodConfig::default().cache_provisioner_url.is_none());
        assert!(PodConfig::from_lookup(
            lookup(&[("ENGINE_POD_CACHE_PROVISIONER_URL", "http://prov.svc")]),
            None
        )
        .is_err());
    }

    const WORKSPACE_SOURCE: &str = "/home/sprooty/Working";

    fn workspace_cfg() -> PodConfig {
        PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_WORKSPACE", "1"),
                ("ENGINE_POD_WORKSPACE_SOURCE", WORKSPACE_SOURCE),
            ]),
            None,
        )
        .unwrap()
    }

    #[test]
    fn the_workspace_is_off_by_default_and_needs_an_engine_side_source() {
        let cfg = PodConfig::default();
        assert!(cfg.workspace.is_none());
        assert_eq!(cfg.work_dir(), vogt_session_agent::DEFAULT_WORK_DIR);

        let cfg = workspace_cfg();
        let workspace = cfg.workspace.as_ref().unwrap();
        assert_eq!(workspace.dir, DEFAULT_WORKSPACE_DIR);
        assert_eq!(workspace.source, WORKSPACE_SOURCE);
        assert_eq!(
            workspace.max_bytes,
            crate::workspace_snapshot::DEFAULT_MAX_SNAPSHOT_BYTES
        );
        assert_eq!(cfg.work_dir(), "/home/vogt/Working/session");

        let enabled = |pairs: &[(&str, &str)]| {
            let mut all = vec![
                ("ENGINE_POD_WORKSPACE", "true"),
                ("ENGINE_POD_WORKSPACE_SOURCE", WORKSPACE_SOURCE),
            ];
            all.extend_from_slice(pairs);
            PodConfig::from_lookup(lookup(&all), None)
        };
        // No source, no tree: the engine never guesses which of its
        // directories to serve.
        assert!(enabled(&[("ENGINE_POD_WORKSPACE_SOURCE", "")]).is_err());
        assert!(enabled(&[("ENGINE_POD_WORKSPACE_SOURCE", "relative/Working")]).is_err());
        assert!(enabled(&[("ENGINE_POD_WORKSPACE_SOURCE", "/home/x/../etc")]).is_err());
        assert!(enabled(&[("ENGINE_POD_WORKSPACE_SOURCE", "/")]).is_err());
        let error =
            PodConfig::from_lookup(lookup(&[("ENGINE_POD_WORKSPACE", "true")]), None).unwrap_err();
        assert!(
            error.to_string().contains("ENGINE_POD_WORKSPACE_SOURCE"),
            "{error}"
        );
        // The mount must stay under the session home.
        assert!(enabled(&[("ENGINE_POD_WORKSPACE_DIR", "/etc/workspace")]).is_err());
        assert!(enabled(&[("ENGINE_POD_WORKSPACE_DIR", "/home/vogt")]).is_err());
        assert!(enabled(&[("ENGINE_POD_WORKSPACE_DIR", "/home/vogt/../etc")]).is_err());
        let moved = enabled(&[("ENGINE_POD_WORKSPACE_DIR", "/home/vogt/tree/")]).unwrap();
        assert_eq!(moved.work_dir(), "/home/vogt/tree/session");
        // The cap is bounded; the builder holds the snapshot in memory.
        assert!(enabled(&[("ENGINE_POD_WORKSPACE_MAX_BYTES", "0")]).is_err());
        assert!(enabled(&[("ENGINE_POD_WORKSPACE_MAX_BYTES", "-1")]).is_err());
        assert!(enabled(&[("ENGINE_POD_WORKSPACE_MAX_BYTES", "999999999999")]).is_err());
        let capped = enabled(&[("ENGINE_POD_WORKSPACE_MAX_BYTES", "1048576")]).unwrap();
        assert_eq!(capped.workspace.unwrap().max_bytes, 1024 * 1024);
        // An unusable flag value is refused, not read as off.
        assert!(PodConfig::from_lookup(lookup(&[("ENGINE_POD_WORKSPACE", "yes")]), None).is_err());
    }

    #[test]
    fn a_workspace_pod_fetches_the_engine_snapshot_without_new_credentials() {
        let cfg = workspace_cfg();
        let pod = pod_template_for(&cfg);
        let spec = pod.spec.as_ref().unwrap();
        let init = spec.init_containers.as_ref().unwrap();
        assert_eq!(init.len(), 2);
        assert_eq!(init[0].name, TMPDIR_INIT_CONTAINER);
        let workspace_init = &init[1];
        assert_eq!(workspace_init.name, WORKSPACE_INIT_CONTAINER);
        // The session image and its digest pin, which the namespace's
        // admission policy checks for every container.
        assert_eq!(
            workspace_init.image.as_deref(),
            Some(cfg.default_image.as_str())
        );
        assert_eq!(
            workspace_init
                .security_context
                .as_ref()
                .unwrap()
                .read_only_root_filesystem,
            Some(true)
        );
        // It unpacks the tree, so it writes the workspace volume...
        let init_mounts = workspace_init.volume_mounts.as_ref().unwrap();
        let init_mount = init_mounts
            .iter()
            .find(|m| m.name == WORKSPACE_VOLUME)
            .unwrap();
        assert_eq!(init_mount.mount_path, DEFAULT_WORKSPACE_DIR);
        assert_eq!(init_mount.read_only, None);
        // ...and it reads the pod's existing bootstrap credential, the same
        // per-pod Secret the session container mounts. No workspace secret.
        let bootstrap = init_mounts
            .iter()
            .find(|m| m.name == BOOTSTRAP_VOLUME)
            .unwrap();
        assert_eq!(bootstrap.mount_path, BOOTSTRAP_MOUNT_DIR);
        assert_eq!(bootstrap.read_only, Some(true));
        // It fetches from this engine, never from a repository.
        let init_env: BTreeMap<_, _> = workspace_init
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| (e.name.as_str(), e.value.clone().unwrap_or_default()))
            .collect();
        assert_eq!(init_env["WORKSPACE_ROOT"], DEFAULT_WORKSPACE_DIR);
        assert_eq!(
            init_env["WORKSPACE_SNAPSHOT_URL"],
            format!(
                "{}/api/agent-auth/sessions/{}/workspace",
                cfg.engine_endpoint,
                Uuid::nil()
            )
        );
        assert_eq!(init_env["WORKSPACE_TOKEN_FILE"], BOOTSTRAP_TOKEN_PATH);
        assert!(init_env
            .values()
            .all(|v| !v.contains("DEPLOY") && !v.contains("FORGEJO") && !v.contains("KEY")));
        let script = workspace_init.args.as_ref().unwrap().join(" ");
        assert!(
            script.contains("curl "),
            "the init container fetches: {script}"
        );
        assert!(
            !script.contains("git clone"),
            "the pod no longer clones a private repository"
        );
        assert!(script.contains("--config \"$auth\""));
        assert!(script.contains("--no-same-owner"));

        // The session container reads the tree, never writes it.
        let container = &spec.containers[0];
        let mounts = container.volume_mounts.as_ref().unwrap();
        let mount = mounts.iter().find(|m| m.name == WORKSPACE_VOLUME).unwrap();
        assert_eq!(mount.mount_path, DEFAULT_WORKSPACE_DIR);
        assert_eq!(mount.read_only, Some(true));
        let work = mounts.iter().find(|m| m.name == "session-work").unwrap();
        assert_eq!(work.mount_path, "/home/vogt/Working/session");
        assert_ne!(work.read_only, Some(true));
        // `~/Working/notes` is a writable nested emptyDir under the read-only
        // tree, and the init container creates its mount point.
        let notes = mounts.iter().find(|m| m.name == NOTES_VOLUME).unwrap();
        assert_eq!(notes.mount_path, "/home/vogt/Working/notes");
        assert_ne!(notes.read_only, Some(true));
        assert!(spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .any(|v| v.name == NOTES_VOLUME && v.empty_dir.is_some()));
        assert!(script.contains("\"$root/notes\""));
        // The workspace volume is pod-local: never a claim, host path or NFS
        // share another session could also mount.
        let volume = spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .find(|v| v.name == WORKSPACE_VOLUME)
            .unwrap();
        assert!(volume.empty_dir.is_some());
        assert!(shared_writable_volumes(&pod).is_empty());

        // The clone root and the guidance root travel to the session.
        let env: BTreeMap<_, _> = container
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| (e.name.as_str(), e.value.clone().unwrap_or_default()))
            .collect();
        assert_eq!(env["VOGT_CLONE_DIR"], "/home/vogt/Working/session");
        assert_eq!(env["VOGT_WORK_DIR"], "/home/vogt/Working/session");
        assert_eq!(env["VOGT_WORKSPACE_ROOT"], DEFAULT_WORKSPACE_DIR);
        assert!(!env.contains_key("VOGT_BOOTSTRAP_TOKEN"));
        assert!(!env.contains_key("WORKSPACE_TOKEN_FILE"));

        // No new Secret: the only secret volume is the bootstrap credential
        // file, and the main container has no workspace secret mount.
        let secret_volumes: Vec<_> = spec
            .volumes
            .as_ref()
            .unwrap()
            .iter()
            .filter_map(|v| v.secret.as_ref().and_then(|s| s.secret_name.as_deref()))
            .collect();
        assert_eq!(secret_volumes.len(), 1);
        assert!(secret_volumes[0].ends_with("-bootstrap"));
    }

    #[test]
    fn the_agent_gets_a_private_tmpdir_on_the_tmp_volume() {
        // WI-4513: the `/tmp` emptyDir is root:1000 2777 without the sticky
        // bit, so Claude's messaging socket needs a uid-1000 directory.
        let pod = pod_template_for(&PodConfig::default());
        let spec = pod.spec.as_ref().unwrap();
        let init = spec
            .init_containers
            .iter()
            .flatten()
            .find(|c| c.name == TMPDIR_INIT_CONTAINER)
            .expect("tmpdir init container");
        let script = init.args.as_ref().unwrap().join(" ");
        assert!(script.contains("mkdir -p /run/session-tmp/tmp/vogt"));
        assert!(script.contains("chmod 0700 /run/session-tmp/tmp/vogt"));
        let mounts = init.volume_mounts.as_ref().unwrap();
        assert!(mounts
            .iter()
            .any(|m| m.name == "session-tmp" && m.mount_path == TMP_VOLUME_ROOT));
        let ctx = init.security_context.as_ref().unwrap();
        assert_eq!(ctx.allow_privilege_escalation, Some(false));
        let env = spec.containers[0].env.as_ref().unwrap();
        let tmpdir = env.iter().find(|e| e.name == "TMPDIR").expect("TMPDIR");
        assert_eq!(tmpdir.value.as_deref(), Some("/tmp/vogt"));
        let socket = env
            .iter()
            .find(|e| e.name == "VOGT_CLAUDE_MESSAGING_SOCKET")
            .expect("VOGT_CLAUDE_MESSAGING_SOCKET");
        assert_eq!(socket.value.as_deref(), Some("/tmp/vogt/claude.sock"));
    }

    /// The pod env of a template named `Pod` under `cfg` with `extra` carried.
    fn cap_env(cfg: &PodConfig, extra: &[(String, String)]) -> BTreeMap<String, String> {
        let mut template = SessionTemplate::default_templates_on("pod")
            .into_iter()
            .next()
            .unwrap();
        template.name = "Pod".into();
        template.command = None;
        let pod = pod_template(
            cfg,
            &template,
            Uuid::nil(),
            &default_source(cfg),
            extra,
            "session",
            None,
            None,
            None,
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
            &[],
            None,
        );
        pod.spec.unwrap().containers[0]
            .env
            .clone()
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.value.unwrap_or_default()))
            .collect()
    }

    fn cfg_with_memory(memory: &str) -> PodConfig {
        cfg_with_limits(memory, "4")
    }

    fn cfg_with_limits(memory: &str, cpu: &str) -> PodConfig {
        with_policy(&format!(
            r#"{{"Pod":{{"resource_limits":{{"memory":"{memory}","cpu":"{cpu}"}}}}}}"#
        ))
        .unwrap()
    }

    /// The smallest limit in MiB from which every larger one (to 64Gi)
    /// derives; rounding makes a few limits just below it derive by luck.
    fn derive_threshold_mib() -> u64 {
        (1..=65536u64)
            .rev()
            .find(|m| derive_tool_caps(m << 20, None).is_none())
            .unwrap()
            + 1
    }

    #[test]
    fn tool_caps_follow_the_template_memory_limit() {
        let six = cap_env(&cfg_with_memory("6Gi"), &[]);
        assert_eq!(six["CARGO_BUILD_JOBS"], "1");
        assert_eq!(six["JAVA_TOOL_OPTIONS"], "-Xmx614m");
        assert_eq!(six["GOMAXPROCS"], "2");
        assert_eq!(six["GOMEMLIMIT"], "1843MiB");
        assert!(
            six["GRADLE_OPTS"].contains("-Xmx1720m"),
            "{}",
            six["GRADLE_OPTS"]
        );
        assert!(six["GRADLE_OPTS"].contains("kotlin.daemon.jvmargs=-Xmx1044m"));
        let eight = cap_env(&cfg_with_memory("8Gi"), &[]);
        assert_eq!(eight["CARGO_BUILD_JOBS"], "2");
        assert_eq!(eight["JAVA_TOOL_OPTIONS"], "-Xmx819m");
        assert_eq!(eight["GOMAXPROCS"], "2");
        assert_eq!(eight["GOMEMLIMIT"], "2457MiB");
        assert!(eight["GRADLE_OPTS"].contains("-Xmx2293m"));
        // The deployment default (1Gi) is below the threshold: today's fixed
        // ceilings, no other caps.
        let one = cap_env(&PodConfig::default(), &[]);
        assert_eq!(one["GRADLE_OPTS"], GRADLE_OPTS);
        assert!(!one.contains_key("CARGO_BUILD_JOBS"));
        assert!(!one.contains_key("JAVA_TOOL_OPTIONS"));
        assert!(!one.contains_key("GOMAXPROCS"));
        assert!(!one.contains_key("GOMEMLIMIT"));
    }

    #[test]
    fn a_pod_too_small_for_the_caps_to_fit_keeps_the_fixed_gradle_opts() {
        // 2Gi: three heaps (55%) plus one 512 MiB job is 80% of the limit.
        let env = cap_env(&cfg_with_memory("2Gi"), &[]);
        assert_eq!(env["GRADLE_OPTS"], GRADLE_OPTS);
        assert!(!env.contains_key("CARGO_BUILD_JOBS"));
        assert!(!env.contains_key("JAVA_TOOL_OPTIONS"));
        assert_eq!(derive_tool_caps(2 << 30, None), None);
    }

    #[test]
    fn caps_derive_exactly_from_the_threshold_and_the_bound_holds_there() {
        let t = derive_threshold_mib();
        // About 3.4 GiB: between 3Gi and 3.5Gi.
        assert!((3 * 1024..=3584).contains(&t), "{t}");
        assert_eq!(derive_tool_caps((t - 1) << 20, None), None);
        for mib in [t, t + 1, t + 100] {
            let c = derive_tool_caps(mib << 20, None).expect("derived");
            let total = c.gradle_mib + c.kotlin_mib + c.jvm_mib + c.cargo_jobs * 512;
            assert!(total * 100 <= mib * 70, "{mib}MiB: {total}");
        }
        // Just above the threshold the pod env is derived.
        let env = cap_env(&cfg_with_memory(&format!("{}Mi", t + 1)), &[]);
        assert!(env.contains_key("CARGO_BUILD_JOBS"));
        assert!(env.contains_key("JAVA_TOOL_OPTIONS"));
        assert_ne!(env["GRADLE_OPTS"], GRADLE_OPTS);
        // And just below it, the fallback.
        let env = cap_env(&cfg_with_memory(&format!("{}Mi", t - 1)), &[]);
        assert_eq!(env["GRADLE_OPTS"], GRADLE_OPTS);
        assert!(!env.contains_key("CARGO_BUILD_JOBS"));
    }

    #[test]
    fn cargo_jobs_are_capped_by_the_cpu_limit() {
        // 8Gi derives 2 jobs from memory; a 1-CPU limit lowers it to 1.
        let one_cpu = cap_env(&cfg_with_limits("8Gi", "1"), &[]);
        assert_eq!(one_cpu["CARGO_BUILD_JOBS"], "1");
        // 32Gi derives 9 jobs from memory; 500m rounds up to 1, 4 CPUs allow 4.
        assert_eq!(
            cap_env(&cfg_with_limits("32Gi", "500m"), &[])["CARGO_BUILD_JOBS"],
            "1"
        );
        assert_eq!(
            cap_env(&cfg_with_limits("32Gi", "4"), &[])["CARGO_BUILD_JOBS"],
            "4"
        );
        // A CPU limit above the memory-derived jobs changes nothing.
        assert_eq!(
            cap_env(&cfg_with_limits("8Gi", "64"), &[])["CARGO_BUILD_JOBS"],
            "2"
        );
        assert_eq!(derive_tool_caps(32 << 30, None).unwrap().cargo_jobs, 9);
    }

    #[test]
    fn cpu_quantities_parse_or_are_refused() {
        assert_eq!(cpu_limit_cores("2"), Some(2));
        assert_eq!(cpu_limit_cores("1500m"), Some(1));
        assert_eq!(cpu_limit_cores("500m"), Some(1));
        assert_eq!(cpu_limit_cores("0.5"), Some(1));
        for bad in ["", "0", "-1", "lots", "NaN"] {
            assert_eq!(cpu_limit_cores(bad), None, "{bad}");
        }
    }

    #[test]
    fn an_unparsable_limit_keeps_the_fixed_gradle_opts_and_sets_nothing_else() {
        let env = cap_env(&cfg_with_memory("lots"), &[]);
        assert_eq!(env["GRADLE_OPTS"], GRADLE_OPTS);
        assert!(!env.contains_key("CARGO_BUILD_JOBS"));
        assert!(!env.contains_key("JAVA_TOOL_OPTIONS"));
        let mut no_memory = PodConfig::default();
        no_memory.resource_limits.remove("memory");
        let env = cap_env(&no_memory, &[]);
        assert_eq!(env["GRADLE_OPTS"], GRADLE_OPTS);
        assert!(!env.contains_key("CARGO_BUILD_JOBS"));
    }

    #[test]
    fn an_explicit_value_is_never_overridden() {
        let extra = [
            ("CARGO_BUILD_JOBS".to_string(), "4".to_string()),
            ("JAVA_TOOL_OPTIONS".to_string(), "-Xmx9g".to_string()),
            ("GRADLE_OPTS".to_string(), "-Dmine=1".to_string()),
            ("GOMAXPROCS".to_string(), "4".to_string()),
            ("GOMEMLIMIT".to_string(), "4096MiB".to_string()),
        ];
        let env = cap_env(&cfg_with_memory("6Gi"), &extra);
        assert_eq!(env["CARGO_BUILD_JOBS"], "4");
        assert_eq!(env["JAVA_TOOL_OPTIONS"], "-Xmx9g");
        assert_eq!(env["GRADLE_OPTS"], "-Dmine=1");
        assert_eq!(env["GOMAXPROCS"], "4");
        assert_eq!(env["GOMEMLIMIT"], "4096MiB");
    }

    #[test]
    fn go_caps_respect_cpu_limits_and_stay_within_60_percent_budget() {
        // 6Gi on a 1-CPU pod lowers GOMAXPROCS to 1 and gives that one worker
        // the full 60% budget.
        let one_cpu = cap_env(&cfg_with_limits("6Gi", "1"), &[]);
        assert_eq!(one_cpu["GOMAXPROCS"], "1");
        assert_eq!(one_cpu["GOMEMLIMIT"], "3686MiB");
        // 4Gi gets GOMAXPROCS=1; 16Gi (8 CPU) gets GOMAXPROCS=5.
        let four = cap_env(&cfg_with_limits("4Gi", "2"), &[]);
        assert_eq!(four["GOMAXPROCS"], "1");
        assert_eq!(four["GOMEMLIMIT"], "2457MiB");
        let sixteen = cap_env(&cfg_with_limits("16Gi", "8"), &[]);
        assert_eq!(sixteen["GOMAXPROCS"], "5");
        assert_eq!(sixteen["GOMEMLIMIT"], "1966MiB");
        // Combined Go soft ceiling never exceeds 60% of the pod memory limit.
        const MIB: u64 = 1 << 20;
        for gib in [4u64, 5, 6, 8, 12, 16, 32, 64] {
            let limit = gib << 30;
            let c = derive_tool_caps(limit, None).expect("derived");
            let total = c.go_max_procs * c.go_memlimit_mib * MIB;
            assert!(total * 100 <= limit * 60, "{gib}Gi: {total} of {limit}");
        }
    }

    #[test]
    fn derived_caps_stay_within_70_percent_from_4gi_up() {
        const MIB: u64 = 1 << 20;
        for gib in [4u64, 5, 6, 8, 12, 16, 32, 64] {
            let limit = gib << 30;
            let c = derive_tool_caps(limit, None).expect("derived");
            let total = (c.gradle_mib + c.kotlin_mib + c.jvm_mib + c.cargo_jobs * 512) * MIB;
            assert!(total * 100 <= limit * 70, "{gib}Gi: {total} of {limit}");
        }
    }

    #[test]
    fn memory_quantities_parse_or_are_refused() {
        assert_eq!(memory_bytes("6Gi"), Some(6 << 30));
        assert_eq!(memory_bytes("512Mi"), Some(512 << 20));
        assert_eq!(memory_bytes("2G"), Some(2_000_000_000));
        assert_eq!(memory_bytes("1048576"), Some(1 << 20));
        for bad in [
            "", "0", "lots", "1.5Gi", "-1Gi", "500m", "1e9", "2Ei", "1P", "1Pi",
        ] {
            assert_eq!(memory_bytes(bad), None, "{bad}");
        }
    }

    #[test]
    fn memory_quantities_that_overflow_or_are_zero_are_refused() {
        // 2^24 Ti * 2^40 overflows u64; checked_mul refuses it.
        assert_eq!(memory_bytes("16777216Ti"), None);
        assert_eq!(memory_bytes("18446744073709551615Ki"), None);
        assert_eq!(memory_bytes("18446744073709551615"), Some(u64::MAX));
        for zero in ["0", "0Gi", "0Mi", "00"] {
            assert_eq!(memory_bytes(zero), None, "{zero}");
        }
    }

    #[test]
    fn the_agent_container_carries_gradle_daemon_limits_outside_home() {
        // WI-898: the `session-home` emptyDir hides `/home/vogt/.gradle`, so
        // the limits travel as env on the agent container, which no mount can
        // hide. Reuse the pod the tmpdir test builds.
        let pod = pod_template_for(&PodConfig::default());
        let spec = pod.spec.as_ref().unwrap();
        let env = spec.containers[0].env.as_ref().unwrap();
        let opts = env
            .iter()
            .find(|e| e.name == "GRADLE_OPTS")
            .and_then(|e| e.value.as_deref())
            .expect("GRADLE_OPTS");
        assert!(opts.contains("-Dorg.gradle.daemon.idletimeout=1800000"));
        // The 1Gi default limit is below the derive threshold, so the fixed
        // ceilings stay: Kotlin 3g and Gradle 4G.
        assert!(opts.contains("-Dorg.gradle.project.kotlin.daemon.jvmargs=-Xmx3g"));
        // The Flutter templates set `org.gradle.jvmargs=-Xmx8G ...` in the
        // project's gradle.properties; a system property outranks that file.
        assert!(
            opts.contains("-Dorg.gradle.jvmargs=\"-Xmx4G -XX:MaxMetaspaceSize=1G\""),
            "{opts}"
        );
        // The home mount is what hides the image's gradle.properties.
        assert!(spec.containers[0]
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .any(|m| m.name == "session-home" && m.mount_path == "/home/vogt"));
    }

    #[test]
    fn the_session_tmp_is_mode_1777() {
        // GH #1466: the kubelet makes the `/tmp` emptyDir root 2777 (setgid,
        // no sticky bit), which Claude refuses for its messaging socket. The
        // init container makes a 1777 directory on the volume, and every
        // container mounts that directory, not the root, at `/tmp`.
        let cfg = PodConfig {
            workspace: Some(PodWorkspace {
                dir: "/work-tree".into(),
                source: "/srv/workspace".into(),
                max_bytes: 1024,
            }),
            ..PodConfig::default()
        };
        let pod = pod_template_for(&cfg);
        let spec = pod.spec.as_ref().unwrap();
        let inits = spec.init_containers.as_ref().unwrap();
        assert_eq!(
            inits[0].name, TMPDIR_INIT_CONTAINER,
            "the tmp directory is made first"
        );
        let script = inits[0].args.as_ref().unwrap().join(" ");
        assert!(script.starts_with(
            "mkdir -p /run/session-tmp/tmp && chmod 1777 /run/session-tmp/tmp \
             && chmod g-s /run/session-tmp/tmp && "
        ));
        let tmp_mounts: Vec<&VolumeMount> = spec
            .containers
            .iter()
            .chain(inits.iter().skip(1))
            .flat_map(|c| c.volume_mounts.iter().flatten())
            .filter(|m| m.name == "session-tmp")
            .collect();
        assert!(
            tmp_mounts.len() >= 2,
            "the session and workspace containers mount /tmp"
        );
        for mount in tmp_mounts {
            assert_eq!(mount.mount_path, TMP_MOUNT);
            assert_eq!(mount.sub_path.as_deref(), Some("tmp"));
        }
    }

    #[test]
    fn the_agent_gets_a_writable_rustup_home_over_the_baked_toolchains() {
        // WI-4514: /opt/rust/rustup is read-only, so a repo that pins an
        // unbaked toolchain installs it into a private rustup home instead.
        let pod = pod_template_for(&PodConfig::default());
        let spec = pod.spec.as_ref().unwrap();
        let init = spec
            .init_containers
            .iter()
            .flatten()
            .find(|c| c.name == TMPDIR_INIT_CONTAINER)
            .expect("tmpdir init container");
        let script = init.args.as_ref().unwrap().join(" ");
        assert!(script.contains("mkdir -p /cache/rustup/toolchains"));
        assert!(script.contains("cp /opt/rust/rustup/settings.toml /cache/rustup/"));
        assert!(script.contains("ln -sfn \"$t\" \"/cache/rustup/toolchains/${t##*/}\""));
        let mounts = init.volume_mounts.as_ref().unwrap();
        assert!(mounts
            .iter()
            .any(|m| m.name == PRIVATE_CACHE_VOLUME && m.mount_path == PRIVATE_CACHE_DIR));
        let env = cache_env(&pod);
        assert_eq!(env["RUSTUP_HOME"], "/cache/rustup");
        assert_eq!(env["RUSTUP_AUTO_INSTALL"], "1");
        // The rustup home sits on the per-pod emptyDir, never a shared claim.
        assert!(shared_writable_volumes(&pod).is_empty());
    }

    #[test]
    fn a_pod_without_the_workspace_flag_keeps_the_old_spec() {
        let cfg = PodConfig::default();
        let pod = pod_template_for(&cfg);
        let spec = pod.spec.as_ref().unwrap();
        let init = spec.init_containers.as_ref().unwrap();
        assert_eq!(init.len(), 1);
        assert_eq!(init[0].name, TMPDIR_INIT_CONTAINER);
        let container = &spec.containers[0];
        assert!(!container
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .any(|m| m.name == WORKSPACE_VOLUME));
        let work = container
            .volume_mounts
            .as_ref()
            .unwrap()
            .iter()
            .find(|m| m.name == "session-work")
            .unwrap();
        assert_eq!(work.mount_path, vogt_session_agent::DEFAULT_WORK_DIR);
        let env: BTreeMap<_, _> = container
            .env
            .as_ref()
            .unwrap()
            .iter()
            .map(|e| (e.name.as_str(), e.value.clone().unwrap_or_default()))
            .collect();
        assert_eq!(env["VOGT_CLONE_DIR"], vogt_session_agent::DEFAULT_WORK_DIR);
        assert!(!env.contains_key("VOGT_WORKSPACE_ROOT"));
    }

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn pod_template_for(cfg: &PodConfig) -> Pod {
        let template = SessionTemplate {
            name: "Pod".into(),
            description: "pod".into(),
            command: None,
            cwd: None,
            env: vec![],
            default_name: None,
            match_repo_names: vec![],
            match_path_prefixes: vec![],
            tags: vec![],
            backend: "pod".into(),
            host_capable: false,
            pod_capable: false,
            account: None,
        };
        pod_template(
            cfg,
            &template,
            Uuid::nil(),
            &default_source(cfg),
            &[],
            "session",
            None,
            None,
            None,
            None,
            vogt_session_agent::CODEX_APPROVAL_DEFAULT,
            &[],
            None,
        )
    }

    #[test]
    fn active_deadline_follows_the_template_policy_and_zero_disables_it() {
        let mut cfg = PodConfig {
            session_deadline: Duration::from_secs(3600),
            ..Default::default()
        };
        assert_eq!(
            pod_deadline(&pod_template_for(&cfg)),
            Some(Duration::from_secs(3600))
        );
        cfg.template_policies.insert(
            "Pod".into(),
            PodTemplatePolicy {
                active_deadline_seconds: Some(900),
                ..Default::default()
            },
        );
        assert_eq!(
            pod_deadline(&pod_template_for(&cfg)),
            Some(Duration::from_secs(900))
        );
        cfg.template_policies.clear();
        cfg.session_deadline = Duration::ZERO;
        assert_eq!(pod_deadline(&pod_template_for(&cfg)), None);
    }

    #[test]
    fn the_session_deadline_is_read_from_the_environment_and_must_be_positive() {
        let cfg = PodConfig::from_lookup(
            lookup(&[("ENGINE_POD_SESSION_DEADLINE_SECONDS", "7200")]),
            None,
        )
        .unwrap();
        assert_eq!(cfg.session_deadline, Duration::from_secs(7200));
        let cfg = PodConfig::from_lookup(
            lookup(&[("ENGINE_POD_SESSION_DEADLINE_SECONDS", "0")]),
            None,
        )
        .unwrap();
        assert_eq!(cfg.session_deadline, Duration::ZERO);
        assert!(PodConfig::from_lookup(
            lookup(&[("ENGINE_POD_SESSION_DEADLINE_SECONDS", "soon")]),
            None
        )
        .is_err());
        assert!(PodConfig::from_lookup(
            lookup(&[(
                "ENGINE_POD_TEMPLATE_POLICIES",
                r#"{"Pod":{"active_deadline_seconds":0}}"#,
            )]),
            None
        )
        .is_err());
    }

    #[test]
    fn every_session_emptydir_carries_the_tmp_size_limit() {
        let cfg = PodConfig {
            workspace: Some(PodWorkspace {
                dir: "/work-tree".into(),
                source: "/srv/workspace".into(),
                max_bytes: 1024,
            }),
            ..Default::default()
        };
        let volumes = pod_template_for(&cfg).spec.unwrap().volumes.unwrap();
        let empty: Vec<&Volume> = volumes.iter().filter(|v| v.empty_dir.is_some()).collect();
        assert!(!empty.is_empty());
        // The small volumes take the tmp limit; the build-output volumes
        // (work tree, workspace tree, private cache) take the work limit.
        let expected = |name: &str| match name {
            "session-work" | "session-cache" | "session-workspace" => "30Gi",
            _ => "10Gi",
        };
        for volume in &empty {
            assert_eq!(
                volume
                    .empty_dir
                    .as_ref()
                    .unwrap()
                    .size_limit
                    .as_ref()
                    .unwrap()
                    .0,
                expected(&volume.name),
                "{} must carry its size limit",
                volume.name
            );
        }
        for name in ["session-home", "session-tmp", "session-work", "session-run"] {
            assert!(
                empty.iter().any(|v| v.name == name),
                "{name} is an emptyDir"
            );
        }
        assert!(
            empty.iter().any(|v| v.name == "session-workspace"),
            "the workspace tree is an emptyDir"
        );
        assert!(
            empty.iter().any(|v| v.name == "session-cache"),
            "the private cache is an emptyDir"
        );
        let unbounded = PodConfig {
            tmp_size_limit: None,
            work_size_limit: None,
            ..cfg
        };
        let volumes = pod_template_for(&unbounded).spec.unwrap().volumes.unwrap();
        assert!(volumes.iter().filter(|v| v.empty_dir.is_some()).all(|v| v
            .empty_dir
            .as_ref()
            .unwrap()
            .size_limit
            .is_none()));
    }

    #[test]
    fn the_work_limit_bounds_only_the_build_output_volumes() {
        let cfg = PodConfig {
            tmp_size_limit: Some(k8s_openapi::apimachinery::pkg::api::resource::Quantity(
                "1Gi".into(),
            )),
            work_size_limit: Some(k8s_openapi::apimachinery::pkg::api::resource::Quantity(
                "20Gi".into(),
            )),
            ..Default::default()
        };
        let volumes = pod_template_for(&cfg).spec.unwrap().volumes.unwrap();
        let limit = |name: &str| {
            volumes
                .iter()
                .find(|v| v.name == name)
                .and_then(|v| v.empty_dir.as_ref())
                .and_then(|d| d.size_limit.as_ref())
                .map(|q| q.0.clone())
        };
        assert_eq!(limit("session-work").as_deref(), Some("20Gi"));
        assert_eq!(limit("session-cache").as_deref(), Some("20Gi"));
        assert_eq!(limit("session-home").as_deref(), Some("1Gi"));
        assert_eq!(limit("session-tmp").as_deref(), Some("1Gi"));
        assert_eq!(limit("session-run").as_deref(), Some("1Gi"));
    }

    #[test]
    fn home_and_tmp_size_limits_are_independent_when_home_is_set() {
        let default = PodConfig::from_lookup(lookup(&[]), None).unwrap();
        assert_eq!(default.home_size_limit, None);
        let cfg = PodConfig::from_lookup(lookup(&[("ENGINE_POD_HOME_SIZE_LIMIT", "25Gi")]), None)
            .unwrap();
        assert_eq!(cfg.tmp_size_limit.as_ref().unwrap().0, "10Gi");
        let volumes = pod_template_for(&cfg).spec.unwrap().volumes.unwrap();
        let limit = |n: &str| {
            volumes
                .iter()
                .find(|v| v.name == n)
                .and_then(|v| v.empty_dir.as_ref())
                .and_then(|e| e.size_limit.as_ref())
                .map(|q| q.0.clone())
        };
        assert_eq!(limit("session-home").as_deref(), Some("25Gi"));
        assert_eq!(limit("session-tmp").as_deref(), Some("10Gi"));
        let cfg =
            PodConfig::from_lookup(lookup(&[("ENGINE_POD_TMP_SIZE_LIMIT", "20Gi")]), None).unwrap();
        let volumes = pod_template_for(&cfg).spec.unwrap().volumes.unwrap();
        let home = volumes.iter().find(|v| v.name == "session-home").unwrap();
        assert_eq!(
            home.empty_dir
                .as_ref()
                .unwrap()
                .size_limit
                .as_ref()
                .unwrap()
                .0,
            "20Gi"
        );
        assert!(
            PodConfig::from_lookup(lookup(&[("ENGINE_POD_HOME_SIZE_LIMIT", "lots")]), None)
                .is_err()
        );
    }

    #[test]
    fn the_tmp_size_limit_is_read_from_the_environment_and_must_be_a_quantity() {
        let default = PodConfig::from_lookup(lookup(&[]), None).unwrap();
        assert_eq!(default.tmp_size_limit.as_ref().unwrap().0, "10Gi");
        let cfg = PodConfig::from_lookup(lookup(&[("ENGINE_POD_TMP_SIZE_LIMIT", "512Mi")]), None)
            .unwrap();
        assert_eq!(cfg.tmp_size_limit.as_ref().unwrap().0, "512Mi");
        let cfg =
            PodConfig::from_lookup(lookup(&[("ENGINE_POD_TMP_SIZE_LIMIT", "")]), None).unwrap();
        assert_eq!(cfg.tmp_size_limit, None);
        for bad in ["10GB", "ten", "1.2.3Gi", "Gi", "-5Gi"] {
            assert!(
                PodConfig::from_lookup(lookup(&[("ENGINE_POD_TMP_SIZE_LIMIT", bad)]), None)
                    .is_err(),
                "{bad} must be refused"
            );
        }
        assert!(is_size_quantity("1.5Gi") && is_size_quantity("20G") && is_size_quantity("3"));
    }

    #[test]
    fn the_work_size_limit_is_read_separately_from_the_tmp_limit() {
        let default = PodConfig::from_lookup(lookup(&[]), None).unwrap();
        assert_eq!(default.work_size_limit.as_ref().unwrap().0, "30Gi");
        assert_eq!(default.tmp_size_limit.as_ref().unwrap().0, "10Gi");
        let cfg = PodConfig::from_lookup(lookup(&[("ENGINE_POD_WORK_SIZE_LIMIT", "25Gi")]), None)
            .unwrap();
        assert_eq!(cfg.work_size_limit.as_ref().unwrap().0, "25Gi");
        assert_eq!(cfg.tmp_size_limit.as_ref().unwrap().0, "10Gi");
        let cfg =
            PodConfig::from_lookup(lookup(&[("ENGINE_POD_WORK_SIZE_LIMIT", "")]), None).unwrap();
        assert_eq!(cfg.work_size_limit, None);
        assert_eq!(cfg.tmp_size_limit.as_ref().unwrap().0, "10Gi");
        let err = PodConfig::from_lookup(lookup(&[("ENGINE_POD_WORK_SIZE_LIMIT", "30GB")]), None)
            .expect_err("a malformed work limit is refused at startup")
            .to_string();
        assert!(err.contains("ENGINE_POD_WORK_SIZE_LIMIT"), "{err}");
    }

    #[test]
    fn config_defaults_are_the_current_values() {
        let cfg = PodConfig::from_lookup(lookup(&[]), None).unwrap();
        let d = PodConfig::default();
        assert_eq!(cfg.namespace, "vogt-sessions");
        assert_eq!(cfg.default_image, d.default_image);
        assert_eq!(cfg.engine_endpoint, d.engine_endpoint);
        assert_eq!(cfg.service_account, "vogt-session");
        assert_eq!(cfg.priority_class.as_deref(), Some("vogt-session"));
        assert_eq!(cfg.cache_pvc, "session-cache-winrarhost1");
        assert_eq!(cfg.image_pull_secret, None);
        assert_eq!(cfg.resource_requests, d.resource_requests);
        assert_eq!(cfg.resource_limits, d.resource_limits);
        assert_eq!(cfg.session_deadline, Duration::from_secs(12 * 60 * 60));
    }

    #[test]
    fn config_reads_every_override() {
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_NAMESPACE", "smoke-sessions"),
                ("ENGINE_POD_IMAGE", "reg/pod:1"),
                ("ENGINE_POD_SERVICE_ACCOUNT", "sa"),
                ("ENGINE_POD_IMAGE_PULL_SECRET", "pull"),
                ("ENGINE_POD_PRIORITY_CLASS", ""),
                ("ENGINE_POD_CACHE_PVC", "pvc"),
                ("ENGINE_POD_RESOURCE_REQUESTS", "cpu=50m, memory=64Mi"),
                ("ENGINE_POD_RESOURCE_LIMITS", ""),
                ("ENGINE_POD_ENGINE_ID", "Smoke Engine"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(cfg.namespace, "smoke-sessions");
        assert_eq!(cfg.default_image, "reg/pod:1");
        assert_eq!(cfg.service_account, "sa");
        assert_eq!(cfg.image_pull_secret.as_deref(), Some("pull"));
        assert_eq!(cfg.priority_class, None);
        assert_eq!(cfg.cache_pvc, "pvc");
        assert_eq!(cfg.resource_requests.len(), 2);
        assert_eq!(cfg.resource_requests["cpu"].0, "50m");
        assert!(cfg.resource_limits.is_empty());
        assert_eq!(cfg.engine_id, sanitize_engine_id("Smoke Engine"));
    }

    #[test]
    fn pod_timeouts_read_from_the_environment() {
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CONNECT_TIMEOUT", "11"),
                ("ENGINE_POD_PENDING_TIMEOUT", "22"),
                ("ENGINE_POD_UNSCHEDULABLE_TIMEOUT", "7"),
                ("ENGINE_POD_RECONNECT_TIMEOUT", "33"),
                ("ENGINE_POD_RECONCILE_TIMEOUT", "44"),
                ("ENGINE_POD_HEARTBEAT_TIMEOUT", "55"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(cfg.connect_timeout, Duration::from_secs(11));
        assert_eq!(cfg.pending_timeout, Duration::from_secs(22));
        assert_eq!(cfg.unschedulable_timeout, Duration::from_secs(7));
        assert_eq!(cfg.reconnect_timeout, Duration::from_secs(33));
        assert_eq!(cfg.reconcile_interval, Duration::from_secs(44));
        assert_eq!(cfg.heartbeat_timeout, Duration::from_secs(55));

        for name in [
            "ENGINE_POD_CONNECT_TIMEOUT",
            "ENGINE_POD_PENDING_TIMEOUT",
            "ENGINE_POD_RECONNECT_TIMEOUT",
            "ENGINE_POD_RECONCILE_TIMEOUT",
            "ENGINE_POD_HEARTBEAT_TIMEOUT",
        ] {
            assert!(
                PodConfig::from_lookup(lookup(&[(name, "1.5")]), None).is_err(),
                "{name} must refuse a non-integer"
            );
        }
    }

    #[test]
    fn endpoint_must_be_https_unless_explicitly_allowed() {
        let http = "http://vogt-smoke-engine.vogt-smoke.svc:8910/";
        assert!(
            PodConfig::from_lookup(lookup(&[("ENGINE_POD_ENGINE_ENDPOINT", http)]), None).is_err()
        );
        assert!(PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_ENGINE_ENDPOINT", http),
                ("ENGINE_POD_ALLOW_INSECURE_ENDPOINT", "false"),
            ]),
            None
        )
        .is_err());
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_ENGINE_ENDPOINT", http),
                ("ENGINE_POD_ALLOW_INSECURE_ENDPOINT", "true"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(
            cfg.engine_endpoint,
            "http://vogt-smoke-engine.vogt-smoke.svc:8910"
        );
        let https = PodConfig::from_lookup(
            lookup(&[("ENGINE_POD_ENGINE_ENDPOINT", "https://e.example:18197")]),
            None,
        )
        .unwrap();
        assert_eq!(https.engine_endpoint, "https://e.example:18197");
        assert!(PodConfig::from_lookup(
            lookup(&[("ENGINE_POD_ALLOW_INSECURE_ENDPOINT", "maybe")]),
            None
        )
        .is_err());
    }

    #[test]
    fn the_public_url_is_the_endpoint_unless_overridden() {
        let cfg = PodConfig::from_lookup(lookup(&[]), Some("https://pub.example".into())).unwrap();
        assert_eq!(cfg.engine_endpoint, "https://pub.example");
        let cfg = PodConfig::from_lookup(
            lookup(&[("ENGINE_POD_ENGINE_ENDPOINT", "https://own.example")]),
            Some("https://pub.example".into()),
        )
        .unwrap();
        assert_eq!(cfg.engine_endpoint, "https://own.example");
    }

    #[test]
    fn the_vogt_prefixed_alias_is_read_and_the_plain_name_wins() {
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("VOGT_ENGINE_POD_NAMESPACE", "alias-ns"),
                ("VOGT_ENGINE_POD_IMAGE", "alias/img"),
                ("ENGINE_POD_IMAGE", "plain/img"),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(cfg.namespace, "alias-ns");
        assert_eq!(cfg.default_image, "plain/img");
    }

    #[test]
    fn bad_resources_are_refused() {
        for bad in ["cpu", "cpu=", "=1"] {
            assert!(
                PodConfig::from_lookup(lookup(&[("ENGINE_POD_RESOURCE_LIMITS", bad)]), None)
                    .is_err()
            );
        }
    }

    fn with_policy(json: &str) -> Result<PodConfig> {
        PodConfig::from_lookup(lookup(&[("ENGINE_POD_TEMPLATE_POLICIES", json)]), None)
    }

    #[test]
    fn a_policy_limit_map_keeps_the_default_ephemeral_cap() {
        let cfg = with_policy(r#"{"Pod":{"resource_limits":{"cpu":"4","memory":"8Gi"}}}"#).unwrap();
        let spec = pod_template_for(&cfg).spec.unwrap();
        let limits = spec.containers[0]
            .resources
            .as_ref()
            .unwrap()
            .limits
            .clone()
            .unwrap();
        assert_eq!(limits["cpu"].0, "4");
        assert_eq!(limits["memory"].0, "8Gi");
        assert_eq!(limits["ephemeral-storage"].0, "40Gi");
        // A policy can still raise the cap itself.
        let cfg =
            with_policy(r#"{"Pod":{"resource_limits":{"ephemeral-storage":"80Gi"}}}"#).unwrap();
        let limits = pod_template_for(&cfg).spec.unwrap().containers[0]
            .resources
            .clone()
            .unwrap()
            .limits
            .unwrap();
        assert_eq!(limits["ephemeral-storage"].0, "80Gi");
        assert_eq!(limits["cpu"].0, "1");
    }

    fn work_volume_limits(spec: &PodSpec) -> Vec<(String, Option<String>)> {
        spec.volumes
            .as_ref()
            .unwrap()
            .iter()
            .filter(|v| v.name == "session-work" || v.name == PRIVATE_CACHE_VOLUME)
            .map(|v| {
                (
                    v.name.clone(),
                    v.empty_dir
                        .as_ref()
                        .unwrap()
                        .size_limit
                        .as_ref()
                        .map(|q| q.0.clone()),
                )
            })
            .collect()
    }

    fn ephemeral_limit(spec: &PodSpec) -> String {
        spec.containers[0]
            .resources
            .as_ref()
            .unwrap()
            .limits
            .as_ref()
            .unwrap()["ephemeral-storage"]
            .0
            .clone()
    }

    #[test]
    fn a_template_policy_raises_the_work_limit_and_the_pod_cap_with_it() {
        // WI-5564: a Rust template outgrows 30Gi; its policy raises the work
        // volumes and the pod-wide ephemeral cap by the same 50Gi.
        let cfg = with_policy(r#"{"Pod":{"work_size_limit":"80Gi"}}"#).unwrap();
        let spec = pod_template_for(&cfg).spec.unwrap();
        let work = work_volume_limits(&spec);
        assert_eq!(work.len(), 2, "{work:?}");
        assert!(
            work.iter().all(|(_, l)| l.as_deref() == Some("80Gi")),
            "{work:?}"
        );
        assert_eq!(ephemeral_limit(&spec), "92160Mi");
        // The policy's own ephemeral limit wins over the raise.
        let cfg = with_policy(
            r#"{"Pod":{"work_size_limit":"80Gi","resource_limits":{"ephemeral-storage":"100Gi"}}}"#,
        )
        .unwrap();
        assert_eq!(
            ephemeral_limit(&pod_template_for(&cfg).spec.unwrap()),
            "100Gi"
        );
        // Empty is unbounded and leaves the pod cap alone; lower never raises.
        let cfg = with_policy(r#"{"Pod":{"work_size_limit":""}}"#).unwrap();
        let spec = pod_template_for(&cfg).spec.unwrap();
        assert!(work_volume_limits(&spec).iter().all(|(_, l)| l.is_none()));
        assert_eq!(ephemeral_limit(&spec), "40Gi");
        let cfg = with_policy(r#"{"Pod":{"work_size_limit":"20Gi"}}"#).unwrap();
        let spec = pod_template_for(&cfg).spec.unwrap();
        assert!(work_volume_limits(&spec)
            .iter()
            .all(|(_, l)| l.as_deref() == Some("20Gi")));
        assert_eq!(ephemeral_limit(&spec), "40Gi");
        // No policy keeps the deployment's 30Gi.
        let spec = pod_template_for(&PodConfig::default()).spec.unwrap();
        assert!(work_volume_limits(&spec)
            .iter()
            .all(|(_, l)| l.as_deref() == Some("30Gi")));
    }

    #[test]
    fn a_template_work_limit_that_is_not_a_quantity_is_refused() {
        let e = with_policy(r#"{"Pod":{"work_size_limit":"lots"}}"#).unwrap_err();
        assert!(e.to_string().contains("work_size_limit"), "{e}");
    }

    #[test]
    fn the_session_container_checkpoints_graft_work_before_it_stops() {
        let spec = pod_template_for(&PodConfig::default()).spec.unwrap();
        let hook = spec.containers[0]
            .lifecycle
            .as_ref()
            .and_then(|l| l.pre_stop.as_ref())
            .and_then(|h| h.exec.as_ref())
            .and_then(|e| e.command.clone())
            .unwrap();
        assert_eq!(
            hook,
            vec![
                CHECKPOINT_COMMAND.to_string(),
                "--reason".into(),
                "pre-stop".into()
            ]
        );
        assert_eq!(
            spec.termination_grace_period_seconds,
            Some(CHECKPOINT_GRACE_SECONDS)
        );
        // The script's own graft calls (60s default) fit inside the grace.
        const { assert!(CHECKPOINT_GRACE_SECONDS > 60) };
    }

    #[test]
    fn seed_paths_are_normalised_absolute_and_allow_listed() {
        let seed = |p: &str| {
            PodConfig::from_lookup(lookup(&[("ENGINE_POD_CARGO_SEED_HOST_PATH", p)]), None)
        };
        assert!(seed("/srv/seeds/cargo").is_ok());
        assert!(seed("/srv/seeds/cargo/").is_ok());
        for bad in [
            "relative/dir",
            "/",
            "/srv/../etc",
            "/srv/./x",
            "/srv//x",
            "/etc/kubernetes",
            "/var/run/docker.sock",
            "/run/x",
            "/srv/../..",
            "/home/other",
            "/srvx/seed",
        ] {
            assert!(seed(bad).is_err(), "{bad} must be refused");
        }
        // A sensitive root stays refused even when an operator allows it.
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_PNPM_SEED_HOST_PATH", "/etc/x"),
                ("ENGINE_POD_SEED_ALLOWED_PREFIXES", "/etc"),
            ]),
            None,
        );
        assert!(cfg.is_err());
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_PNPM_SEED_HOST_PATH", "/home/seeds/pnpm"),
                ("ENGINE_POD_SEED_ALLOWED_PREFIXES", "/home/seeds"),
            ]),
            None,
        )
        .unwrap();
        let pod = pod_template_for(&cfg);
        let mounts = pod.spec.unwrap().containers[0]
            .volume_mounts
            .clone()
            .unwrap();
        let m = mounts.iter().find(|m| m.name == "pnpm-seed").unwrap();
        assert_eq!(m.read_only, Some(true));
        assert_eq!(m.recursive_read_only.as_deref(), Some("IfPossible"));
    }

    #[test]
    fn the_sccache_endpoint_refuses_userinfo_and_non_http() {
        let ep =
            |v: &str| PodConfig::from_lookup(lookup(&[("ENGINE_POD_SCCACHE_ENDPOINT", v)]), None);
        assert_eq!(
            ep("https://s3.example:9000")
                .unwrap()
                .sccache_endpoint
                .as_deref(),
            Some("https://s3.example:9000")
        );
        for bad in [
            "https://key:secret@s3.example",
            "https://key@s3.example",
            "ftp://s3.example",
            "not a url",
            "s3.example:9000",
        ] {
            assert!(ep(bad).is_err(), "{bad} must be refused");
        }
    }

    #[test]
    fn a_policy_that_excludes_the_cache_node_is_refused_at_config_time() {
        // nodeName (winrarhost1) wins over scheduling, so these could never run.
        for bad in [
            r#"{"Pod":{"node_selector":{"kubernetes.io/hostname":"other"}}}"#,
            r#"{"Pod":{"affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"kubernetes.io/hostname","operator":"In","values":["other"]}]}]}}}}}"#,
            r#"{"Pod":{"affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":{"nodeSelectorTerms":[{"matchExpressions":[{"key":"kubernetes.io/hostname","operator":"NotIn","values":["winrarhost1"]}]}]}}}}}"#,
        ] {
            let err = with_policy(bad).unwrap_err().to_string();
            assert!(err.contains("ENGINE_POD_CACHE_NODE"), "{err}");
        }
        // A matching or unrelated constraint is fine, as is any policy when
        // no node is pinned.
        assert!(with_policy(
            r#"{"Pod":{"node_selector":{"kubernetes.io/hostname":"winrarhost1"}}}"#
        )
        .is_ok());
        assert!(with_policy(r#"{"Pod":{"node_selector":{"disk":"ssd"}}}"#).is_ok());
        assert!(PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_NODE", ""),
                (
                    "ENGINE_POD_TEMPLATE_POLICIES",
                    r#"{"Pod":{"node_selector":{"kubernetes.io/hostname":"other"}}}"#
                ),
            ]),
            None
        )
        .is_ok());
    }

    #[test]
    fn empty_cache_names_leave_the_cache_out_of_the_pod() {
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_PVC", ""),
                ("ENGINE_POD_CACHE_NODE", ""),
                ("ENGINE_POD_CACHE_ENV_CONFIG_MAP", ""),
                ("ENGINE_POD_CACHE_SECRET", ""),
                ("ENGINE_POD_KACHE_CONFIG_MAP", ""),
                ("ENGINE_POD_IMAGE_PULL_SECRET", "pull"),
            ]),
            None,
        )
        .unwrap();
        let spec = pod_template_for(&cfg).spec.unwrap();
        // The private cache, the writable paths under the read-only root and
        // the bootstrap Secret are left: no shared claim.
        let volumes = spec.volumes.unwrap();
        assert_eq!(
            volumes
                .iter()
                .map(|volume| volume.name.as_str())
                .collect::<Vec<_>>(),
            [
                "session-cache",
                "session-home",
                "session-tmp",
                "session-work",
                "session-run",
                "bootstrap"
            ]
        );
        assert!(volumes
            .iter()
            .all(|volume| volume.persistent_volume_claim.is_none()));
        assert!(volumes[0].empty_dir.is_some());
        assert!(volumes.last().unwrap().secret.is_some());
        assert!(spec.node_name.is_none());
        let c = &spec.containers[0];
        assert!(c.env_from.as_ref().unwrap().is_empty());
        assert_eq!(c.volume_mounts.as_ref().unwrap().len(), 6);
        assert_eq!(spec.image_pull_secrets.unwrap()[0].name, "pull");
    }

    #[test]
    fn a_template_policy_overrides_resources_selector_and_adds_affinity() {
        let cfg = PodConfig::from_lookup(
            lookup(&[(
                "ENGINE_POD_TEMPLATE_POLICIES",
                r#"{"Pod":{"resource_requests":{"cpu":"2"},"resource_limits":{"cpu":"4","memory":"8Gi"},
                   "node_selector":{"disk":"nvme"},
                   "affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":
                     {"nodeSelectorTerms":[{"matchExpressions":[{"key":"k","operator":"Exists"}]}]}}}},
                   "Other":{"resource_limits":{"cpu":"9"}}}"#,
            )]),
            None,
        )
        .unwrap();
        let spec = pod_template_for(&cfg).spec.unwrap();
        let r = spec.containers[0].resources.clone().unwrap();
        let requests = r.requests.unwrap();
        assert_eq!(requests["cpu"].0, "2");
        assert_eq!(requests["memory"].0, "256Mi");
        assert_eq!(r.limits.unwrap()["memory"].0, "8Gi");
        assert_eq!(spec.node_selector.unwrap()["disk"], "nvme");
        assert!(spec.affinity.unwrap().node_affinity.is_some());
        // A template with no entry keeps the defaults.
        let d = PodConfig::default();
        let plain = PodConfig {
            template_policies: BTreeMap::new(),
            ..d.clone()
        };
        let spec = pod_template_for(&plain).spec.unwrap();
        assert!(spec.affinity.is_none());
        assert_eq!(
            spec.containers[0]
                .resources
                .clone()
                .unwrap()
                .limits
                .unwrap()["ephemeral-storage"]
                .0,
            "40Gi"
        );
    }

    #[test]
    fn node_preferences_exclusions_and_tolerations_reach_the_pod() {
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_NODE", ""),
                (
                    "ENGINE_POD_PREFERRED_NODES",
                    "winrarhost4:100, winrarhost1:50,winrarhost",
                ),
                ("ENGINE_POD_EXCLUDED_NODES", "winrarhost3"),
                (
                    "ENGINE_POD_TOLERATIONS",
                    r#"[{"key":"estate/dedicated","operator":"Exists","effect":"NoSchedule"}]"#,
                ),
                (
                    "ENGINE_POD_TEMPLATE_POLICIES",
                    r#"{"Pod":{"affinity":{"nodeAffinity":{"requiredDuringSchedulingIgnoredDuringExecution":
                      {"nodeSelectorTerms":[{"matchExpressions":[{"key":"k","operator":"Exists"}]}]}}}}}"#,
                ),
            ]),
            None,
        )
        .unwrap();
        let spec = pod_template_for(&cfg).spec.unwrap();
        assert!(spec.node_name.is_none());
        let n = spec.affinity.unwrap().node_affinity.unwrap();
        let pref = n
            .preferred_during_scheduling_ignored_during_execution
            .unwrap();
        let got: Vec<(i32, String)> = pref
            .iter()
            .map(|t| {
                let e = &t.preference.match_expressions.as_ref().unwrap()[0];
                assert_eq!(e.key, "kubernetes.io/hostname");
                assert_eq!(e.operator, "In");
                (t.weight, e.values.as_ref().unwrap()[0].clone())
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (100, "winrarhost4".to_string()),
                (50, "winrarhost1".to_string()),
                (1, "winrarhost".to_string())
            ]
        );
        // The template's own required term is kept and the exclusion ANDed in.
        let terms = n
            .required_during_scheduling_ignored_during_execution
            .unwrap()
            .node_selector_terms;
        assert_eq!(terms.len(), 1);
        let exprs = terms[0].match_expressions.as_ref().unwrap();
        assert_eq!(exprs[0].key, "k");
        assert_eq!(exprs[1].operator, "NotIn");
        assert_eq!(exprs[1].values.as_ref().unwrap(), &["winrarhost3"]);
        let tol = spec.tolerations.unwrap();
        assert_eq!(tol[0].key.as_deref(), Some("estate/dedicated"));
    }

    #[test]
    fn exclusions_alone_make_a_required_term_and_defaults_add_nothing() {
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_NODE", ""),
                ("ENGINE_POD_EXCLUDED_NODES", "a,b"),
            ]),
            None,
        )
        .unwrap();
        let spec = pod_template_for(&cfg).spec.unwrap();
        let req = spec
            .affinity
            .unwrap()
            .node_affinity
            .unwrap()
            .required_during_scheduling_ignored_during_execution
            .unwrap();
        assert_eq!(
            req.node_selector_terms[0]
                .match_expressions
                .as_ref()
                .unwrap()[0]
                .values
                .as_ref()
                .unwrap(),
            &["a", "b"]
        );
        assert!(spec.tolerations.is_none());
        let plain = pod_template_for(&PodConfig::default()).spec.unwrap();
        assert!(plain.affinity.is_none() && plain.tolerations.is_none());
        assert!(plain.node_selector.is_none());
    }

    #[test]
    fn a_deployment_node_selector_pins_every_pod() {
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_NODE", ""),
                (
                    "ENGINE_POD_NODE_SELECTOR",
                    "kubernetes.io/hostname=winrarhost4, estate/host=bench",
                ),
            ]),
            None,
        )
        .unwrap();
        let spec = pod_template_for(&cfg).spec.unwrap();
        assert!(spec.node_name.is_none());
        let selector = spec.node_selector.unwrap();
        assert_eq!(selector["kubernetes.io/hostname"], "winrarhost4");
        assert_eq!(selector["estate/host"], "bench");
        assert_eq!(selector.len(), 2);
    }

    #[test]
    fn a_template_policy_adds_to_the_deployment_node_selector() {
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_NODE", ""),
                ("ENGINE_POD_NODE_SELECTOR", "estate/host=bench"),
                (
                    "ENGINE_POD_TEMPLATE_POLICIES",
                    r#"{"Pod":{"node_selector":{"disk":"nvme"}}}"#,
                ),
            ]),
            None,
        )
        .unwrap();
        let selector = pod_template_for(&cfg).spec.unwrap().node_selector.unwrap();
        assert_eq!(selector["estate/host"], "bench");
        assert_eq!(selector["disk"], "nvme");
        assert_eq!(selector.len(), 2);
    }

    #[test]
    fn conflicting_deployment_placement_is_refused_at_config_time() {
        let err = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_NODE", ""),
                (
                    "ENGINE_POD_NODE_SELECTOR",
                    "kubernetes.io/hostname=winrarhost1",
                ),
                ("ENGINE_POD_EXCLUDED_NODES", "winrarhost1"),
            ]),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ENGINE_POD_EXCLUDED_NODES"), "{err}");

        let err = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_NODE", ""),
                ("ENGINE_POD_NODE_SELECTOR", "estate/host=bench"),
                (
                    "ENGINE_POD_TEMPLATE_POLICIES",
                    r#"{"Pod":{"node_selector":{"estate/host":"node-b"}}}"#,
                ),
            ]),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ENGINE_POD_NODE_SELECTOR"), "{err}");

        let err = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_NODE", ""),
                ("ENGINE_POD_EXCLUDED_NODES", "winrarhost2"),
                (
                    "ENGINE_POD_TEMPLATE_POLICIES",
                    r#"{"Pod":{"node_selector":{"kubernetes.io/hostname":"winrarhost2"}}}"#,
                ),
            ]),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ENGINE_POD_EXCLUDED_NODES"), "{err}");

        // The same key and value on both is agreement, not a conflict.
        assert!(PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CACHE_NODE", ""),
                ("ENGINE_POD_NODE_SELECTOR", "estate/host=bench"),
                (
                    "ENGINE_POD_TEMPLATE_POLICIES",
                    r#"{"Pod":{"node_selector":{"estate/host":"bench"}}}"#,
                ),
            ]),
            None,
        )
        .is_ok());
    }

    #[test]
    fn bad_node_placement_settings_are_refused() {
        for (name, bad) in [
            ("ENGINE_POD_PREFERRED_NODES", "n:0"),
            ("ENGINE_POD_PREFERRED_NODES", "n:101"),
            ("ENGINE_POD_PREFERRED_NODES", ":5"),
            ("ENGINE_POD_PREFERRED_NODES", "n:x"),
            ("ENGINE_POD_TOLERATIONS", "not json"),
            ("ENGINE_POD_NODE_SELECTOR", "no-equals"),
            ("ENGINE_POD_NODE_SELECTOR", "=winrarhost4"),
            ("ENGINE_POD_NODE_SELECTOR", "estate/host="),
            ("ENGINE_POD_NODE_SELECTOR", "a=1,a=2"),
            // Default cache node winrarhost1 is pinned by nodeName; a hostname
            // selector that disagrees can never schedule.
            (
                "ENGINE_POD_NODE_SELECTOR",
                "kubernetes.io/hostname=winrarhost4",
            ),
            // Default cache node winrarhost1 is pinned by nodeName.
            ("ENGINE_POD_EXCLUDED_NODES", "winrarhost1"),
        ] {
            assert!(
                PodConfig::from_lookup(lookup(&[(name, bad)]), None).is_err(),
                "{name}={bad}"
            );
        }
    }

    #[test]
    fn bad_template_policies_are_refused() {
        for bad in ["not json", r#"{"Pod":{"bogus":1}}"#] {
            assert!(
                PodConfig::from_lookup(lookup(&[("ENGINE_POD_TEMPLATE_POLICIES", bad)]), None)
                    .is_err()
            );
        }
    }

    #[test]
    fn host_seeds_and_sccache_are_off_by_default() {
        let spec = pod_template_for(&PodConfig::default()).spec.unwrap();
        assert!(spec.volumes.unwrap().iter().all(|v| v.host_path.is_none()));
        assert!(
            !cache_env(&pod_template_for(&PodConfig::default())).contains_key("SCCACHE_ENDPOINT")
        );
    }

    #[test]
    fn host_seeds_are_read_only_and_sccache_endpoint_is_passed() {
        let cfg = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_CARGO_SEED_HOST_PATH", "/srv/cargo"),
                ("ENGINE_POD_PNPM_SEED_HOST_PATH", "/srv/pnpm"),
                ("ENGINE_POD_SCCACHE_ENDPOINT", "https://s3.example/sccache"),
            ]),
            None,
        )
        .unwrap();
        let pod = pod_template_for(&cfg);
        // The WI-3242 guard accepts them: read-only mounts only.
        assert!(shared_writable_volumes(&pod).is_empty());
        let spec = pod.spec.as_ref().unwrap();
        let mounts = spec.containers[0].volume_mounts.as_ref().unwrap();
        for (name, path) in [("cargo-seed", "/srv/cargo"), ("pnpm-seed", "/srv/pnpm")] {
            let m = mounts.iter().find(|m| m.name == name).unwrap();
            assert_eq!(m.read_only, Some(true));
            assert!(m.mount_path.starts_with(SHARED_CACHE_DIR));
            let v = spec
                .volumes
                .as_ref()
                .unwrap()
                .iter()
                .find(|v| v.name == name)
                .unwrap();
            assert_eq!(v.host_path.as_ref().unwrap().path, path);
        }
        let env = cache_env(&pod);
        assert_eq!(env["SCCACHE_ENDPOINT"], "https://s3.example/sccache");
        assert_eq!(env["VOGT_CARGO_SEED_DIR"], "/cache-ro/cargo-seed");
        assert!(PodConfig::from_lookup(
            lookup(&[("ENGINE_POD_CARGO_SEED_HOST_PATH", "relative")]),
            None
        )
        .is_err());
    }

    // ---- WI-4715: the per-pod tailnet sidecar ----

    fn tailnet_cfg(policy: &str) -> PodConfig {
        PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_TAILNET", "1"),
                ("ENGINE_POD_TEMPLATE_POLICIES", policy),
            ]),
            None,
        )
        .unwrap()
    }

    const TAILNET_POLICY: &str = r#"{"Pod":{"tailnet":true}}"#;

    /// The pod as JSON, with the bootstrap Secret's random name part blanked.
    fn spec_json(pod: &Pod) -> serde_json::Value {
        let mut value = serde_json::to_value(pod).unwrap();
        for v in value["spec"]["volumes"].as_array_mut().unwrap() {
            if v["name"] == "bootstrap" {
                v["secret"]["secretName"] = "bootstrap".into();
            }
        }
        value
    }

    /// Captures what `tracing` writes while the guard lives (a current-thread
    /// test runtime keeps the whole create on this thread).
    #[derive(Clone, Default)]
    struct LogCapture(Arc<std::sync::Mutex<Vec<u8>>>);
    impl std::io::Write for LogCapture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
        type Writer = LogCapture;
        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }
    impl LogCapture {
        fn install(&self) -> tracing::subscriber::DefaultGuard {
            let guard = tracing::subscriber::set_default(
                tracing_subscriber::fmt()
                    .with_writer(self.clone())
                    .with_ansi(false)
                    .with_max_level(tracing::Level::TRACE)
                    .finish(),
            );
            // Another test thread may have cached a callsite's interest while
            // no subscriber wanted it; without this the capture can miss the
            // event when the suite runs in parallel.
            tracing::callsite::rebuild_interest_cache();
            guard
        }
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    fn tailnet_factory(
        cfg: &PodConfig,
        secret_posts: Vec<u16>,
        minter: Option<Arc<crate::session_tailnet::tests::FakeMinter>>,
    ) -> (PodBackendFactory, mock_create::Seen) {
        let (client, seen) = mock_create::client(secret_posts);
        let factory = PodBackendFactory::from_parts(Arc::new(cfg.clone()), client, None)
            .with_tailnet(minter.map(|m| m as Arc<dyn TailnetMinter>));
        (factory, seen)
    }

    fn mounts_volume(container: &Container, volume: &str) -> bool {
        container
            .volume_mounts
            .iter()
            .flatten()
            .any(|m| m.name == volume)
    }

    #[test]
    fn with_the_tailnet_flag_off_the_pod_spec_is_unchanged() {
        let plain = spec_json(&pod_template_for(&PodConfig::default()));
        // A template that opts in changes nothing while the flag is off.
        let opted = with_policy(TAILNET_POLICY).unwrap();
        assert!(opted.tailnet.is_none());
        assert_eq!(spec_json(&pod_template_for(&opted)), plain);
        // The flag alone changes nothing for a template that did not opt in.
        let flag_only = tailnet_cfg("{}");
        assert!(flag_only.tailnet.is_some());
        assert_eq!(spec_json(&pod_template_for(&flag_only)), plain);
        let other = tailnet_cfg(r#"{"Other":{"tailnet":true}}"#);
        assert_eq!(spec_json(&pod_template_for(&other)), plain);
    }

    #[test]
    fn an_opted_in_template_is_only_marked_until_the_engine_holds_a_key() {
        let cfg = tailnet_cfg(TAILNET_POLICY);
        let pod = pod_template_for(&cfg);
        assert!(crate::session_tailnet::requested(&pod));
        // No sidecar and no key volume in the template itself.
        let plain = pod_template_for(&PodConfig::default());
        assert_eq!(spec_json(&pod)["spec"], spec_json(&plain)["spec"]);
    }

    #[test]
    fn the_tailnet_flag_is_read_and_checked() {
        let cfg = tailnet_cfg("{}");
        let tailnet = cfg.tailnet.unwrap();
        assert_eq!(tailnet.image, "ghcr.io/tailscale/tailscale:v1.104.7");
        assert_eq!(tailnet.api_url, "https://api.tailscale.com");
        for off in ["", "0", "false"] {
            let cfg = PodConfig::from_lookup(lookup(&[("ENGINE_POD_TAILNET", off)]), None);
            assert!(cfg.unwrap().tailnet.is_none());
        }
        assert!(PodConfig::from_lookup(lookup(&[("ENGINE_POD_TAILNET", "yes")]), None).is_err());
        let plain_http = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_TAILNET", "1"),
                ("ENGINE_POD_TAILNET_API_URL", "http://127.0.0.1:9"),
            ]),
            None,
        );
        assert!(plain_http.is_err());
        let custom = PodConfig::from_lookup(
            lookup(&[
                ("ENGINE_POD_TAILNET", "true"),
                (
                    "ENGINE_POD_TAILNET_IMAGE",
                    "registry.local/tailscale:v1.104.7",
                ),
                ("ENGINE_POD_TAILNET_API_URL", "https://ts.example/"),
            ]),
            None,
        )
        .unwrap()
        .tailnet
        .unwrap();
        assert_eq!(custom.image, "registry.local/tailscale:v1.104.7");
        assert_eq!(custom.api_url, "https://ts.example");
        // The policy field is accepted (deny_unknown_fields would refuse it).
        assert!(with_policy(TAILNET_POLICY).unwrap().template_policies["Pod"].tailnet);
    }

    #[tokio::test]
    async fn a_minted_key_gives_the_pod_a_locked_down_sidecar_that_alone_mounts_it() {
        use crate::session_tailnet::tests::{FakeMinter, KEY, KEY_ID};
        let logs = LogCapture::default();
        let _guard = logs.install();
        let id = Uuid::new_v4();
        let cfg = tailnet_cfg(TAILNET_POLICY);
        let minter = FakeMinter::minting();
        let (factory, seen) = tailnet_factory(&cfg, vec![], Some(minter.clone()));
        factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .unwrap();
        assert_eq!(*minter.minted.lock().unwrap(), [id]);
        assert!(minter.revoked.lock().unwrap().is_empty());
        let seen = seen.lock().unwrap();
        let paths: Vec<_> = seen.iter().map(|(m, p, _)| format!("{m} {p}")).collect();
        assert_eq!(
            paths,
            [
                "POST /api/v1/namespaces/vogt-sessions/pods",
                "POST /api/v1/namespaces/vogt-sessions/secrets",
                "POST /api/v1/namespaces/vogt-sessions/secrets",
            ]
        );
        assert!(!seen[0].2.contains(KEY), "key in the pod spec");
        let pod: Pod = serde_json::from_str(&seen[0].2).unwrap();
        assert_eq!(
            pod.metadata.annotations.as_ref().unwrap()[crate::session_tailnet::TAILNET_ANNOTATION],
            "sidecar"
        );
        let spec = pod.spec.clone().unwrap();
        assert_ne!(
            spec.share_process_namespace,
            Some(true),
            "a shared process namespace would show the sidecar to the agent"
        );
        let inits = spec.init_containers.clone().unwrap();
        let sidecar = inits.last().unwrap();
        assert_eq!(sidecar.name, "tailnet");
        assert_eq!(
            sidecar.image.as_deref(),
            Some("ghcr.io/tailscale/tailscale:v1.104.7")
        );
        assert_eq!(
            sidecar.restart_policy.as_deref(),
            Some("Always"),
            "a native sidecar"
        );
        assert!(
            sidecar.startup_probe.is_none()
                && sidecar.readiness_probe.is_none()
                && sidecar.liveness_probe.is_none(),
            "the agent must never wait on the sidecar"
        );
        let sc = sidecar.security_context.as_ref().unwrap();
        assert_eq!(sc.run_as_user, Some(1001));
        assert_eq!(sc.run_as_non_root, Some(true));
        assert_eq!(sc.allow_privilege_escalation, Some(false));
        assert_eq!(sc.read_only_root_filesystem, Some(true));
        assert_eq!(
            sc.capabilities.as_ref().unwrap().drop.as_deref(),
            Some(&["ALL".to_string()][..])
        );
        assert!(sc.capabilities.as_ref().unwrap().add.is_none());
        let env: BTreeMap<_, _> = sidecar
            .env
            .iter()
            .flatten()
            .map(|e| (e.name.as_str(), e.value.clone().unwrap_or_default()))
            .collect();
        assert_eq!(env["TS_HOSTNAME"], format!("vs-{}", id.simple()));
        assert_eq!(env["TS_AUTH_ONCE"], "true");
        assert_eq!(env["TS_USERSPACE"], "true");
        assert_eq!(env["TS_SOCKS5_SERVER"], "127.0.0.1:1055");
        assert_eq!(env["TS_OUTBOUND_HTTP_PROXY_LISTEN"], "127.0.0.1:1056");
        assert!(
            sidecar.env.iter().flatten().all(|e| e.value_from.is_none()),
            "the key is a file, never an env value"
        );
        let script = sidecar.command.as_ref().unwrap().join(" ");
        assert!(script.contains("--tun=userspace-networking"), "{script}");
        assert!(script.contains("trap leave TERM"), "{script}");
        assert!(script.contains("logout"), "{script}");
        assert!(
            script.contains("--auth-key=\"file:$TS_AUTHKEY_FILE\""),
            "{script}"
        );
        // The key volume: the Secret the engine made, 0400, in the sidecar only.
        let volumes = spec.volumes.clone().unwrap();
        let key_volume = volumes.iter().find(|v| v.name == "tailnet-key").unwrap();
        let secret_volume = key_volume.secret.as_ref().unwrap();
        assert_eq!(secret_volume.default_mode, Some(0o400));
        assert!(mounts_volume(sidecar, "tailnet-key"));
        for other in spec.containers.iter().chain(&inits[..inits.len() - 1]) {
            assert!(
                !mounts_volume(other, "tailnet-key") && !mounts_volume(other, "tailnet-state"),
                "{} mounts the tailnet key or state",
                other.name
            );
        }
        // The agent learns only where the proxies are.
        let agent = &spec.containers[0];
        assert_eq!(agent.name, SESSION_CONTAINER);
        let secret_name = secret_volume.secret_name.clone().unwrap();
        let agent_json = serde_json::to_string(agent).unwrap();
        assert!(!agent_json.contains(&secret_name), "{agent_json}");
        assert!(!agent_json.contains(KEY));
        assert_eq!(
            env_value(&pod, "VOGT_TAILNET_SOCKS5").as_deref(),
            Some("127.0.0.1:1055")
        );
        // The Secret is the one the sidecar mounts, owned by the pod.
        let secret: Secret = serde_json::from_str(&seen[2].2).unwrap();
        assert_eq!(secret.metadata.name.as_deref(), Some(secret_name.as_str()));
        assert!(secret_name.starts_with(&format!("vogt-ts-{}-", id.simple())));
        assert_eq!(secret.metadata.owner_references.unwrap()[0].uid, "uid-pod");
        assert_eq!(secret.immutable, Some(true));
        assert_eq!(
            secret.metadata.labels.as_ref().unwrap()["vogt.kind"],
            "tailnet"
        );
        assert_eq!(secret.data.unwrap()["authkey"].0, KEY.as_bytes());
        // The audit log names the key by id, never by value.
        let text = logs.text();
        assert!(text.contains(KEY_ID), "{text}");
        assert!(!text.contains(KEY), "the key reached the log: {text}");
        assert!(!text.contains("s3cretTailnetKeyValue"), "{text}");
    }

    #[tokio::test]
    async fn a_failed_mint_starts_the_pod_without_the_sidecar_and_the_session_says_why() {
        use crate::session_tailnet::tests::FakeMinter;
        use std::io::Read;
        let logs = LogCapture::default();
        let _guard = logs.install();
        let id = Uuid::new_v4();
        let (_link, mut reader) = crate::agent_stream::global().register_pod(id);
        let cfg = tailnet_cfg(TAILNET_POLICY);
        let minter = FakeMinter::answering(Err(ApiError::Internal(
            "tailscale API refused the session key: HTTP 403".into(),
        )));
        let (factory, seen) = tailnet_factory(&cfg, vec![], Some(minter));
        factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .expect("a mint failure never stops the session");
        crate::agent_stream::global().forget_pod(id);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "the pod and its bootstrap Secret only");
        let pod: Pod = serde_json::from_str(&seen[0].2).unwrap();
        assert_eq!(
            pod.metadata.annotations.as_ref().unwrap()[crate::session_tailnet::TAILNET_ANNOTATION],
            "unavailable"
        );
        // Apart from the mark, the spec is the pre-feature one.
        let plain = pod_for(&PodConfig::default(), id);
        assert_eq!(spec_json(&pod)["spec"], spec_json(&plain)["spec"]);
        // The session's output records it.
        let mut buf = vec![0u8; 4096];
        let n = reader.read(&mut buf).unwrap();
        let note = String::from_utf8_lossy(&buf[..n]);
        assert!(note.contains("session tailnet unavailable"), "{note}");
        assert!(note.contains("HTTP 403"), "{note}");
        assert!(logs.text().contains("tailnet key unavailable"));
    }

    #[tokio::test]
    async fn without_an_oauth_secret_a_tailnet_pod_starts_without_the_sidecar() {
        let id = Uuid::new_v4();
        let cfg = tailnet_cfg(TAILNET_POLICY);
        let (factory, seen) = tailnet_factory(&cfg, vec![], None);
        factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let pod: Pod = serde_json::from_str(&seen[0].2).unwrap();
        assert!(crate::session_tailnet::secret_name_in(&pod).is_none());
        assert!(pod
            .spec
            .unwrap()
            .init_containers
            .unwrap()
            .iter()
            .all(|c| c.name != "tailnet"));
    }

    #[tokio::test]
    async fn a_failed_tailnet_secret_deletes_the_pod_and_revokes_the_key() {
        use crate::session_tailnet::tests::{FakeMinter, KEY, KEY_ID};
        let id = Uuid::new_v4();
        let cfg = tailnet_cfg(TAILNET_POLICY);
        let minter = FakeMinter::minting();
        // The bootstrap Secret is made; the tailnet Secret is refused.
        let (factory, seen) = tailnet_factory(&cfg, vec![201, 403], Some(minter.clone()));
        let err = factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .expect_err("a pod whose sidecar can never get its key is removed");
        assert!(!err.to_string().contains(KEY), "{err}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.last().unwrap().0, "DELETE");
        assert!(seen.last().unwrap().1.contains("/pods/"));
        assert_eq!(*minter.revoked.lock().unwrap(), [KEY_ID]);
    }

    #[tokio::test]
    async fn a_template_that_did_not_opt_in_never_mints() {
        use crate::session_tailnet::tests::FakeMinter;
        let id = Uuid::new_v4();
        let cfg = tailnet_cfg("{}");
        let minter = FakeMinter::minting();
        let (factory, seen) = tailnet_factory(&cfg, vec![], Some(minter.clone()));
        factory
            .create_resources(id, b"t", pod_for(&cfg, id))
            .await
            .unwrap();
        assert!(minter.minted.lock().unwrap().is_empty());
        assert_eq!(seen.lock().unwrap().len(), 2);
    }
}

#[cfg(test)]
mod creation_error_tests {
    use super::*;

    fn api(code: u16, message: &str) -> kube::Error {
        kube::Error::Api(Box::new(
            kube::core::Status::failure(message, "Forbidden").with_code(code),
        ))
    }

    #[test]
    fn a_quota_refusal_is_a_conflict_naming_the_quota() {
        let msg = "pods \"s\" is forbidden: exceeded quota: vogt-sessions, requested: limits.cpu=4, used: limits.cpu=32, limited: limits.cpu=32";
        match creation_error(api(403, msg)) {
            ApiError::Conflict(m) => {
                assert!(m.contains("vogt-sessions") && m.contains("limited: limits.cpu=32"));
            }
            other => panic!("expected Conflict, got {other:?}"),
        }
    }

    #[test]
    fn an_rbac_or_admission_refusal_is_internal_and_leaks_nothing() {
        let msg = "pods is forbidden: User \"system:serviceaccount:vogt-dev:engine\" cannot create resource \"pods\" in namespace \"vogt-dev\"";
        for code in [403, 422] {
            match creation_error(api(code, msg)) {
                ApiError::Internal(m) => {
                    assert!(
                        !m.contains("serviceaccount") && !m.contains("vogt-dev"),
                        "{m}"
                    );
                }
                other => panic!("expected Internal, got {other:?}"),
            }
        }
    }

    fn race() -> kube::Error {
        kube::Error::Api(Box::new(
            kube::core::Status::failure(
                "Operation cannot be fulfilled on resourcequotas \"vogt-sessions\": the object has been modified; please apply your changes to the latest version and try again",
                "Conflict",
            )
            .with_code(409),
        ))
    }

    #[test]
    fn a_quota_race_that_outlasts_the_retries_is_a_conflict() {
        // A Conflict fails session_start synchronously (WI-4232), so a
        // persistent race never leaves a podless session (WI-4287).
        match creation_error(race()) {
            ApiError::Conflict(m) => assert!(m.contains("resourcequotas"), "{m}"),
            other => panic!("expected Conflict, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_quota_race_on_the_first_create_is_retried_and_yields_the_pod() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let got = retry_quota_race(
            4,
            |_| Duration::ZERO,
            || {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async move {
                    if n == 0 {
                        Err(race())
                    } else {
                        Ok("pod")
                    }
                }
            },
        )
        .await;
        assert_eq!(got.unwrap(), "pod");
    }

    #[tokio::test]
    async fn a_persistent_quota_race_gives_up_after_the_attempts() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let got: std::result::Result<(), _> = retry_quota_race(
            4,
            |_| Duration::ZERO,
            || {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async { Err(race()) }
            },
        )
        .await;
        assert!(got.as_ref().is_err_and(is_quota_race));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn already_exists_and_other_errors_are_not_retried() {
        let calls = std::sync::atomic::AtomicU32::new(0);
        let got: std::result::Result<(), _> = retry_quota_race(
            4,
            |_| Duration::ZERO,
            || {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                async {
                    Err(kube::Error::Api(Box::new(
                        kube::core::Status::failure("pods \"s\" already exists", "AlreadyExists")
                            .with_code(409),
                    )))
                }
            },
        )
        .await;
        assert!(got.is_err());
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn other_api_errors_stay_internal() {
        assert!(matches!(
            creation_error(api(500, "boom")),
            ApiError::InternalSource { .. }
        ));
    }

    fn backend_sized(size: (u16, u16)) -> PodBackend {
        let id = Uuid::new_v4();
        let (link, _reader) = crate::agent_stream::global().register_pod(id);
        PodBackend::new(id, link, size)
    }

    /// `current_size()` is `(rows, cols)`; it feeds the engine's vt100 grid and
    /// the hibernation record (WI-4567).
    #[test]
    fn a_new_pod_backend_holds_its_size_within_bounds() {
        assert_eq!(backend_sized((0, 0)).current_size().unwrap(), (1, 1));
        assert_eq!(
            backend_sized((65535, 65535)).current_size().unwrap(),
            (crate::pty::MAX_PTY_ROWS, crate::pty::MAX_PTY_COLS)
        );
        assert_eq!(backend_sized((120, 40)).current_size().unwrap(), (40, 120));
    }

    #[test]
    fn a_pod_backend_resize_is_clamped_before_it_is_stored() {
        let backend = backend_sized((120, 40));
        // No agent is attached, so the frame send may fail; the stored size
        // is set first.
        let _ = backend.resize(0, 65535);
        assert_eq!(
            backend.current_size().unwrap(),
            (crate::pty::MAX_PTY_ROWS, 1)
        );
        let _ = backend.resize(100, 30);
        assert_eq!(backend.current_size().unwrap(), (30, 100));
    }
}
