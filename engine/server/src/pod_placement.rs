//! Pod placement for sessions (WI-5002): which node a pod-backed session runs
//! on, how big its pod is, and which opt-in capabilities it gets.
//!
//! Everything here is operator policy ([`PlacementPolicy`]): the node
//! allowlist, the resource profiles (`micro`, `small`, `medium`, `large`, and
//! `custom` with explicit sizes), the GPU nodes, the remote docker builder,
//! the hostPath allowlist and which projects or templates may use each
//! capability. The policy is seeded from `ENGINE_POD_PLACEMENT` (JSON),
//! overridden by what a person saved through `PUT /api/pod-placement/policy`,
//! and read on every start.
//!
//! A request with nothing in it is today's default pod, untouched. Anything
//! else is checked here before the pod exists and refused with a clear error;
//! only a person or an oversight session may ask (see
//! `SessionRegistry::check_parent_standing`).
//!
//! The capabilities never widen the pod's privilege: no privileged
//! container, no host Docker socket, no writable hostPath. `gpu` asks the
//! node's device plugin for one GPU (an extended resource), `docker` points
//! the session at the operator's rootless remote BuildKit builder, and
//! `host_path` mounts allowlisted node directories read-only.

use crate::error::ApiError;
use crate::pod_backend::PodConfig;
use k8s_openapi::api::core::v1::{EnvVar, HostPathVolumeSource, Node, Pod, Volume, VolumeMount};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use vogt_engine_contract::{EffectivePodPlacement, PodPlacementRequest};

type Result<T> = std::result::Result<T, ApiError>;

/// The capabilities a session may ask for.
pub const CAPABILITIES: [&str; 3] = ["gpu", "docker", "host_path"];
/// The profile that takes explicit sizes.
pub const CUSTOM: &str = "custom";
/// The pod annotation carrying the applied placement, so an adopted pod can
/// be read back.
pub const PLACEMENT_ANNOTATION: &str = "vogt.placement";

/// One resource size: CPU, memory and session-tmp, as Kubernetes quantities.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub cpu: String,
    pub memory: String,
    pub tmp: String,
}

impl Profile {
    fn new(cpu: &str, memory: &str, tmp: &str) -> Self {
        Self {
            cpu: cpu.into(),
            memory: memory.into(),
            tmp: tmp.into(),
        }
    }
}

/// The operator's placement policy. Every list starts empty, so out of the
/// box nothing but the default pod and the named profiles is allowed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlacementPolicy {
    /// Node hostnames (`kubernetes.io/hostname`) a session may be placed on.
    pub nodes: Vec<String>,
    /// Named resource profiles. `custom` is not a profile; it takes sizes.
    pub profiles: BTreeMap<String, Profile>,
    /// The most a `custom` request may ask for, per session. Unset, `custom`
    /// is bounded only by the node's free capacity.
    pub custom_max: Option<Profile>,
    /// Nodes with a GPU the `gpu` capability may use.
    pub gpu_nodes: Vec<String>,
    /// The extended resource the GPU device plugin advertises.
    pub gpu_resource: String,
    /// The rootless remote BuildKit builder (`tcp://host:port`) the `docker`
    /// capability points a session at. Unset refuses `docker`.
    pub docker_builder: Option<String>,
    /// Node directories a session may mount read-only (`host_path`).
    pub host_paths: Vec<String>,
    /// Which capabilities each project (`project:<repo>`) or template
    /// (`template:<name>`) is approved for. A capability neither is approved
    /// for is refused.
    pub approvals: BTreeMap<String, Vec<String>>,
}

impl Default for PlacementPolicy {
    fn default() -> Self {
        Self {
            nodes: Vec::new(),
            profiles: BTreeMap::from([
                ("micro".into(), Profile::new("1", "2Gi", "5Gi")),
                ("small".into(), Profile::new("2", "4Gi", "10Gi")),
                ("medium".into(), Profile::new("3", "6Gi", "20Gi")),
                ("large".into(), Profile::new("8", "16Gi", "40Gi")),
            ]),
            custom_max: None,
            gpu_nodes: Vec::new(),
            gpu_resource: "gpu.intel.com/i915".into(),
            docker_builder: None,
            host_paths: Vec::new(),
            approvals: BTreeMap::new(),
        }
    }
}

impl PlacementPolicy {
    /// Refuse a policy that could not be applied: bad quantities, a profile
    /// named `custom`, an unknown capability, a hostPath that is not an
    /// absolute, normal path or that sits under a sensitive root.
    pub fn validate(&self) -> std::result::Result<(), String> {
        for (name, p) in &self.profiles {
            if name == CUSTOM {
                return Err("profiles: `custom` is reserved for explicit sizes".into());
            }
            check_profile(&format!("profiles.{name}"), p)?;
        }
        if let Some(p) = &self.custom_max {
            check_profile("custom_max", p)?;
        }
        for (key, caps) in &self.approvals {
            if !(key.starts_with("project:") || key.starts_with("template:")) {
                return Err(format!(
                    "approvals: {key:?} must be project:<repo> or template:<name>"
                ));
            }
            if let Some(bad) = caps.iter().find(|c| !CAPABILITIES.contains(&c.as_str())) {
                return Err(format!(
                    "approvals.{key}: unknown capability {bad:?} (known: {})",
                    CAPABILITIES.join(", ")
                ));
            }
        }
        for path in &self.host_paths {
            check_host_path(path)?;
        }
        if let Some(b) = &self.docker_builder {
            if !(b.starts_with("tcp://") || b.starts_with("https://")) || b.contains(".sock") {
                return Err(format!(
                    "docker_builder {b:?} must be a tcp:// or https:// remote builder, \
                     never a socket"
                ));
            }
        }
        if self.gpu_resource.trim().is_empty() {
            return Err("gpu_resource must name the device plugin's resource".into());
        }
        Ok(())
    }
}

fn check_profile(what: &str, p: &Profile) -> std::result::Result<(), String> {
    millicores(&p.cpu).ok_or_else(|| format!("{what}.cpu {:?} is not a CPU quantity", p.cpu))?;
    bytes(&p.memory).ok_or_else(|| format!("{what}.memory {:?} is not a size", p.memory))?;
    bytes(&p.tmp).ok_or_else(|| format!("{what}.tmp {:?} is not a size", p.tmp))?;
    Ok(())
}

/// Roots no hostPath may be at, under, or above, whatever the allowlist
/// says: mounting a parent (`/var`, `/`) would expose the root inside it,
/// and read-only does not stop a program connecting to a socket there.
const SENSITIVE_ROOTS: [&str; 14] = [
    "/var/run",
    "/run",
    "/proc",
    "/sys",
    "/dev",
    "/etc",
    "/root",
    "/boot",
    "/var/lib/kubelet",
    "/var/lib/rancher",
    "/var/lib/docker",
    "/var/lib/containerd",
    "/var/lib/cni",
    "/var/log/pods",
];

/// Refuse a host path that is not a plain absolute path, that names a
/// container runtime, or that is at, under or an ancestor of a sensitive
/// root (`/` included). Checked for every allowlisted path when the policy
/// is set and for every requested path at start.
fn check_host_path(path: &str) -> std::result::Result<(), String> {
    check_host_path_lexically(path)?;
    // A symlink in the path could point anywhere: where the engine can see
    // the path, its real location must be the path itself. The node's own
    // filesystem is not visible from here, so the operator's allowlist must
    // name real directories; hostPath type `Directory` refuses a missing one.
    if let Ok(real) = std::fs::canonicalize(path) {
        if real.as_os_str() != path {
            return Err(format!(
                "host path {path:?} resolves through a symlink to {:?}; name the real directory",
                real.display()
            ));
        }
    }
    Ok(())
}

fn check_host_path_lexically(path: &str) -> std::result::Result<(), String> {
    if path == "/" {
        return Err("host path \"/\" is the node's root; it contains every sensitive root".into());
    }
    let normal = path.starts_with('/')
        && !path.ends_with('/')
        && path
            .split('/')
            .skip(1)
            .all(|c| !c.is_empty() && c != "." && c != "..");
    if !normal {
        return Err(format!(
            "host path {path:?} must be an absolute path with no `.`, `..`, `//` or trailing `/`"
        ));
    }
    if path.contains("docker.sock") || path.contains("containerd") {
        return Err(format!(
            "host path {path:?} would expose a container runtime"
        ));
    }
    if let Some(root) = SENSITIVE_ROOTS
        .iter()
        .find(|r| path == **r || path.starts_with(&format!("{r}/")))
    {
        return Err(format!(
            "host path {path:?} is under the sensitive root {root}"
        ));
    }
    if let Some(root) = SENSITIVE_ROOTS
        .iter()
        .find(|r| r.starts_with(&format!("{path}/")))
    {
        return Err(format!(
            "host path {path:?} contains the sensitive root {root}; allow a directory beside it instead"
        ));
    }
    Ok(())
}

/// CPU quantity in millicores: `8`, `1.5`, `500m`.
pub fn millicores(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let value = match raw.strip_suffix('m') {
        Some(m) => m.parse::<f64>().ok()?,
        None => raw.parse::<f64>().ok()? * 1000.0,
    };
    (value.is_finite() && value > 0.0).then(|| value.round() as u64)
}

/// A size quantity in bytes: `16Gi`, `500Mi`, `2G`, `1000`.
pub fn bytes(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let units: [(&str, f64); 10] = [
        ("Ki", 1024.0),
        ("Mi", 1024.0 * 1024.0),
        ("Gi", 1024.0 * 1024.0 * 1024.0),
        ("Ti", 1024.0 * 1024.0 * 1024.0 * 1024.0),
        ("k", 1e3),
        ("K", 1e3),
        ("M", 1e6),
        ("G", 1e9),
        ("T", 1e12),
        ("m", 1e-3),
    ];
    let (num, factor) = units
        .iter()
        .find_map(|(u, f)| raw.strip_suffix(u).map(|n| (n, *f)))
        .unwrap_or((raw, 1.0));
    let value = num.parse::<f64>().ok()? * factor;
    (value.is_finite() && value > 0.0).then_some(value as u64)
}

fn gib(b: u64) -> String {
    format!("{:.1}Gi", b as f64 / (1u64 << 30) as f64)
}

fn cores(m: u64) -> String {
    format!("{:.1}", m as f64 / 1000.0)
}

/// What a session's start is checked and placed with.
#[derive(Debug, Clone, Default)]
pub struct Context<'a> {
    /// The project's repository, for `project:<repo>` approvals.
    pub project: &'a str,
    /// The template name, for `template:<name>` approvals.
    pub template: &'a str,
}

/// A request turned into what the pod gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub effective: EffectivePodPlacement,
    /// `Some` for a `custom` request: the node and the CPU millicores and
    /// memory bytes the engine checks against the node's free capacity.
    pub capacity_check: Option<(String, u64, u64)>,
    /// The caller's stated audit of the node, for a `custom` request.
    pub audit: Option<String>,
    /// Whether the pod's requests are raised to its limits (`custom`).
    pub guaranteed: bool,
    pub gpu_resource: Option<String>,
    pub docker_builder: Option<String>,
}

/// Check `req` against `policy` and the deployment, and work out what the
/// pod gets. `None` is a default request: the pod is built exactly as today.
pub fn resolve(
    policy: &PlacementPolicy,
    cfg: &PodConfig,
    req: &PodPlacementRequest,
    ctx: &Context<'_>,
) -> Result<Option<Resolved>> {
    if req.is_default() {
        return Ok(None);
    }
    let bad = |m: String| Err(ApiError::BadRequest(m));
    let mut out = Resolved {
        effective: EffectivePodPlacement::default(),
        capacity_check: None,
        audit: None,
        guaranteed: false,
        gpu_resource: None,
        docker_builder: None,
    };
    if let Some(node) = &req.node {
        if !policy.nodes.iter().any(|n| n == node) {
            return bad(format!(
                "node {node:?} is not in the operator's placement allowlist (allowed: {})",
                list_or_none(&policy.nodes)
            ));
        }
        if cfg.excluded_nodes.iter().any(|n| n == node) {
            return bad(format!(
                "node {node:?} is excluded from session pods (ENGINE_POD_EXCLUDED_NODES)"
            ));
        }
        out.effective.node = Some(node.clone());
    }
    if let Some(r) = req.resources.as_ref().filter(|r| !r.is_empty()) {
        let Some(profile) = r.profile.as_deref() else {
            return bad(format!(
                "resources needs a profile ({} or custom)",
                policy
                    .profiles
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        let sizes = [&r.cpu, &r.memory, &r.tmp];
        let size = if profile == CUSTOM {
            let (Some(cpu), Some(memory), Some(tmp)) = (&r.cpu, &r.memory, &r.tmp) else {
                return bad("the custom profile needs explicit cpu, memory and tmp".into());
            };
            let Some(node) = &req.node else {
                return bad(
                    "the custom profile needs an explicit node, whose free capacity the \
                     caller has audited"
                        .into(),
                );
            };
            let audit = r.audit.as_deref().map(str::trim).unwrap_or_default();
            if audit.is_empty() {
                return bad(format!(
                    "the custom profile needs `audit`: what the caller checked of node \
                     {node:?}'s free capacity"
                ));
            }
            let m = millicores(cpu).ok_or_else(|| {
                ApiError::BadRequest(format!("cpu {cpu:?} is not a CPU quantity"))
            })?;
            let mem = bytes(memory)
                .ok_or_else(|| ApiError::BadRequest(format!("memory {memory:?} is not a size")))?;
            let t = bytes(tmp)
                .ok_or_else(|| ApiError::BadRequest(format!("tmp {tmp:?} is not a size")))?;
            if let Some(max) = &policy.custom_max {
                let over = [
                    ("cpu", m > millicores(&max.cpu).unwrap_or(0), cpu, &max.cpu),
                    (
                        "memory",
                        mem > bytes(&max.memory).unwrap_or(0),
                        memory,
                        &max.memory,
                    ),
                    ("tmp", t > bytes(&max.tmp).unwrap_or(0), tmp, &max.tmp),
                ];
                if let Some((what, _, asked, cap)) = over.iter().find(|o| o.1) {
                    return bad(format!(
                        "custom {what} {asked} is over the operator's per-session cap {cap}"
                    ));
                }
            }
            out.capacity_check = Some((node.clone(), m, mem));
            out.audit = Some(audit.to_string());
            out.guaranteed = true;
            Profile::new(cpu, memory, tmp)
        } else {
            if sizes.iter().any(|s| s.is_some()) {
                return bad(format!(
                    "explicit cpu, memory and tmp need profile=custom, not {profile:?}"
                ));
            }
            policy.profiles.get(profile).cloned().ok_or_else(|| {
                ApiError::BadRequest(format!(
                    "unknown resource profile {profile:?} (known: {}, custom)",
                    policy
                        .profiles
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?
        };
        out.effective.profile = Some(profile.to_string());
        out.effective.cpu = Some(size.cpu);
        out.effective.memory = Some(size.memory);
        out.effective.tmp = Some(size.tmp);
    }
    let mut caps: Vec<String> = Vec::new();
    for cap in &req.capabilities {
        if !CAPABILITIES.contains(&cap.as_str()) {
            return bad(format!(
                "unknown capability {cap:?} (known: {})",
                CAPABILITIES.join(", ")
            ));
        }
        let approved = [
            format!("project:{}", ctx.project),
            format!("template:{}", ctx.template),
        ]
        .iter()
        .any(|k| policy.approvals.get(k).is_some_and(|c| c.contains(cap)));
        if !approved {
            return Err(ApiError::Forbidden(format!(
                "capability {cap:?} is not approved by the operator for project {:?} or \
                 template {:?}",
                ctx.project, ctx.template
            )));
        }
        match cap.as_str() {
            "gpu" => {
                let Some(node) = &req.node else {
                    return bad("the gpu capability needs an explicit node with a GPU".into());
                };
                if !policy.gpu_nodes.contains(node) {
                    return bad(format!(
                        "node {node:?} is not a GPU node (GPU nodes: {})",
                        list_or_none(&policy.gpu_nodes)
                    ));
                }
                out.gpu_resource = Some(policy.gpu_resource.clone());
            }
            "docker" => {
                let Some(builder) = &policy.docker_builder else {
                    return bad("the docker capability needs the operator's remote builder \
                         (docker_builder), and none is configured"
                        .into());
                };
                out.docker_builder = Some(builder.clone());
            }
            _ => {}
        }
        if !caps.contains(cap) {
            caps.push(cap.clone());
        }
    }
    if !req.host_paths.is_empty() {
        if !caps.iter().any(|c| c == "host_path") {
            return bad("host_paths needs the host_path capability".into());
        }
        for path in &req.host_paths {
            check_host_path(path).map_err(ApiError::BadRequest)?;
            let allowed = policy
                .host_paths
                .iter()
                .any(|a| path == a || path.starts_with(&format!("{a}/")));
            if !allowed {
                return bad(format!(
                    "host path {path:?} is not in the operator's hostPath allowlist \
                     (allowed: {})",
                    list_or_none(&policy.host_paths)
                ));
            }
        }
        if req.node.is_none() {
            return bad("host_paths needs an explicit node: a host path is node-local".into());
        }
        out.effective.host_paths = req.host_paths.clone();
    } else if caps.iter().any(|c| c == "host_path") {
        return bad("the host_path capability needs at least one host_paths entry".into());
    }
    out.effective.capabilities = caps;
    Ok(Some(out))
}

fn list_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "none configured".into()
    } else {
        items.join(", ")
    }
}

/// Apply a resolved placement to a pod built by `pod_template`.
pub fn apply(pod: &mut Pod, cfg: &PodConfig, resolved: &Resolved) {
    let Some(spec) = pod.spec.as_mut() else {
        return;
    };
    let e = &resolved.effective;
    if let Some(node) = &e.node {
        // The scheduler places the pod, so its requests and the node's taints
        // are honoured; `nodeName` would skip both.
        spec.node_name = None;
        spec.node_selector
            .get_or_insert_with(BTreeMap::new)
            .insert("kubernetes.io/hostname".into(), node.clone());
        // The shared cache claim lives on the cache node only.
        if node != &cfg.cache_node {
            let shared = crate::pod_backend::SHARED_CACHE_VOLUME;
            if let Some(v) = spec.volumes.as_mut() {
                v.retain(|v| v.name != shared);
            }
            for c in spec
                .containers
                .iter_mut()
                .chain(spec.init_containers.iter_mut().flatten())
            {
                if let Some(m) = c.volume_mounts.as_mut() {
                    m.retain(|m| m.name != shared);
                }
            }
        }
    }
    if let Some(tmp) = &e.tmp {
        for v in spec.volumes.iter_mut().flatten() {
            if matches!(v.name.as_str(), "session-tmp" | "session-run") {
                if let Some(d) = v.empty_dir.as_mut() {
                    d.size_limit = Some(Quantity(tmp.clone()));
                }
            }
        }
    }
    let Some(container) = spec
        .containers
        .iter_mut()
        .find(|c| c.name == crate::pod_backend::SESSION_CONTAINER)
    else {
        return;
    };
    let resources = container.resources.get_or_insert_with(Default::default);
    let before = (
        resources
            .limits
            .as_ref()
            .and_then(|l| l.get("memory"))
            .and_then(|q| bytes(&q.0)),
        resources
            .limits
            .as_ref()
            .and_then(|l| l.get("cpu"))
            .and_then(|q| millicores(&q.0)),
    );
    if let (Some(cpu), Some(memory)) = (&e.cpu, &e.memory) {
        let limits = resources.limits.get_or_insert_with(BTreeMap::new);
        limits.insert("cpu".into(), Quantity(cpu.clone()));
        limits.insert("memory".into(), Quantity(memory.clone()));
        if let Some(tmp) = e.tmp.as_deref().and_then(bytes) {
            // Room for the larger tmp on top of what the pod already had.
            let default_tmp = cfg
                .tmp_size_limit
                .as_ref()
                .and_then(|q| bytes(&q.0))
                .unwrap_or(0);
            if let Some(eph) = limits.get("ephemeral-storage").and_then(|q| bytes(&q.0)) {
                if tmp > default_tmp {
                    let raised = eph + (tmp - default_tmp);
                    limits.insert(
                        "ephemeral-storage".into(),
                        Quantity(format!("{}Mi", raised >> 20)),
                    );
                }
            }
        }
        let requests = resources.requests.get_or_insert_with(BTreeMap::new);
        if resolved.guaranteed {
            requests.insert("cpu".into(), Quantity(cpu.clone()));
            requests.insert("memory".into(), Quantity(memory.clone()));
        } else {
            // A profile keeps the deployment's requests unless they exceed
            // the new limits, which Kubernetes refuses.
            let cap = |key: &str, limit: &str, parse: fn(&str) -> Option<u64>| {
                let over = requests
                    .get(key)
                    .and_then(|q| parse(&q.0))
                    .zip(parse(limit))
                    .is_some_and(|(r, l)| r > l);
                over.then(|| (key.to_string(), Quantity(limit.to_string())))
            };
            let fixes: Vec<_> = [cap("cpu", cpu, millicores), cap("memory", memory, bytes)]
                .into_iter()
                .flatten()
                .collect();
            requests.extend(fixes);
        }
    }
    if let Some(resource) = &resolved.gpu_resource {
        resources
            .limits
            .get_or_insert_with(BTreeMap::new)
            .insert(resource.clone(), Quantity("1".into()));
    }
    let after = (
        resources
            .limits
            .as_ref()
            .and_then(|l| l.get("memory"))
            .and_then(|q| bytes(&q.0)),
        resources
            .limits
            .as_ref()
            .and_then(|l| l.get("cpu"))
            .and_then(|q| millicores(&q.0)),
    );
    let env = container.env.get_or_insert_with(Vec::new);
    if after != before {
        crate::pod_backend::retune_tool_caps(
            env,
            (before.0, before.1.map(|m| m.div_ceil(1000))),
            (after.0, after.1.map(|m| m.div_ceil(1000))),
        );
    }
    if let Some(builder) = &resolved.docker_builder {
        for (name, value) in [
            ("BUILDKIT_HOST", builder.clone()),
            ("VOGT_DOCKER_BUILDER", builder.clone()),
        ] {
            env.retain(|v| v.name != name);
            env.push(EnvVar {
                name: name.into(),
                value: Some(value),
                ..Default::default()
            });
        }
    }
    for (i, path) in e.host_paths.iter().enumerate() {
        let name = format!("host-path-{i}");
        container
            .volume_mounts
            .get_or_insert_with(Vec::new)
            .push(VolumeMount {
                name: name.clone(),
                mount_path: path.clone(),
                read_only: Some(true),
                ..Default::default()
            });
        spec.volumes.get_or_insert_with(Vec::new).push(Volume {
            name,
            host_path: Some(HostPathVolumeSource {
                path: path.clone(),
                type_: Some("Directory".into()),
            }),
            ..Default::default()
        });
    }
    if let Ok(json) = serde_json::to_string(e) {
        pod.metadata
            .annotations
            .get_or_insert_with(BTreeMap::new)
            .insert(PLACEMENT_ANNOTATION.into(), json);
    }
}

/// Refuse a `custom` request that does not fit the node right now: its
/// allocatable CPU and memory minus the requests of every pod bound to it.
pub async fn check_node_capacity(
    client: kube::Client,
    node: &str,
    want_millicores: u64,
    want_bytes: u64,
) -> Result<()> {
    let nodes: kube::Api<Node> = kube::Api::all(client.clone());
    let n = nodes
        .get(node)
        .await
        .map_err(|e| ApiError::BadRequest(format!("node {node:?} could not be read: {e}")))?;
    let alloc = n.status.and_then(|s| s.allocatable).unwrap_or_default();
    let a_cpu = alloc.get("cpu").and_then(|q| millicores(&q.0)).unwrap_or(0);
    let a_mem = alloc.get("memory").and_then(|q| bytes(&q.0)).unwrap_or(0);
    let pods: kube::Api<Pod> = kube::Api::all(client);
    let lp = kube::api::ListParams::default().fields(&format!(
        "spec.nodeName={node},status.phase!=Succeeded,status.phase!=Failed"
    ));
    let listed = pods.list(&lp).await.map_err(|e| {
        ApiError::BadRequest(format!("pods on node {node:?} could not be listed: {e}"))
    })?;
    let (mut r_cpu, mut r_mem) = (0u64, 0u64);
    for p in listed.items {
        for c in p.spec.map(|s| s.containers).unwrap_or_default() {
            let req = c.resources.and_then(|r| r.requests).unwrap_or_default();
            r_cpu += req.get("cpu").and_then(|q| millicores(&q.0)).unwrap_or(0);
            r_mem += req.get("memory").and_then(|q| bytes(&q.0)).unwrap_or(0);
        }
    }
    fits(
        node,
        (a_cpu, a_mem),
        (r_cpu, r_mem),
        (want_millicores, want_bytes),
    )
}

/// The arithmetic of [`check_node_capacity`], with the numbers in the error.
pub fn fits(
    node: &str,
    allocatable: (u64, u64),
    requested: (u64, u64),
    want: (u64, u64),
) -> Result<()> {
    let free = (
        allocatable.0.saturating_sub(requested.0),
        allocatable.1.saturating_sub(requested.1),
    );
    if want.0 <= free.0 && want.1 <= free.1 {
        return Ok(());
    }
    Err(ApiError::Conflict(format!(
        "custom request does not fit node {node}: asks {} CPU and {}, free {} CPU and {} \
         (allocatable {} CPU and {} minus current requests {} CPU and {})",
        cores(want.0),
        gib(want.1),
        cores(free.0),
        gib(free.1),
        cores(allocatable.0),
        gib(allocatable.1),
        cores(requested.0),
        gib(requested.1),
    )))
}

/// The live policy: the boot policy with a person's saved overrides, read on
/// every start and changeable while the engine runs.
#[derive(Debug, Default)]
pub struct LivePlacement {
    policy: RwLock<PlacementPolicy>,
    path: OnceLock<PathBuf>,
}

impl LivePlacement {
    pub fn new(boot: PlacementPolicy) -> Self {
        Self {
            policy: RwLock::new(boot),
            path: OnceLock::new(),
        }
    }

    /// Where a change is saved; a saved policy already there replaces the
    /// boot one. A file that does not parse or validate is ignored, loudly.
    pub fn attach_file(&self, path: PathBuf) {
        if let Ok(body) = std::fs::read_to_string(&path) {
            match serde_json::from_str::<PlacementPolicy>(&body)
                .map_err(|e| e.to_string())
                .and_then(|p| p.validate().map(|()| p))
            {
                Ok(saved) => *self.policy.write() = saved,
                Err(e) => tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "ignoring the saved pod placement policy"
                ),
            }
        }
        let _ = self.path.set(path);
    }

    pub fn get(&self) -> PlacementPolicy {
        self.policy.read().clone()
    }

    /// Replace the policy. Returns the one it replaced.
    pub fn set(&self, next: PlacementPolicy) -> Result<PlacementPolicy> {
        next.validate().map_err(ApiError::BadRequest)?;
        if let Some(path) = self.path.get() {
            let body =
                serde_json::to_vec_pretty(&next).map_err(|e| ApiError::Internal(e.to_string()))?;
            let tmp = path.with_extension("json.tmp");
            std::fs::write(&tmp, body)
                .and_then(|()| std::fs::rename(&tmp, path))
                .map_err(|e| ApiError::Internal(format!("saving the placement policy: {e}")))?;
        }
        Ok(std::mem::replace(&mut *self.policy.write(), next))
    }
}

/// `GET /api/pod-placement/policy`: the live placement policy.
pub async fn get_policy(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<crate::app::AppState>>,
) -> Result<axum::Json<PlacementPolicy>> {
    Ok(axum::Json(state.sessions.pod_placement_policy()))
}

/// `PUT /api/pod-placement/policy`: replace the policy. A person only (or
/// the break-glass operator, or vogt-core relaying a person): oversight
/// sessions may use the policy, never change it.
pub async fn put_policy(
    axum::extract::State(state): axum::extract::State<std::sync::Arc<crate::app::AppState>>,
    identity: Option<axum::Extension<crate::auth::AuthorizedIdentity>>,
    axum::Json(body): axum::Json<PolicyChange>,
) -> Result<axum::Json<PlacementPolicy>> {
    let identity = identity.as_deref();
    if !crate::person_gate::is_person(identity, body.person) {
        tracing::warn!(
            target: "vogt::audit",
            event = "pod_placement.policy",
            outcome = "refused",
            caller = identity.map_or("-", |i| i.name.as_str()),
            "pod placement policy change refused"
        );
        return Err(ApiError::Forbidden(
            "only a person changes the pod placement policy".into(),
        ));
    }
    let before = state
        .sessions
        .set_pod_placement_policy(body.policy.clone())?;
    tracing::info!(
        target: "vogt::audit",
        event = "pod_placement.policy",
        outcome = "changed",
        caller = identity.map_or("-", |i| i.name.as_str()),
        before = %serde_json::to_string(&before).unwrap_or_default(),
        after = %serde_json::to_string(&body.policy).unwrap_or_default(),
        "pod placement policy changed"
    );
    Ok(axum::Json(body.policy))
}

/// The body of `PUT /api/pod-placement/policy`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyChange {
    pub policy: PlacementPolicy,
    /// Honoured only from a relaying credential (`person_gate::is_person`).
    #[serde(default)]
    pub person: Option<bool>,
}

/// Parse `ENGINE_POD_PLACEMENT` (a JSON [`PlacementPolicy`]; unset or empty
/// is the default).
pub fn policy_from_env(raw: Option<&str>) -> std::result::Result<PlacementPolicy, String> {
    let Some(raw) = raw.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(PlacementPolicy::default());
    };
    let p: PlacementPolicy =
        serde_json::from_str(raw).map_err(|e| format!("ENGINE_POD_PLACEMENT: {e}"))?;
    p.validate()
        .map_err(|e| format!("ENGINE_POD_PLACEMENT: {e}"))?;
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vogt_engine_contract::ResourceRequest;

    fn policy() -> PlacementPolicy {
        PlacementPolicy {
            nodes: vec!["nodeb".into(), "winrarhost4".into()],
            gpu_nodes: vec!["winrarhost4".into()],
            docker_builder: Some("tcp://buildkitd.vogt-builders:1234".into()),
            host_paths: vec!["/srv/media".into()],
            approvals: BTreeMap::from([(
                "project:org/ether".into(),
                vec!["gpu".into(), "docker".into(), "host_path".into()],
            )]),
            ..Default::default()
        }
    }

    fn ctx() -> Context<'static> {
        Context {
            project: "org/ether",
            template: "claude",
        }
    }

    fn req(node: Option<&str>, profile: Option<&str>) -> PodPlacementRequest {
        PodPlacementRequest {
            node: node.map(Into::into),
            resources: profile.map(|p| ResourceRequest {
                profile: Some(p.into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn err(r: Result<Option<Resolved>>) -> String {
        r.expect_err("refused").to_string()
    }

    #[test]
    fn a_default_request_changes_nothing() {
        let cfg = PodConfig::default();
        assert_eq!(
            resolve(&policy(), &cfg, &PodPlacementRequest::default(), &ctx()).unwrap(),
            None
        );
    }

    #[test]
    fn large_on_an_allowlisted_node_resolves_to_the_profile() {
        let cfg = PodConfig::default();
        let r = resolve(&policy(), &cfg, &req(Some("nodeb"), Some("large")), &ctx())
            .unwrap()
            .unwrap();
        assert_eq!(r.effective.node.as_deref(), Some("nodeb"));
        assert_eq!(r.effective.cpu.as_deref(), Some("8"));
        assert_eq!(r.effective.memory.as_deref(), Some("16Gi"));
        assert_eq!(r.effective.tmp.as_deref(), Some("40Gi"));
        assert!(r.capacity_check.is_none());
    }

    #[test]
    fn a_node_off_the_allowlist_is_refused() {
        let e = err(resolve(
            &policy(),
            &PodConfig::default(),
            &req(Some("rogue"), None),
            &ctx(),
        ));
        assert!(
            e.contains("not in the operator's placement allowlist"),
            "{e}"
        );
    }

    #[test]
    fn custom_needs_node_sizes_and_audit_and_respects_the_cap() {
        let cfg = PodConfig::default();
        let mut p = policy();
        let custom = |node: Option<&str>, audit: Option<&str>| PodPlacementRequest {
            node: node.map(Into::into),
            resources: Some(ResourceRequest {
                profile: Some("custom".into()),
                cpu: Some("12".into()),
                memory: Some("24Gi".into()),
                tmp: Some("30Gi".into()),
                audit: audit.map(Into::into),
            }),
            ..Default::default()
        };
        assert!(err(resolve(&p, &cfg, &custom(None, Some("x")), &ctx())).contains("explicit node"));
        assert!(err(resolve(&p, &cfg, &custom(Some("nodeb"), None), &ctx())).contains("audit"));
        let ok = resolve(
            &p,
            &cfg,
            &custom(Some("nodeb"), Some("16 cores free")),
            &ctx(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(ok.capacity_check, Some(("nodeb".into(), 12_000, 24 << 30)));
        assert_eq!(ok.audit.as_deref(), Some("16 cores free"));
        p.custom_max = Some(Profile::new("8", "32Gi", "40Gi"));
        let e = err(resolve(&p, &cfg, &custom(Some("nodeb"), Some("a")), &ctx()));
        assert!(e.contains("over the operator's per-session cap"), "{e}");
    }

    #[test]
    fn sizes_without_custom_and_unknown_profiles_are_refused() {
        let cfg = PodConfig::default();
        let mut r = req(None, Some("large"));
        r.resources.as_mut().unwrap().cpu = Some("4".into());
        assert!(err(resolve(&policy(), &cfg, &r, &ctx())).contains("profile=custom"));
        assert!(
            err(resolve(&policy(), &cfg, &req(None, Some("huge")), &ctx()))
                .contains("unknown resource profile")
        );
    }

    #[test]
    fn capabilities_need_approval_and_their_own_preconditions() {
        let cfg = PodConfig::default();
        let mut r = req(Some("nodeb"), None);
        r.capabilities = vec!["gpu".into()];
        assert!(err(resolve(&policy(), &cfg, &r, &ctx())).contains("not a GPU node"));
        let other = Context {
            project: "org/other",
            template: "claude",
        };
        r.node = Some("winrarhost4".into());
        assert!(err(resolve(&policy(), &cfg, &r, &other)).contains("not approved"));
        let ok = resolve(&policy(), &cfg, &r, &ctx()).unwrap().unwrap();
        assert_eq!(ok.gpu_resource.as_deref(), Some("gpu.intel.com/i915"));
        r.capabilities = vec!["host_path".into()];
        r.host_paths = vec!["/srv/other".into()];
        assert!(err(resolve(&policy(), &cfg, &r, &ctx())).contains("hostPath allowlist"));
        r.host_paths = vec!["/srv/media/../../etc".into()];
        assert!(err(resolve(&policy(), &cfg, &r, &ctx())).contains("no `.`"));
        let mut p = policy();
        p.docker_builder = None;
        r.capabilities = vec!["docker".into()];
        r.host_paths.clear();
        assert!(err(resolve(&p, &cfg, &r, &ctx())).contains("remote builder"));
    }

    #[test]
    fn parents_of_sensitive_roots_are_refused_in_the_policy_and_the_request() {
        for path in ["/", "/var", "/run", "/var/lib", "/usr/../var"] {
            let mut p = policy();
            p.host_paths = vec![path.into()];
            assert!(p.validate().is_err(), "policy allowed {path}");
            let mut r = req(Some("nodeb"), None);
            r.capabilities = vec!["host_path".into()];
            r.host_paths = vec![path.into()];
            assert!(
                resolve(&policy(), &PodConfig::default(), &r, &ctx()).is_err(),
                "request allowed {path}"
            );
        }
        // A sibling of a sensitive root stays allowed.
        assert!(check_host_path("/var/lib/media").is_ok());
        assert!(check_host_path("/srv/media").is_ok());
    }

    #[test]
    fn a_symlinked_parent_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("media");
        std::os::unix::fs::symlink("/var", &link).unwrap();
        let path = link.to_str().unwrap().to_string();
        let e = check_host_path(&path).unwrap_err();
        assert!(e.contains("symlink"), "{e}");
        let mut p = policy();
        p.host_paths = vec![path];
        assert!(p.validate().is_err());
    }

    #[test]
    fn the_policy_refuses_sockets_and_sensitive_paths() {
        let mut p = policy();
        p.host_paths = vec!["/var/run/docker.sock".into()];
        assert!(p.validate().is_err());
        p.host_paths = vec!["/etc".into()];
        assert!(p.validate().is_err());
        p.host_paths.clear();
        p.docker_builder = Some("unix:///var/run/docker.sock".into());
        assert!(p.validate().is_err());
        assert!(policy().validate().is_ok());
        assert!(PlacementPolicy::default().validate().is_ok());
    }

    #[test]
    fn capacity_refusal_carries_the_numbers() {
        assert!(fits(
            "nodeb",
            (20_000, 64 << 30),
            (4_000, 8 << 30),
            (8_000, 16 << 30)
        )
        .is_ok());
        let e = fits(
            "nodeb",
            (20_000, 64 << 30),
            (16_000, 8 << 30),
            (8_000, 16 << 30),
        )
        .unwrap_err()
        .to_string();
        assert!(
            e.contains("asks 8.0 CPU") && e.contains("free 4.0 CPU"),
            "{e}"
        );
    }

    #[test]
    fn applying_large_on_another_node_sets_limits_selector_and_drops_the_cache_claim() {
        let cfg = PodConfig::default();
        let r = resolve(&policy(), &cfg, &req(Some("nodeb"), Some("large")), &ctx())
            .unwrap()
            .unwrap();
        let mut pod = crate::pod_backend::test_pod(&cfg);
        apply(&mut pod, &cfg, &r);
        let spec = pod.spec.as_ref().unwrap();
        assert_eq!(spec.node_name, None);
        assert_eq!(
            spec.node_selector
                .as_ref()
                .unwrap()
                .get("kubernetes.io/hostname")
                .map(String::as_str),
            Some("nodeb")
        );
        assert!(!spec
            .volumes
            .iter()
            .flatten()
            .any(|v| v.name == crate::pod_backend::SHARED_CACHE_VOLUME));
        let c = &spec.containers[0];
        let limits = c.resources.as_ref().unwrap().limits.as_ref().unwrap();
        assert_eq!(limits["cpu"].0, "8");
        assert_eq!(limits["memory"].0, "16Gi");
        let tmp = spec
            .volumes
            .iter()
            .flatten()
            .find(|v| v.name == "session-tmp")
            .and_then(|v| v.empty_dir.as_ref())
            .and_then(|d| d.size_limit.clone());
        assert_eq!(tmp.map(|q| q.0).as_deref(), Some("40Gi"));
        assert!(crate::pod_backend::shared_writable_volumes(&pod).is_empty());
        assert!(pod
            .metadata
            .annotations
            .as_ref()
            .unwrap()
            .contains_key(PLACEMENT_ANNOTATION));
    }

    #[test]
    fn applying_host_paths_mounts_them_read_only_and_never_privileged() {
        let cfg = PodConfig::default();
        let mut r = req(Some("nodeb"), None);
        r.capabilities = vec!["host_path".into(), "docker".into()];
        r.host_paths = vec!["/srv/media".into()];
        let resolved = resolve(&policy(), &cfg, &r, &ctx()).unwrap().unwrap();
        let mut pod = crate::pod_backend::test_pod(&cfg);
        apply(&mut pod, &cfg, &resolved);
        assert!(crate::pod_backend::shared_writable_volumes(&pod).is_empty());
        let c = &pod.spec.as_ref().unwrap().containers[0];
        assert!(c.env.iter().flatten().any(|e| e.name == "BUILDKIT_HOST"
            && e.value.as_deref() == Some("tcp://buildkitd.vogt-builders:1234")));
        let sc = c.security_context.as_ref().unwrap();
        assert_ne!(sc.privileged, Some(true));
        assert_eq!(sc.allow_privilege_escalation, Some(false));
    }
}
