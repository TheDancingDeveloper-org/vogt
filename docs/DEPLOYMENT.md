# Deploying Vogt

## Kubernetes orchestrator (rust-2)

This is the implemented `rust-2` shape, not a released-main Kubernetes
promise. The [example manifest set](../deploy/examples/kubernetes/README.md)
provides namespaces, service accounts, RBAC, quota, priority, network policy,
PVC, configuration, Deployment and Service. Follow its preparation steps;
replace every `REPLACE_*` input before admission validation. This documentation
change is not a live deployment test.

The single-replica engine Deployment runs the merged engine/core/PWA image.
`VOGT_CORE_IMPL=rust` selects the Rust core; `python` remains the default.
Use Recreate with a single writable state volume. Persist both core stores
under `VOGT_DATA_DIR`, the configured engine `state_dir` (history, records,
screens and token bookkeeping), and Claude account directories. Configure
`ENGINE_AGENT_CLAUDE_ACCOUNTS` to paths on that PVC. Back up and restore-test
these together; never commit account bundles or refresh tokens. The engine
PVC is not a shared session workspace.

Session pods use Restricted Pod Security, ResourceQuota and a PriorityClass
chosen relative to other workloads. The engine Role grants only pod
create/get/list/delete and Secret create in the session namespace. No Secret
read, exec or attach permission is needed. Bootstrap Secrets have pod owner
references for garbage collection. The session ServiceAccount has no grants
or mounted API token. Read-only hostPath seeds require a separately reviewed
admission exception; the cache-free example needs none.

The example NetworkPolicy denies ingress and allows only DNS and the engine
initially. Add narrow egress for graft, providers, approved MCP servers and
package sources before starting a session. Verify your CNI enforces policy;
standard NetworkPolicy cannot filter HTTPS hostnames without an egress proxy.
Pods dial `ENGINE_POD_ENGINE_ENDPOINT`, not engine loopback. Prefer HTTPS;
the example explicitly opts into internal Service HTTP, which requires an
operator trust decision. Core-to-engine loopback inside the engine pod is a
separate path. Pin both engine and session images by digest at a compatible
revision and configure pull Secrets in each consuming namespace.

### Pod settings inventory

Source: `pod_backend.rs` and `config.rs`. `VOGT_ENGINE_POD_*` aliases are
accepted; `ENGINE_POD_*` wins. Explicitly disable unused cache defaults as
the example does: compiled defaults are not portable operator choices.

| Setting | Meaning |
|---|---|
| `ENGINE_POD_BACKENDS_ENABLED` | Enable pods; also select `ENGINE_SESSION_BACKEND=pod` or a pod template. |
| `ENGINE_POD_NAMESPACE` | Session namespace (default `vogt-sessions`). |
| `ENGINE_POD_IMAGE` | Session image; pin by digest. |
| `ENGINE_POD_SERVICE_ACCOUNT` | Session identity (default `vogt-session`). |
| `ENGINE_POD_ENGINE_ID` | Stable unique ownership label per engine deployment. |
| `ENGINE_POD_ENGINE_ENDPOINT` | Reachable engine URL; set explicitly instead of relying on agent-auth URL fallback. |
| `ENGINE_POD_ALLOW_INSECURE_ENDPOINT` | Opt into HTTP; default false. |
| `ENGINE_POD_IMAGE_PULL_SECRET` | Optional session-namespace pull Secret. |
| `ENGINE_SOURCE_GRAFT_REPO` | Repository to clone; choose explicitly. |
| `ENGINE_SOURCE_GRAFT_LINE` | Clone line; default `rust-2`. |
| `ENGINE_SOURCE_GRAFT_ENDPOINT` | Graft URL reachable from sessions. |
| `ENGINE_SOURCE_GRAFT_MINT` | Enable per-session graft minting (`1`); default off. |
| `ENGINE_SOURCE_GRAFT_TOKEN_FILE` | Shared-token fallback file on engine; prefer minting. |
| `ENGINE_POD_CLI` | Fallback CLI (default `codex`); agent templates select their CLI. |
| `ENGINE_POD_EXTRA_CA_FILE` | Additional CA path in the session image; ensure it exists there. |
| `ENGINE_POD_RESOURCE_REQUESTS` | Comma-separated quantities, e.g. `cpu=250m,memory=512Mi,ephemeral-storage=2Gi`. |
| `ENGINE_POD_RESOURCE_LIMITS` | Same format for limits; align with quota. |
| Derived tool caps (no variable) | From the pod's effective memory limit (default merged with the template policy) the engine sets `GRADLE_OPTS` (Gradle heap 28%, Kotlin daemon heap 17%), `JAVA_TOOL_OPTIONS=-Xmx` (10%), `CARGO_BUILD_JOBS` (15% at 512 MiB per job, at least 1, and at most the pod CPU limit's whole cores when one is known), `GOMAXPROCS` (1 per 3 GiB, at least 1, capped at the pod CPU limit's whole cores when known) and `GOMEMLIMIT` (60% of the pod memory limit split across `GOMAXPROCS`, at least 512 MiB per process). The 70% bound counts the JVM heaps and cargo jobs only; Gradle's `MaxMetaspaceSize=1G` and JVM native memory are not counted. Caps are derived only when they fit in 70% of the limit, about 3.4Gi and up (6Gi: 1 cargo job, Gradle 1720m, Kotlin 1044m, JVM 614m, Go `GOMAXPROCS=2` / `GOMEMLIMIT=1843MiB`; 8Gi: 2 cargo jobs, 2293m, 1392m, 819m, Go `2` / `2457MiB`). A smaller pod (including the 1Gi default), a missing limit, or one that does not parse (decimals such as `1.5Gi`, exponent forms, `E`/`P`/`Pi`/`Ei`, zero, overflow) keeps the fixed `GRADLE_OPTS` (4G Gradle, 3G Kotlin) and sets no others (the pod image still defaults `GOMAXPROCS=2`). A name already set for the pod (carried session env) is kept. A name supplied only through the cache ConfigMap or Secret is overridden, as pod env outranks `envFrom`. |
| `ENGINE_POD_PRIORITY_CLASS` | PriorityClass name; empty disables. |
| `ENGINE_POD_NODE_SELECTOR` | Comma-separated `KEY=VALUE` labels every session pod must carry; a hard placement constraint. |
| `ENGINE_POD_PREFERRED_NODES` | Comma-separated `NAME[:WEIGHT]`, weights 1–100. |
| `ENGINE_POD_EXCLUDED_NODES` | Comma-separated forbidden nodes, applied as required `kubernetes.io/hostname NotIn`. |
| `ENGINE_POD_TOLERATIONS` | JSON array of Kubernetes tolerations; `[]` tolerates nothing beyond the defaults. |
| `ENGINE_POD_TEMPLATE_POLICIES` | JSON map keyed by template: resource_requests, resource_limits, node_selector, affinity and active_deadline_seconds overrides. A policy node_selector adds keys to `ENGINE_POD_NODE_SELECTOR`, cannot change a value the deployment set, and cannot name a node `ENGINE_POD_EXCLUDED_NODES` forbids. |
| `ENGINE_POD_SESSION_DEADLINE_SECONDS` | `activeDeadlineSeconds` for every session pod, default 43200 (12 h); `0` leaves it unset. |
| `ENGINE_POD_TMP_SIZE_LIMIT` | `sizeLimit` on a session pod's home, `/tmp` and run-dir `emptyDir` volumes, a Kubernetes quantity such as `10Gi`, default `10Gi`. The kubelet evicts a session that writes past it. Empty leaves those volumes unbounded; a malformed value stops the engine at startup. |
| `ENGINE_POD_WORK_SIZE_LIMIT` | `sizeLimit` on the work tree, private tool cache and workspace tree `emptyDir` volumes, a Kubernetes quantity, default `30Gi` (build output such as a Rust `target/` needs the room). Keep it under the pod's `ephemeral-storage` limit (`40Gi` by default). The per-volume caps are guards and are not meant to sum under that limit; the pod-wide `ephemeral-storage` limit is the real ceiling. Empty leaves those volumes unbounded; a malformed value stops the engine at startup. A template policy's `work_size_limit` overrides it per template and raises the pod's `ephemeral-storage` limit to match (WI-5564, see `docs/ENGINE.md`). |
| `ENGINE_POD_CACHE_PVC` | Read-only seed claim; empty disables. Writable tool caches use private emptyDir. |
| `ENGINE_POD_CACHE_NODE` | Hard cache-node pin; empty allows normal scheduling. |
| `ENGINE_POD_CACHE_ENV_CONFIG_MAP` | Cache environment ConfigMap; empty disables. |
| `ENGINE_POD_CACHE_SECRET` | Cache environment Secret; empty disables. |
| `ENGINE_POD_KACHE_CONFIG_MAP` | Kache configuration mount; empty disables. |
| `ENGINE_POD_CACHE_PROVISIONER_URL` | Optional per-session cache credential provisioner. |
| `ENGINE_POD_CACHE_PROVISIONER_TOKEN_FILE` | Provisioner credential file on the engine. |
| `ENGINE_POD_CARGO_SEED_HOST_PATH` | Read-only Cargo host seed; admission and prefix validation apply. |
| `ENGINE_POD_PNPM_SEED_HOST_PATH` | Read-only pnpm host seed; same constraints. |
| `ENGINE_POD_SEED_ALLOWED_PREFIXES` | Comma-separated allowed host-seed prefixes. |
| `ENGINE_POD_SCCACHE_ENDPOINT` | Optional validated sccache endpoint. |
| `ENGINE_POD_WORKSPACE` | Opt in (`true`/`1`) to the read-only workspace tree in every session pod; off by default. |
| `ENGINE_POD_WORKSPACE_DIR` | Mount path of the tree, default `/home/vogt/Working`; must be under `/home/vogt`. The clone goes in `session/` beneath it. |
| `ENGINE_POD_WORKSPACE_SOURCE` | Required when the workspace is on: absolute path on the engine's filesystem to the installed tree it snapshots (the engine's `agent-workspace-config` `emptyDir`, e.g. `/home/sprooty/Working`). |
| `ENGINE_POD_WORKSPACE_REPO_URL` | With `ENGINE_POD_WORKSPACE_REFRESH=1`: where the refresh clones `agent-workspace-config` (`main`, depth 1) when the source has no clone because the engine's init container could not make one; unset, a missing clone stays missing until a restart. |
| `ENGINE_POD_WORKSPACE_REPO_SSH_COMMAND` | The `core.sshCommand` for that clone (the init container's 0600 deploy-key copy), kept in the clone's config for later fetches. |
| `ENGINE_POD_WORKSPACE_MAX_BYTES` | Cap on the uncompressed snapshot, default 64 MiB (hard maximum 512 MiB). |
| `ENGINE_POD_TAILNET` | Opt in (`true`/`1`) to a per-pod tailnet node for templates whose `ENGINE_POD_TEMPLATE_POLICIES` entry sets `"tailnet": true` (WI-4713/WI-4715); off by default, and with it off the pod spec is unchanged. The engine mints each pod a single-use, ephemeral, preauthorized `tag:vogt-session` auth key (600 s expiry, described `vogt <session-id>`) into a pod-owned Secret mounted only in a native `tailnet` sidecar (userspace `tailscaled`, uid 1001, no capabilities, read-only root, node `vs-<id>`, SOCKS5 `127.0.0.1:1055`, HTTP proxy `127.0.0.1:1056`, no probes, logs out on TERM). A failed mint starts the pod without the sidecar and the session output says why. Native sidecars need Kubernetes 1.29 or later. |
| `ENGINE_POD_TAILNET_IMAGE` | The sidecar image, default `ghcr.io/tailscale/tailscale:v1.104.7`. |
| `ENGINE_POD_TAILNET_API_URL` | The Tailscale API, default `https://api.tailscale.com`; must be https unless `ENGINE_POD_ALLOW_INSECURE_ENDPOINT=true`. |
| `TAILSCALE_VOGT_SESSION_OAUTH_SECRET` | The engine's Tailscale OAuth client secret (`auth_keys` scope, owner of `tag:vogt-session`), in the engine's environment only; never logged, put in argv or given to a pod. `TAILSCALE_VOGT_SESSION_OAUTH_CLIENT_ID` is optional (Tailscale identifies the client by its secret). |
| `ENGINE_POD_SALVAGE` | On unless `0`/`false`: before an explicit stop or hibernation deletes a pod, archive its uncommitted work under `state_dir/pod-salvage/`. Never lands or pushes. |
| `ENGINE_POD_SALVAGE_KEEP` | Archives kept per session, default 5; older ones are pruned. |
| `ENGINE_POD_SALVAGE_MAX_BYTES` | Cap across one session's archives, default 128 MiB; the oldest go first. |
| `ENGINE_POD_PERSIST_MEMORY` | Off by default: Claude project memory is written back and restored at launch, keyed by project, under `state_dir/pod-memory/`. |

The `ENGINE_SOURCE_GRAFT_*` names are the graft source provider's; the older
`ENGINE_POD_GRAFT_*` and `ENGINE_GRAFT_MINT_TOKEN_FILE` names are read as
aliases for one release, with a deprecation warning.

`ENGINE_SOURCE_GRAFT_MINT_TOKEN_FILE` and `ENGINE_SOURCE_GRAFT_MINT=1` are both
needed for per-session graft minting; mount the token only in the engine.
Minting stays off until the flag is set, so existing pod sessions keep their
current authentication. See [session pod boot](ENGINE.md#session-pod-boot)
for bootstrap, revocation and account write-back. The workspace tree
(`ENGINE_POD_WORKSPACE`, WI-3373/WI-3374) is read-only, pod-local and
snapshotted at boot from the engine's own installed tree through an
authenticated engine route (WI-4127); it is workspace configuration, not
session persistence, and no repository credential reaches a session pod.
Cache seeds (WI-3164/WI-3354) are not shared writable homes or workspace
persistence.

An engine restart re-adopts surviving pod sessions when their record and kept
stream credential are on the state volume (WI-3205). Startup, shutdown and the
reconciler never delete a session pod: a pod that cannot be adopted is
reported and left running. Deletion belongs to the session's own teardown —
an explicit stop or hibernate, or an agent that has already exited.
Keep `state_dir` on a persistent volume, or re-adoption has no records to
restore. Hibernation flushes account/transcript state before teardown; wake
starts a fresh clone. An explicit stop and a hibernation also salvage the
checkout's uncommitted work into `state_dir/pod-salvage/`; that archive is
the safety net, not a substitute for landing: `g land`/commit as you go, and
treat the salvage as recovery material. Account write-back is not a backup of
unlanded files.

**Reported pods are never auto-removed.** This includes a pod whose session
finished while the engine was not watching, and one an engine restart could
not adopt. Reporting is deliberate: the pod may still hold unlanded work, and
only the session's own teardown may remove it. To clear one, list this
engine's pods and delete the one you have checked:

```bash
kubectl -n <namespace> get pods -l vogt.session -L vogt.engine
kubectl -n <namespace> delete pod <pod-name>
```

Deleting the pod also lets the cluster's garbage collector remove its
per-pod Secret and workspace volume. Check the session first if its agent may
have left uncommitted work in the clone; a reported pod is evidence, not
garbage.

Compose still supports local sessions on this line. What single-host Compose
runs after removal of that backend remains open (roadmap §6); this chapter
does not silently require all Compose operators to install Kubernetes.

How to run the published Vogt stack somewhere that is not your laptop: what
the images are, what must be configured before the stack starts, how to put
it behind TLS, and how to keep the data safe across upgrades.

This is the operator's document. [`GETTING_STARTED.md`](GETTING_STARTED.md)
covers a first local run; [`CONFIG.md`](CONFIG.md) is the generated reference
for every core setting; [`ENGINE.md`](ENGINE.md) is the session engine in
full; [`CUSTOMISATION.md`](CUSTOMISATION.md) is how to layer your own tools
and integrations onto the published image.

## 1. What you are deploying

Vogt ships as one stack: the `vogt-stack` image plus the `vogt-voice`
sidecar, released as a pair and run by one Compose file,
[`deploy/stack.compose.yml`](../deploy/stack.compose.yml).

- **`ghcr.io/thedancingdeveloper-org/vogt-stack`** carries the Python core,
  the Rust session engine, the Solid PWA and the `claude` and `codex` agent
  CLIs. It publishes one port, 8910. Inside the container the engine is the
  front door and the core listens on loopback only:

  ```
  vogt-engine  (:8910, published)
    ├── /               the PWA
    ├── /api/...        sessions, terminals, files, git, agent tasks, push
    ├── /api/vogt/...   proxied to the core, the caller's bearer forwarded
    ├── /mcp            proxied to the core
    ├── /api/auth/login, /api/install/...   proxied untouched; the core self-gates
    └── /healthz, /readyz
  vogt-core serve   (:8000, loopback inside the container, never published)
    ├── /api/...        REST (OpenAPI at /openapi.json)
    ├── /mcp            MCP streamable HTTP transport
    └── /health/live, /health/ready, /version
  ```

- **`ghcr.io/thedancingdeveloper-org/vogt-voice`** is the speech sidecar:
  native Whisper and Piper with a small baked model set, reached by the engine
  over the Compose network as `http://voice:8000/v1`. It is never published to
  the host, holds no data, and is versioned in lockstep with the stack. It is
  on by default (`COMPOSE_PROFILES=voice`).

The engine is not optional: it is the only way in. The core image,
`ghcr.io/thedancingdeveloper-org/vogt:0.7.22`, is also published at every
release because the stack image is built from it by digest and the release
manifest records both — it is a build input, not a deployment target.
`deploy/vogt.compose.yml` and `deploy/engine.overlay.yml` run a core and an
engine from a checkout for contributors; they are not a deployment.

**What the image is.** The stack image is a development pod, deliberately: an
agent session needs a machine, so it carries a writable home, a fixed
`sprooty` user (uid 1000), passwordless `sudo`, an SSH server, a Docker CLI
for a socket you may choose to mount, and the agent CLIs. It cannot run
`read_only` and does not drop capabilities. Treat it as you would a dev box:
keep the port on loopback or a private network, put something that terminates
TLS in front of it (§4), and give it only the mounts and credentials its
sessions need. [`SECURITY.md`](../SECURITY.md) describes the security model
this implies.

## 2. Quick start

```console
git clone https://github.com/TheDancingDeveloper-org/vogt
cd vogt
cp deploy/stack.env.example deploy/.env
$EDITOR deploy/.env                    # optional: port, bind, a break-glass token
openssl rand -hex 32 > deploy/vogt-core-token
docker compose -f deploy/stack.compose.yml up -d --wait
curl -fsS http://127.0.0.1:8910/readyz
```

There is no `--build`: the image already carries everything. One secret is
required and one is optional, and they are different shapes on purpose:

- **`deploy/vogt-core-token`** is the **stack secret**, a *file* mounted as
  a Compose secret that both halves read and nobody else ever holds. The
  core adopts it at `init` as the actor and scopes named in `.env` and calls
  the engine with it to start sessions; the engine recognises it as the
  core's own identity, follows the core's event feed with it, and lends it
  to the break-glass token below. That is the whole first-boot bootstrap.
  Put a new value in the file and the next boot adopts it and revokes the
  old one. Left empty, the two halves have no credential for each other —
  the core cannot start sessions and the engine cannot follow events — while
  people can still sign in.
- **`ENGINE_TOKEN`** (in `deploy/.env`) is optional: a static **break-glass**
  credential for the engine, at least 16 characters, with full capability
  and no actor of its own — its Vogt calls are attributed to the stack
  secret's actor. Nothing a person or an agent presents day to day is set
  here: people sign in with a password and agents hold API tokens, both
  checked by the core. Set it only for a way in that does not depend on
  the core; leave it empty and every credential is a core token.

`up -d --wait` blocks until the health checks pass: the engine's `/readyz`,
and with voice on, the sidecar's `/health` (which reports `starting` until
its models load). `/readyz` reports the core's state but deliberately stays
ready when the core is absent — restarting the container would not revive a
core and would kill every live terminal — so read its body, not just the
status. Then open `http://localhost:8910/`: the first-run wizard asks for
your name, a username and a password, creates your `admin` login and signs
you in. The wizard stays open until the first *person* has a login: the
stack secret is bound to an agent actor and does not count, so supplying it
before `up` no longer closes the wizard (releases up to v0.7.7 did, #903).
`GET /api/install/status` says which: `{"install_mode": true}` while the
wizard is offered. Once closed it stays closed — the store latches it, and
an upgrade from v0.7.7 or earlier latches any store that already held a
token, so a running instance operated only through `ENGINE_TOKEN` is never
reopened. If it answers `false` with nobody able to sign in — such an
upgraded instance, or `VOGT_INSTALL_BOOTSTRAP_ENABLED=false` — create the
first operator in the container instead; it prompts for the password:

```console
docker compose -f deploy/stack.compose.yml exec vogt \
  vogt user create --username <name> --scopes admin --reason "Create first operator"
```

The wizard is an unauthenticated door until it closes, so on a stack
published beyond loopback (§4) either finish it before opening the port up,
or set `VOGT_INSTALL_BOOTSTRAP_ENABLED=false` in an overlay and use the
command above. Later people are added with `vogt user create` and agents
get API tokens from `vogt token issue`, both run inside the container (§3).
[`USER_GUIDE.md`](USER_GUIDE.md) is the tour from there.

Three named volumes — `vogt-data`, `engine-home` and `engine-agent-clis`
(§5) — survive `down`; do not add `--volumes` unless you mean to erase the
instance.

## 3. Configuration

Everything an operator chooses lives in `deploy/.env`, read by
`deploy/stack.compose.yml`. The keys that matter:

| Variable | Required | Default | Meaning |
|---|---|---|---|
| `ENGINE_TOKEN` | no | — | An optional static break-glass token for the engine, ≥16 characters: full capability, no actor of its own. Unset, every credential is a core token checked by the core. |
| `ENGINE_BIND` | no | `127.0.0.1` | Host interface the port is published on. Loopback until you mean to expose it. |
| `ENGINE_PORT` | no | `8910` | Host port the container's 8910 is published on. |
| `ENGINE_PUBLIC_URL` | no | — | The URL clients reach the stack at. Set it once there is a stable one (§4). |
| `ENGINE_AGENT_AUTH_PUBLIC_URL` | no | — | HTTPS origin used by pod sessions for the agent-auth broker and Vogt MCP, for example `https://192.168.1.75:18197`. It must have no path, query, fragment, or credentials; local sessions keep loopback. |
| `ENGINE_CADASTRE_MCP_URL` | no | unset | HTTPS origin for the Cadastre MCP server used by pod sessions. It must have no path, query, fragment, or credentials; unset omits Cadastre rather than handing pods the tailnet-only default. Pods authenticate with `CADASTRE_HTTP_TOKEN`, so the agent-auth manifest must declare it (any policy, `ondemand` included) or the entry is omitted. (`ENGINE_AGENT_AUTH_CADASTRE_MCP_URL` remains accepted as a compatibility alias.) |
| `ENGINE_VOGT_PROD_MCP_URL` | no | unset | HTTPS origin of a second Vogt that sessions reach as the `vogt-prod` MCP server (WI-4289; `docs/ENGINE.md` §4). `VOGT_PROD_MCP_URL` (the full `/mcp` endpoint, also what host sessions read) is accepted in its place. Pods get the entry only while the agent-auth manifest declares `VOGT_PROD_TOKEN` (normally `ondemand`) or the session holds a grant for it. |
| `ENGINE_LANE` | no | unset | The lane this engine serves, e.g. `dev` or `prod` (WI-4489). On `dev` the engine never hands out `vogt-prod`: the URL above is ignored and the broker refuses `VOGT_PROD_TOKEN`. |
| `ENGINE_ALLOW_DEV_PROD_BRIDGE` | no | `0` | Set to `1` to let a `dev` lane keep the `vogt-prod` bridge (WI-4601): the URL is kept and `VOGT_PROD_TOKEN` is brokered to oversight and full-set sessions, never workers. The engine logs a startup warning while it is active. Security: a dev session holding the bridge token can act on production with its scopes, so keep the token narrow and short-lived and leave this off unless the bridge is needed (`docs/ENGINE.md` §4). No effect on other lanes. |
| `VOGT_STACK_IMAGE` | no | `ghcr.io/thedancingdeveloper-org/vogt-stack:0.7.22` | The image to run. Pin a digest (§6). |
| `VOGT_VOICE_IMAGE` | no | `ghcr.io/thedancingdeveloper-org/vogt-voice:0.7.22` | The sidecar. Pin the same release as the stack. |
| `COMPOSE_PROFILES` | no | `voice` | Clear it to run without the sidecar; the voice controls stay present but inert. |
| `VOGT_BOOTSTRAP_CORE_TOKEN_ACTOR` | no | `agent:engine` | Who the adopted stack secret acts as — and therefore whom a break-glass token's Vogt calls are attributed to. |
| `VOGT_BOOTSTRAP_CORE_TOKEN_SCOPES` | no | `read,work.write,project.write` | What it may do. Everything in the pod can read the file, so this is the blast radius. |
| `VOGT_HOOKS_REQUIRED` | no | `false` | Whether a missing lifecycle hook bundle is fatal. |
| `ENGINE_FCM_SERVICE_ACCOUNT_FILE` | no | — | Set to `/run/secrets/fcm_service_account` after placing `deploy/fcm-service-account.json` to enable native push. Web push needs nothing. |
| `ENGINE_AGENT_CLAUDE_SETTINGS` | no | the image's policy | The driven-session permission policy given to every engine-launched Claude session: a Claude Code settings file whose `autoMode` lists start with `"$defaults"`. Name your own to list the repositories agents may merge their own green PRs in, and your estate's secret stores, deploy targets and sensitive hosts. `off` turns it off ([`ENGINE.md`, "Permission posture"](ENGINE.md#permission-posture)). |
| `ENGINE_AGENT_CREDENTIAL_MAX_LIFETIME_SECS` | no | `32400` (9 h) | How far ahead of the engine's clock a credentials file written back from a pod may put its `expiresAt`. Claude issues eight-hour access tokens, so the default is that plus an hour of slack. A write-back past the ceiling, or without a parseable access token, refresh token and expiry, is refused and audited; without the ceiling one session could set a far-future expiry and lock every pod on the account out of a genuine refresh. |
| `ENGINE_AGENT_AUTH_SECRETS_FILE` | no | none | A manifest file, in the `ENGINE_AGENT_AUTH_SECRETS` line grammar, re-read at every session launch and broker call. Its lines add to the stack's manifest, so a new secret reaches the next session with no restart. Keep it on a mount the stack does not recreate ([`ENGINE.md` §9](ENGINE.md)). |
| `ENGINE_LLM_PROVIDERS_FILE` | no | none | The LLM provider registry (TOML `[[provider]]` tables), re-read at every launch. Each provider's key is resolved into the session, and a Codex session, host or pod, gets its `model_providers` table, so a provider is added or removed with no restart ([`ENGINE.md` §9](ENGINE.md)). |
| `ENGINE_LLM_MODEL_ALLOWLIST` | no | none | Models a Codex or Claude session may request beyond the ones the provider registry's `models` lists name (comma- or space-separated). The registry is the known-model source; a requested model no entry lists is refused with `400` and code `unknown_model` before a pod is created. Use this for a provider that serves a model without listing it, or a template whose models live outside the registry. |
| `ENGINE_CODEX_TRANSCRIPT_ROOT` | no | parent of `VOGT_SESSION_TRANSCRIPT_ROOTS["codex"]`, else `$CODEX_HOME`, else `$HOME/.codex` | The Codex home a pod Codex rollout is written back to, as `sessions/<YYYY>/<MM>/<DD>/rollout-…-<conversation>.jsonl`, so `session_last_reply` finds it by conversation id as it does for a host session. Pointing `VOGT_SESSION_TRANSCRIPT_ROOTS["codex"]` at `$CODEX_HOME/sessions` is therefore sufficient; the writer follows it even when the engine's own `$HOME` differs from the deployment's transcript home ([`ENGINE.md`](ENGINE.md), "Bundle write-back"). |
| `ENGINE_AGENT_GRANT_PROJECTS` | no | none | Secrets-manager projects, besides the ones `ENGINE_AGENT_AUTH_SECRETS` already names, that a person-approved grant may fetch a secret from (space- or comma-separated ids). Unset, grants reach only the manifest's projects ([`ENGINE.md` §9](ENGINE.md)). |
| `ENGINE_AGENT_GRANT_WRITE_PROJECTS` | no | unset (all grantable projects) | Optional allowlist of secrets-manager projects that a person-approved `mode=write` grant may store into (space- or comma-separated ids). When unset, every grantable project accepts write grants; when set, only listed projects accept write grants (set empty to deny all write grants). |
| `ENGINE_METRICS_ADDR` | no | off | Serve `GET /metrics` (Prometheus text) on this address, a listener of its own, never the API port: session launch latency and its stages ([`ENGINE.md`, "Launch timing, logs and metrics"](ENGINE.md#launch-timing-logs-and-metrics)). `0.0.0.0:9464` inside the container; publish or route the port only where your scraper sits. |
| `VOGT_METRICS_ADDR` | no | off | The same for the core: `GET /metrics` on its own listener, never the API port, serving the core process's resident memory, CPU time, open file descriptors and GC collections, every series labelled `component="core"`. `0.0.0.0:9465` inside the container — 9464 is the engine's and 9466 the voice sidecar's, so the three sit side by side. Publish or route it only where your scraper sits. Unset, nothing listens. |
| `VOGT_VOICE_METRICS_ADDR` | no | off | Same for the voice sidecar: `GET /metrics` on its own listener (`process_resident_memory_bytes`, `process_cpu_seconds_total`, `process_threads`, `vogt_voice_model_bytes`). `0.0.0.0:9465` inside the container; publish or route the port only where your scraper sits. The sidecar's API port stays unpublished. |
| `ENGINE_AGENT_OPENCODE_CONFIG` | no | the image's policy | The opencode half of the driven-session policy: an opencode config with a `permission` block, given to every engine-launched opencode session as `OPENCODE_CONFIG_CONTENT` (the user's own config is not edited). Allow `gh pr merge` here where agents may merge their own PRs. `off` turns it off ([`ENGINE.md`, "Permission posture"](ENGINE.md#permission-posture)). |
| `ENGINE_AGENT_CODEX_POLICY` | no | the image file, else `/etc/codex/requirements.toml` | The Codex half: a policy the engine checks is readable, non-empty and valid TOML before a Codex launch. Codex itself reads `/etc/codex/requirements.toml` and no other path, so a deployment that names a file here still has to install that one. The shipped file wires the Codex managed `SessionStart` and `PreToolUse` hooks to `/usr/local/bin/vogt-policy-hook codex`, the same project-policy check a Claude session runs, with `failClosed = true` (WI-3755); changing it needs the engine image rebuilt. Empty checks `/etc/codex/requirements.toml`; the image's reference copy at `/usr/local/share/vogt/driven-session-codex-requirements.toml` without it is a refusal. `off` is the only way a deployment that has the file skips the check. A path that is missing, empty, unreadable or malformed refuses the Codex launch (400) and does not fall through to bypass; Claude and opencode are not blocked ([`ENGINE.md`, "Permission posture"](ENGINE.md#permission-posture)). |
| `ENGINE_SESSION_RSS_WARN` | no | off | Flag any session whose process tree's resident memory reaches this (`8GiB`). Usage is shown either way; this only marks the heavy ones. |
| `ENGINE_WORKTREE_GITHUB_TOKEN` | no | unset | GitHub token the engine uses when `session.start` fetches the worktree base from a GitHub `origin` (WI-1666). Set it to the same token sessions receive as `GH_TOKEN` (the manifest entry named by `ENGINE_AGENT_AUTH_GH_TOKEN_FROM`). A file is not used: the engine reads the variable and passes it to `GIT_ASKPASS` for that one fetch, and redacts it from errors. Unset, an `https://github.com` origin refuses the worktree start instead of failing as `Repository not found`. SSH GitHub origins and non-GitHub origins do not need it and keep the engine user's own git credentials. |
| `ENGINE_WORKTREE_CLEAN_ON_HIBERNATE` | no | stop only | When a session is stopped or removed and its directory is a linked git worktree, remove regenerable build output there; on by default (WI-1750). `true` also cleans on hibernation (a hibernated session is woken to carry on, and every engine shutdown hibernates every live session, so this costs a full rebuild after each restart); `0` or `false` keeps build output. (`target` beside a `Cargo.toml`, `node_modules`, `.venv`). A repo's main checkout is never touched, and a tracked file is never deleted ([`ENGINE.md`, "Worktree build output"](ENGINE.md#worktree-build-output)). |
| `ENGINE_SCRATCH_PRUNE_GB` | no | `2` | With cleanup on, a hibernation removes Cargo `target` dirs from the session's Claude scratchpad and any top-level entry there over this many GiB; a stop or remove deletes the scratchpad ([`ENGINE.md`](ENGINE.md#session-scratch-background-processes-and-free-space), WI-1810). |
| `ENGINE_WORKTREE_SWEEP` | no | `dry-run` | Once a day (the first run ten minutes after boot when the last run is missing or a day old; the last run time is kept in `<state_dir>/worktree-sweep-last`, so restarts do not postpone it), walk the workspace for linked git worktrees that no live or hibernated session works in, and remove their regenerable build output (`target` beside a `Cargo.toml`, `node_modules`, `.venv`) the same way the stop cleanup does (WI-1773). `dry-run` sizes and reports what it would reclaim and deletes nothing; `on` removes it; `off` runs no sweep. An unreadable value turns it off. Each run writes one `worktree.sweep` audit line, and `GET /api/status` reports the mode and the last run's `bytes_reclaimed` / `bytes_reclaimable`. A tracked file, a symlink, a main checkout and a tree in use are never touched. |
| `ENGINE_WORKTREE_SWEEP_INTERVAL_SECONDS` | no | `86400` | Seconds between worktree sweeps (WI-1773). At least 3600; anything else uses the default. |
| `ENGINE_WORKTREE_SWEEP_DELAY_SECONDS` | no | `600` | Seconds after boot before the first due worktree sweep, so it does not compete with startup and adoption of pod sessions (WI-1773). |
| `ENGINE_GRAFT_TOKEN_SWEEP` | no | `dry-run` | On the worktree sweep's schedule and interval/delay knobs above (its own last-run file, `<state_dir>/graft-token-sweep-last`), remove kept per-session graft token files in `<state_dir>/pod-graft-tokens/` older than the token TTL cap (12 h) plus 1 h by modification time (WI-4755). Those files are kept when a teardown has no minter, and are dead tokens once the TTL passes. Only regular files directly in that directory whose name is a lowercase UUID are removed; symlinks, directories, other names and files outside it are never touched. `dry-run` counts and deletes nothing; `on` removes; `off` runs no sweep; an unreadable value turns it off. Each run writes one `graft_token.sweep` audit line with counts only (candidates, expired, removed, failed), never names or token values. |
| `ENGINE_WORKTREE_REMOVE_ON_STOP` | no | `false` | A host session that the engine cut its own worktree for is removed on stop, after the build-output cleanup, when it is clean and its work is merged; off by default (WI-1774, WI-4486). Needs the stop cleanup, which is on by default; `ENGINE_WORKTREE_CLEAN_ON_HIBERNATE=0` turns it off for stop and hibernation alike. Pod sessions and worktrees the engine did not create are never removed ([`ENGINE.md`, "Removing a stopped worktree"](ENGINE.md#removing-a-stopped-worktree)). |
| `ENGINE_WS_PING_INTERVAL_MS` | no | `20000` | How often the engine pings each attached terminal socket. Two missed intervals with no frame back close the socket `4000 idle`, so a half-open client is dropped within about a minute; `0` keeps the default. An attach that cannot reach vogt-core to authenticate is closed `4503` and the client retries (WI-2704, [`ENGINE.md`, "Terminal attach keepalive"](ENGINE.md#terminal-attach-keepalive)). |
| `ENGINE_MIN_FREE_PERCENT` | no | `10` | Refuse new sessions (507) while the workspace or temp volume has less free space than this percent. `0` turns the guard off. |
| `ENGINE_SHARED_CARGO_TARGET_DIR` | no | `<tmp>/claude-<uid>/cargo-target` | Shared Cargo target root for builds inside session scratch directories (one per repository, via a scratch-only `.cargo/config.toml`); `off` disables. Sessions' own worktrees are unaffected. |
| `ENGINE_SHARED_CARGO_TARGET_MAX_GB` | no | `40` | A repository's shared scratch target over this is removed when a session stops. |
| `ENGINE_DISK_WARN_PERCENT` | no | `85` | Flag the workspace volume on `sweep`, `status` and `engine.status` once this percent of it is used. A whole percent from 1 to 100; anything else fails the boot. |
| `ENGINE_ECONOMICS_TICK_SECS` | no | `15` | How often the engine reads each live session's transcript to meter its turns, context and compactions, reported on the session summary and as histograms on `GET /metrics` ([`ENGINE.md`, "Session economics"](ENGINE.md#session-economics)). `0` disables it. |
| `ENGINE_CODEX_AUTO_COMPACT_TOKENS` | no | `200000` | Codex's `model_auto_compact_token_limit` (total scope) that Vogt owns (WI-1575). `mcp-bootstrap` writes it, with `model_auto_compact_token_limit_scope = "total"`, into `~/.codex/config.toml` only when the key is absent, so an operator's own value is never overridden; the engine uses it as the base for the compaction backoff and the low-limit launch warning. A value that is not a positive integer falls back to the default. |
| `ENGINE_COMPACTION_LOOP_THRESHOLD` | no | `6` | Compactions in a row, with fewer than three tool calls between them, after which the economics tailer marks the session blocked ("Compaction loop") and raises the usual Inbox attention. `0` disables it; it also needs the economics tailer on ([`ENGINE.md`, "Session economics"](ENGINE.md#session-economics)). |
| `ENGINE_HIBERNATE_IDLE_AFTER` | no | off | Hibernate an agent session quiet this long (`2h`, `30m`): its processes stop, it stays listed, and a wake resumes its conversation ([`ENGINE.md`, "Hibernation"](ENGINE.md#hibernation)). Sessions running a turn, at a permission dialog, blocked on a person, running a tool shell, pinned awake or on autopilot are exempt (autopilot only from this idle trigger). |
| `ENGINE_AUTOPILOT_NUDGE_AFTER`, `ENGINE_AUTOPILOT_MAX_NUDGES` | no | `60s`, `100` | How long an autopilot session sits at its prompt before the engine tells it to carry on, and the most times it does; `0` never nudges ([`ENGINE.md`, "Autopilot"](ENGINE.md#autopilot)). |
| `ENGINE_BUDGET_SOFT_PCT`, `ENGINE_BUDGET_TICK_SECS` | no | `80`, `15` | Percent of a turn or context budget at which the soft warning fires, and how often live sessions are checked; a tick of `0` enforces nothing. A value that does not parse stops the engine at startup. A wall-clock budget is hard only, and hibernates at once ([`ENGINE.md`, "Session budgets"](ENGINE.md#session-budgets)). |
| `ENGINE_AGENT_CONVERSATION_HOOK` | no | `1` | Whether the entrypoint installs Claude Code's `SessionStart`/`SessionEnd` hook into the pod user's settings, so a `claude` typed into a plain shell reports its conversation and the session becomes resumable across a restart; `0` skips it ([`ENGINE.md`, "A conversation reported from inside the session"](ENGINE.md#a-conversation-reported-from-inside-the-session)). |
| `ENGINE_CARGO_CACHE_PERSIST` | no | `1` | Whether the entrypoint moves Cargo's crate index and downloaded sources (`$CARGO_HOME/registry` and `git`, which live in the image layer) onto the home volume under `~/.cache/vogt-cargo` and links them back, so a redeploy does not reset them and offline cargo gates keep working; `0` skips it. `ENGINE_CARGO_CACHE_DIR` moves the store. |
| `ENGINE_AGENT_POLICY_HOOK` | no | `1` | Whether the entrypoint installs the project-policy hook (`vogt-policy-hook`) into Claude Code's settings, so a `git` or `gh` command an agent is about to run is refused when it breaks the project's policy; `0` skips it ([`ENGINE.md`, "Project policy enforcement"](ENGINE.md#project-policy-enforcement)). |
| `ENGINE_HIBERNATE_MEMAVAILABLE_BELOW` | no | off | While the pod's available memory is below this (`2GiB`), hibernate the quietest eligible session, one a minute, with the same exemptions. |
| `ENGINE_ASSISTANT_STT_*`, `ENGINE_ASSISTANT_TTS_*` | no | the sidecar | Repoint speech at any OpenAI-compatible audio endpoint; a cloud provider wants `ENGINE_ASSISTANT_TTS_FORMAT=mp3`. |
| `VOGT_CLAUDE_CODE_VERSION`, `VOGT_CODEX_VERSION`, `VOGT_CODEX_ACP_VERSION`, `VOGT_OPENCODE_VERSION`, `VOGT_GO_VERSION` | no | the baked version | An exact version is installed at start into `engine-agent-clis` and preferred over the image's copy. `latest`/`stable` are refused unless `VOGT_AGENT_CLI_ALLOW_DIST_TAGS=1`. `VOGT_CODEX_ACP_VERSION` (`2.2.2`) is `@agentclientprotocol/codex-acp`, the ACP adapter; the entrypoint points it at the baked fork binary with `CODEX_PATH` (a runtime whose prefix has no fork source line is refused by the Codex wrapper, WI-1146). `VOGT_GO_VERSION` (`1.27.4`) is a Go release from go.dev, checked against the sha256 its release index gives; `latest` there is the newest stable Go. `VOGT_CODEX_SHA` is a full commit of the Codex fork; `VOGT_CODEX_VERSION` (stock npm Codex) is refused at start, because stock Codex runs no managed hooks and the session's git/gh policy hook would not guard it (WI-1146, WI-3755). |

Two prefixes, two processes. **`VOGT_*`** is read by the core; every setting
is in [`CONFIG.md`](CONFIG.md), and precedence is command line, then
environment, then the TOML named by `VOGT_CONFIG_FILE`, then defaults.
**`ENGINE_*`** is read by the engine; the authoritative list is
`engine/server/src/config.rs`, and [`ENGINE.md`](ENGINE.md) §3 covers the
TOML form. Anything the stack file does not pass through from `.env` — the
assistant's chat provider (`ENGINE_ASSISTANT_BASE_URL`, `_API_KEY`, `_MODEL`),
`ENGINE_ALLOWED_ORIGINS`, `ENGINE_VAPID_SUBJECT`, a forge token file, and so
on — goes in the `environment:` block of an overlay of yours (§7).

**Voice on or off.** `COMPOSE_PROFILES=voice` in `.env` starts the sidecar;
the stack file points the engine's STT and TTS URLs at it and asks for `wav`,
the only format its Piper backend serves. Clear the profile and the engine
finds nothing at those URLs and reports voice unavailable. Point the
`ENGINE_ASSISTANT_*_BASE_URLS` at another provider and you can clear the
profile too — the engine is bound to neither. The chat model behind the
assistant tab is separate and off until `ENGINE_ASSISTANT_API_KEY` and
`ENGINE_ASSISTANT_BASE_URL` are both set; a key with no base URL is a startup
error, not a silent default provider.

**Credentials for people and agents.** The core authenticates every request
and is the only identity authority; the engine holds no token table and asks
the core who a bearer is. **People sign in with a username and password.**
The first operator chooses theirs in the browser wizard (or, where the
wizard is off, with the `vogt user create --scopes admin` command in §2);
every later person is created from the container that owns the data:

```console
docker compose -f deploy/stack.compose.yml exec vogt \
  vogt user create --username ada --display-name "Ada Lovelace" \
  --scopes read,work.write,project.write --reason "Ada joins the team"
```

That prompts for the password on the terminal; `--password-file PATH` and
`--password-stdin` are the non-interactive forms, and a password is never
accepted as an argument. Signing in mints a **session** — a core token bound
to the person's own actor that expires after the core's `session_ttl_days`
(`VOGT_SESSION_TTL_DAYS`, 30 by default; [`CONFIG.md`](CONFIG.md)) and is
revoked by signing out. `vogt user passwd` replaces a password and ends the
person's sessions; `vogt user remove` takes the login away and keeps the
actor and its audit history; `vogt user list` never shows a hash.
**Agents, scripts and MCP clients hold API tokens.** A token is bound to an
actor, carries scopes (`read`, `work.write`, `project.write`, `admin`,
`writeback`), and is minted the same way:

```console
docker compose -f deploy/stack.compose.yml exec vogt \
  vogt token issue --actor local:sprooty --name claude-code \
  --scopes read,work.write --reason "first agent credential"
```

The secret is shown once. Hand clients a file path rather than the value —
`vogt-mcp-remote` reads `VOGT_URL` and `VOGT_TOKEN_FILE`, and every token the
core itself holds is a `*_file` setting for the same reason: a token in the
environment is a token in every `docker inspect`. `vogt connect --format
markdown` renders the connection document for a running instance so nothing
about the address is hand-copied.

**Read-only MCP servers for agents.** The image carries pinned GitHub,
Grafana and Gitea/Forgejo MCP servers, and each session registers the ones
whose token it holds, read-only ([`ENGINE.md`](ENGINE.md) §4). Nothing is on
by default. To turn one on, put its variables in the session's environment —
with the reference agent-auth helper, as launch-time lines in
`ENGINE_AGENT_AUTH_SECRETS` (not `ondemand`: the registration happens at
launch), with the non-secret URLs in the overlay's `environment:`:

```text
GITHUB_MCP_TOKEN               <project-id> <github-readonly-pat-name>
GRAFANA_SERVICE_ACCOUNT_TOKEN  <project-id> <grafana-viewer-token-name>
GITEA_MCP_TOKEN                <project-id> <forgejo-readonly-token-name>
```

```yaml
environment:
  GRAFANA_URL: https://grafana.example
  GITEA_HOST: https://forge.example
```

Issue every one of these tokens read-only — a fine-grained GitHub PAT with
read permissions on the repositories agents may see, a Grafana service
account with the Viewer role, a Forgejo token with `read:` scopes only. The
servers run in their read-only modes as well, but the token is the control
that holds if a mode has a gap. `git-forgejo` (git with a forge token header
that cannot be word-split) uses `FORGEJO_TOKEN` and `FORGEJO_URL` instead,
because it pushes as well as reads.

**Linking a forge account on a dev instance.** A dev instance has no
production tracker data, so link *your own* forge account before using
`forge.repos`, `forge.import` or `forge.writeback`. The link is the acting
person's, encrypted at rest with `forge_account_key_file`, and it is what
`forge.repos`/`forge.import` clone with — not the instance file token:

```console
docker compose -f deploy/stack.compose.yml exec vogt \
  vogt forge account link --host github.com --token-stdin \
  --reason "link my GitHub account on dev"
```

`--token-file PATH` and `--token-stdin` are the non-interactive forms; on a
terminal it prompts with hidden input. The token is never an argument and is
never returned by `forge account status`. Configure the host on the dev
instance first (a configured `forge_token_files` entry, or the
`github_token_file` default for `github.com`), or the link is refused as an
unconfigured host.

**Linking arms the actor, never a project.** `forge.account_link` stores a
credential; it does not change any project's write-back policy. Every project
stays `write_back = none` — observe only — until `vogt forge writeback
--project <slug> --policy comment_only|full` arms it deliberately. This holds
for `forge.import`, `forge.link`, a restored backup and an instance import:
adoption makes the project upstream-truth, not upstream-writable. A merge or
clone disarms every project to `none` for the same reason.

## 4. Reverse proxy and TLS

Exposure values carry no default. `ENGINE_BIND` stays on loopback until you
set it, and the engine cannot advertise an address it has not been told, so
set `ENGINE_PUBLIC_URL` to the URL clients actually use — `connect` and
`/connection-info` render against it. In the stack the core runs with
`VOGT_FRONTED=true` and takes its public identity from the engine per request,
so `VOGT_PUBLIC_URL` is deliberately absent from the stack file; it is the
equivalent setting for a core run on its own, not something to add here.

Put a TLS terminator in front of the published port and keep that port on
loopback so the proxy is the only way in. Whatever you use:

- forward WebSocket upgrades — terminal I/O is a WebSocket at
  `/api/sessions/{id}/attach`;
- do not buffer `/mcp`, a streaming transport (and force HTTP/1.1 or HTTP/2
  for it if an HTTP/3 edge misbehaves);
- leave `/healthz`, `/readyz`, and the core's `/health/ready` and `/version`
  as plain, unauthenticated HTTP for whatever probes you run;
- if the PWA is served from a different origin than the API, list that origin
  in `ENGINE_ALLOWED_ORIGINS`; same-origin use needs nothing.

A minimal Caddy site, with the stack published on the host's loopback:

```caddyfile
vogt.example.com {
    reverse_proxy 127.0.0.1:8910 {
        flush_interval -1
    }
}
```

Caddy forwards WebSocket upgrades without further configuration;
`flush_interval -1` disables response buffering so `/mcp` streams. With that
in place, `ENGINE_PUBLIC_URL=https://vogt.example.com` in `.env`.

## 5. Data, backup, upgrade

**What is on disk.** `vogt-data` is the core's `VOGT_DATA_DIR`
(`/var/lib/vogt`): `declared.sqlite3` — projects, work, tokens, the audit
log, the thing you cannot regenerate; `observed.sqlite3` — what collectors
recorded, regenerable by sweeping; `backups/`, where `vogt backup` writes;
and `repos/`, imported repositories. Both stores are SQLite in WAL mode, and
every write costs a checkpoint and its fsync; do not "fix" a slow sweep with
`VOGT_SQLITE_SYNCHRONOUS=off` in production — that trades durability for
speed in a product whose declared store is an audit log. `engine-home` holds
the engine's own state (session history, push subscriptions, agent tasks)
under `/home/sprooty/.local/share/vogt-engine`, alongside agent state and the
`Working` tree.

**Backup.**

```console
docker compose -f deploy/stack.compose.yml exec vogt \
  vogt backup --reason "nightly"
# → /var/lib/vogt/backups/<timestamp>/ with both stores and manifest.json
```

`backup` uses SQLite's online backup API, so it is consistent while the
server is running, and the manifest records each store's schema version. To
have it copy the engine's state too, set `VOGT_ENGINE_STATE_DIR` to the
engine's state directory in an overlay — both processes read that one
variable, and `/readyz`'s `backup_agreement` check confirms they agree.
Unset, the manifest says `not configured`, so a core-only backup never
pretends to be more. Copy the backup directory off the host: a backup on the
volume it protects is not a backup.

**Restore.**

```console
docker compose -f deploy/stack.compose.yml exec vogt \
  vogt restore --source /var/lib/vogt/backups/<timestamp> \
  --confirm --reason "restore after volume loss"
```

`restore` verifies the manifest before touching anything and refuses a
backup whose schema is *ahead* of the running build. Stop the traffic first
if you can, and restore from the container that owns the data directory.

### Cloning prod into dev

`restore` is for putting an instance back. Pointed at *another* instance's
backup it makes the target become that instance: the source's API tokens and
password logins work on the target and the target's own are gone, projects
with forge write-back armed send the target's edits upstream as if from the
source, and the two answer with one instance id. `vogt clone` is the restore
for a copy:

```console
vogt clone --source /var/lib/vogt/backups/<label> \
  --confirm --reason "clone prod into dev" [--include-engine-state]
```

It verifies the manifest exactly as `restore` does (an older schema is
migrated forward, a newer one is refused, nothing is touched before the
checks pass) and refuses a backup of the target itself. It then copies the
stores into a staging directory beside the live ones, migrates them there,
and sanitises the copy in **one audited write** before swapping it in, so a
failure part-way leaves the live stores as they were:

- **Credentials stay the target's.** Every live token the source had is
  revoked in the copy (revoked rather than deleted, so `auth_decisions`
  still resolves); its password logins and linked forge accounts are
  dropped. The target's own tokens, password logins and forge accounts are
  carried in, with their actors matched by `identity_ref`. A secret both
  instances hold — one stack secret on both — stays live as the target's.
- **Forge write-back is disarmed**: every project's `write_back` becomes
  `none`. Re-arm a project deliberately with `vogt forge writeback`.
- **Running sessions are closed**: a session the source recorded as running
  is a process on the source's engine, so the copy marks it stopped.
- **The target keeps its instance id**, and `meta` records the clone stamp —
  source instance id, clone time and the backup's as-of time — which
  `vogt status` reports as `clone`. The audit log carries a `clone` row and
  the feed an `instance.cloned` event.
- **Engine state.** Without `--include-engine-state` the target engine's
  state is untouched. With it, only session history is copied
  (`history.db`, `session-logs/`, `assistant-log.db`); the source's
  `push.json` (its phones' push subscriptions and VAPID keys) and its agent
  tasks are never copied, so the copy notifies the target's devices and
  does not run the source's scheduled work.

`clone` is local-only like `restore`: the CLI in the container that owns the
data directory, never REST or MCP.

**The estate procedure.** Prod is the source, dev the target. Run it from a
shell *outside* the dev stack: step 6 recreates the dev container and every
session in it.

1. **Dev runs a build with `vogt clone`**, at a schema at or past prod's.
   Check with `vogt migrate` (or `/readyz`) on both.
2. **Freeze prod, then back it up.** Stop writing to prod first, so the
   backup is the last word. Then, on the prod host:

   ```console
   docker exec <prod-container> vogt backup --label prod-to-dev-<date> \
     --reason "clone prod into dev"
   ```

   It lands in `/var/lib/vogt/backups/prod-to-dev-<date>/`. The manifest's
   `engine_state` line says whether the engine's state came too
   (`VOGT_ENGINE_STATE_DIR`, above).
3. **Move the backup directory to dev's data volume.**

   ```console
   docker cp <prod-container>:/var/lib/vogt/backups/prod-to-dev-<date> .
   # copy ./prod-to-dev-<date> to the dev host (scp/rsync), then there:
   docker cp prod-to-dev-<date> <dev-container>:/var/lib/vogt/backups/
   ```

   The clone only reads the directory, so root ownership from `docker cp`
   is fine.
4. **Back up dev**, so the clone is reversible:
   `docker exec <dev-container> vogt backup --label pre-clone-<date> --reason "before clone"`.
5. **Clone.**

   ```console
   docker exec <dev-container> vogt clone \
     --source /var/lib/vogt/backups/prod-to-dev-<date> \
     --confirm --reason "clone prod into dev"
   ```

   Add `--include-engine-state` to bring prod's session history. Read the
   result: `source_tokens_revoked`, `write_back_reset`, `engine_state` and
   the two `import_root` lines. Differing import roots mean the project
   paths in the copy do not exist on dev.
6. **Restart dev** (redeploy the stack, or `docker restart <dev-container>`)
   so the engine and core reopen the new stores. The entrypoint's
   `vogt init` re-adopts dev's bootstrap tokens, as on any boot.
7. **Verify.** `docker exec <dev-container> vogt status` shows dev's own
   `instance_id` and a `clone` block naming prod. `/readyz` is ready. A dev
   token works and a prod token gets 401. `vogt project list` shows every
   `write_back` as `none`. The work items, comments and initiatives you
   expect are there.

**Which copy is live.** After the clone, dev is the working copy and prod is
frozen. Nothing keeps the two in step. The way back is a cut-over, a clone in
the other direction, or a merge with `vogt import` (below), which carries
dev's work into a prod that kept running.

**Agent context** (transcripts, per-project memory, Codex sessions, the notes
in `~/Working`) lives on the engine home volume, not in the stores.
`scripts/clone-agent-context.sh SRC_HOME DST_HOME` copies an allowlist of it
between two homes, local or one side over rsync/ssh. It never copies
credentials, MCP configuration, settings or caches. It is a dry run unless
given `--apply`, and it warns when project paths do not match. Run it while no
session is writing on either side, and after the clone. The script's header
lists exactly what it copies.

### Export and import: merging one instance into another

`vogt export` writes the declared entities as JSON; `vogt import` merges such
a file into a live instance. Unlike `restore` and `clone`, nothing is
replaced: both sides' work survives, under the policy below.

```console
vogt export --destination /var/lib/vogt/exports/dev.json \
  [--project <slug>] --reason "carry dev back to prod"
vogt import --source /var/lib/vogt/exports/dev.json [--project <slug>] \
  --reason "carry dev back to prod"                  # dry run: the report
vogt import --source ... --apply --confirm [--strict] \
  --reason "carry dev back to prod"                  # writes it
```

**The export (format 2)** carries projects, work items — with their labels,
relations and initiative link — initiatives, labels, actors, every comment,
each entity's `created_at`/`updated_at`, and the instance's clone stamp. It
never carries tokens, password logins, forge accounts, auth decisions or
sessions. `--project` exports one project's items with their comments, and
only the initiatives, labels and actors they reference. An export written
before format 2 (no `export_format_version` key) is still readable: `import`
reports what it holds and refuses to apply it.

**Matching.** Entities match on identity that is stable across instances:
projects by slug, work items by id (never by `WI-n`, which each instance
numbers on its own), initiatives by slug, labels by name, actors by
`identity_ref`, comments by id, relations by (from, kind, to).

**The conflict policy.** "Changed" means an entity's `updated_at` is later
than the *baseline*, the moment the two instances last agreed. The baseline
is the clone stamp's backup time when one instance is a clone of the other
(in either direction), or the export's own `exported_at` for an export of the
same instance. Unrelated instances have no baseline. The import reports which
it used (`base`, `base_source`).

| Case | Result |
|---|---|
| only in the export | **created**; a work item gets a fresh ref here, and the report names both refs |
| identical on both sides | unchanged (counted, not listed) |
| changed only in the export | **updated** to the incoming version |
| changed only here | **skipped**: this instance's version kept |
| changed on both sides, or no baseline | **conflict**: this instance's version kept; for a work item the incoming version is attached as a comment, once |
| any conflict, with `--strict` | the whole import refused, nothing written |
| comment, relation, label, actor not here | **created** (append-only) |

The merge is **additive**: it never deletes a work item, comment, relation
or label, and a project's `root_path` is never changed (a difference is
reported). **Never imported:** tokens, password logins, forge accounts,
`write_back` (a created project starts at `none` and unlinked), push
subscriptions, sessions, the instance id and the clone stamp. Items retired
upstream (`superseded_by`) and items of a project that is upstream-truth here
are skipped; the forge holds those. A work item whose state the target's
workflow does not know is skipped and named.

**Safety.** Without `--apply` the import is a dry run and writes nothing.
`--apply` requires `--confirm` and a reason, and lands as **one audited
write** (an `import` audit row and an `instance.imported` event): a failure,
including a `--strict` refusal, leaves the target untouched. A re-import of
the same file changes nothing — a standing conflict is reported again, but
its comment is not repeated. Like `restore` and `clone` it is local-only:
the CLI where the data directory is, never REST or MCP. Nothing runs an
import automatically.

**Carrying dev back to prod.** Prod is the target, dev the source; dev must be
a clone of prod (`vogt status` on dev shows a `clone` block naming prod's
instance id), otherwise every difference is a conflict.

1. **Prod and dev run the same build**, or prod a newer one.
2. **Back up prod** so the merge is reversible:
   `docker exec <prod-container> vogt backup --label pre-import-<date> --reason "before import"`.
3. **Export dev** (whole, or `--project <slug>`):
   `docker exec <dev-container> vogt export --destination /var/lib/vogt/exports/dev-<date>.json --reason "carry dev back to prod"`,
   then copy the file into prod's container (`docker cp`, as in the clone
   procedure).
4. **Dry run on prod**, and read the report:
   `docker exec <prod-container> vogt import --source /var/lib/vogt/exports/dev-<date>.json --reason "carry dev back to prod"`.
   Check `base_source` names the clone, and read every `conflict` and
   `skipped` entry.
5. **Apply**: the same command with `--apply --confirm` (add `--strict` to
   refuse rather than record conflicts). No restart is needed; the write is
   an ordinary audited transaction.
6. **Resolve conflicts** by reading each conflicted item's `Import conflict`
   comment and editing the item. After carrying dev back, re-clone dev from a
   fresh prod backup: the clone baseline is now behind both sides, so a
   second carry would report every item touched by the first as a conflict.

**Migrations run at boot.** The entrypoint runs the selected core's `init`
before every `serve` — `vogt-core init` when `VOGT_CORE_IMPL=rust`, the Python
`vogt init` otherwise. `init` is idempotent: it creates the instance on a new volume,
brings an existing one forward to this build's schema, and leaves the audit
history alone after that. Until the schemas match, `/health/ready` answers
503 naming the store and both schema numbers. Migrations are forward-only and
run under a lock. Read [`SCHEMA.md`](SCHEMA.md) before a major version.

**The stack image ships both cores.** `VOGT_CORE_IMPL` selects which one the
entrypoint supervises and which binaries the operator names point at
(`python` or `rust`, default `python`, WI-2660). `python` runs
`/opt/vogt/.venv/bin/vogt` and links `vogt` and `vogt-mcp-remote` in
`/opt/vogt/bin` (created at build time, owned by the image user, first on
`PATH`) to the Python console scripts. `rust` runs `vogt-core`,
built from `engine/core` in the same image (WI-1078), and links both names to
that binary. The links are not written into `/usr/local/bin`: that directory
is root-owned, and the entrypoint runs as the image user. The choice is read at container start, so changing it and
redeploying is the cutover and the rollback; neither needs a rebuild.
`vogt-core` itself stays on PATH either way, for a direct call. Besides
`init` (with `--check`) and `serve`, `vogt` carries the registry's CLI: the admin verbs `status`,
`token issue`, `user create`, `backup`, `restore`, `migrate`, `project import`
and `project register`, and the rest of the commands the Python CLI had
(`work`, `session`, `forge`, `export`, `import`, `clone`, ...), with the same
global `--json` and `--data-dir`. Run them in the container that holds the
store, for example `docker exec <stack> vogt token issue ...`. Three commands
are bound but not yet ported, and answer with a "not available" error rather
than an empty success: `diagnostics`, `engine status` and `connect`. Use the
API and MCP endpoints for those. `vogt-mcp` is the engine's own stdio script,
not the `mcp` command.

**Upgrade.**

1. Take a backup.
2. In `deploy/.env`, change `VOGT_STACK_IMAGE` **and** `VOGT_VOICE_IMAGE` to
   the new release's digests (§6). The pair is versioned together; a stack
   from one release with a sidecar from another is not a tested pair.
3. `docker compose -f deploy/stack.compose.yml pull`, then
   `docker compose -f deploy/stack.compose.yml up -d --wait`.
4. Watch `/readyz`. The sidecar carries no store and runs no migration, so its
   half of the step is only an image swap.

**Rollback** is the two digest lines reverted plus `up -d` — *unless* the
upgrade applied a migration. An older build against a newer store keeps
answering `ready`, but `vogt migrate` refuses the store, naming the
migration, and operations touching the changed tables fail. Rolling back
across a schema change means restoring the backup from step 1. Revert the
sidecar together with the stack so the two stay a pair.

### Upgrades and rollback: the forward-only limit

Migrations are **forward-only**. There is no down-migration, by design: the
migrator records `sha256` of every applied migration and verifies it on every
boot, so a schema only ever moves ahead. This bounds what a rollback can do.

- **A data volume the newer build has migrated cannot be served by the older
  image.** Once the upgrade applies migration `N`, the store carries an id the
  old build has never heard of. The old build's migrator refuses it —
  *"migration `N` is applied in the database but absent from this build … the
  database is ahead of the code"* — and stops there rather than running against
  a schema it does not understand.
- **So a same-image rollback only works when no migration ran.** If the upgrade
  applied nothing (the schema numbers already matched), reverting the two
  digest lines (§6) and `up -d` is the whole rollback. Check the upgrade's
  `/readyz` and `init` log: equal applied/bundled schema numbers, no new
  migration.
- **Across a schema change, roll back by restoring the backup from step 1**,
  then pin the *prior release's* stack **and** voice digests. Data written after
  the backup and before the rollback is lost — that is the cost of crossing a
  forward-only migration in reverse, and the reason step 1 is a backup, not a
  suggestion.

That an *existing* volume survives the forward direction cleanly — pending
migrations apply in order, already-applied ones stay byte-frozen, and the
recorded checksums still verify on the next boot — is covered by
`tests/test_upgrade_data_volume.py`, which upgrades a database built at the
oldest shipped migration set through the current migrator with its data intact.

**A second instance on the same host** is supported: give it its own Compose
project name, `--env-file`, port, public URL and stack secret file. The named
volumes are project-scoped, so a distinct `-p` already separates the data;
[`CUSTOMISATION.md`](CUSTOMISATION.md#running-a-second-instance-on-the-same-host)
has the details.

### Post-deploy checks

After every deploy of a brokered lane (vogt-dev, vogt-prod), check each of:

1. `/readyz` is ready and `vogt status` shows the expected `instance_id`.
2. **Hand-typed agent MCP (WI-4310).** Open a fresh host shell session on the
   lane and run `claude mcp list` there. `vogt` must show as connected, using
   that shell session's own token with no Infisical call. If it does not, the
   launcher exits 64 naming `VOGT_TOKEN_FILE`; it never falls back to another
   lane's token. Check that the session was not created on the other lane.

## 6. Digest pinning

The stack file names a tag so the example is runnable as-is. A deployment
should name a digest, because a digest is the only form of "which image is
this" that a rebuild cannot silently change — publishing an image and moving
a deployment are separate acts, and the digest line is what moves one.

Resolve the digests of a release:

```console
docker buildx imagetools inspect ghcr.io/thedancingdeveloper-org/vogt-stack:0.7.22 \
  | grep -m 1 Digest
docker buildx imagetools inspect ghcr.io/thedancingdeveloper-org/vogt-voice:0.7.22 \
  | grep -m 1 Digest
```

Images are not signed (signing was dropped), so there is no signature to
verify. Pin the digest
itself, which a registry tag cannot silently move. Check that the digest
matches the release manifest (`vogt-release-manifest.json`) and the dev
receipt it was promoted from (§9). Then, in `deploy/.env`:

```dotenv
VOGT_STACK_IMAGE=ghcr.io/thedancingdeveloper-org/vogt-stack@sha256:<digest>
VOGT_VOICE_IMAGE=ghcr.io/thedancingdeveloper-org/vogt-voice@sha256:<digest>
```

Pin both to the same release. An upgrade is then a change to those two lines
(§5); a rollback is the reverse, with the migration caveat.

## 7. Custom images and overlays

Customising the stack means layering on top, never editing
`stack.compose.yml`:

- **settings** go in `.env`, or in the `environment:` block of an overlay;
- **extra services, mounts and hooks** go in a Compose overlay of yours,
  layered with a second `-f`. Lifecycle hooks are mounted read-only at
  `/run/vogt/hooks` and never baked into the image
  ([`CUSTOMISATION.md`](CUSTOMISATION.md#deployment-owned-lifecycle-hooks));
- **extra tools** go in an image of yours that starts `FROM` the published
  stack digest, installs as `root`, and hands back to `USER sprooty`. Put
  tools in `/usr/local`, not under `$HOME` — the `engine-home` volume mounts
  over `/home/sprooty` and hides whatever the image wrote there.

A bind-mounted host directory arrives with the host's ownership, so anything a
session must write has to be writable by uid 1000; the uid is fixed in the
image, not a deploy-time choice.

[`CUSTOMISATION.md`](CUSTOMISATION.md#extending-the-stack-image) is the
guide, and
[`deploy/examples/custom-stack/`](../deploy/examples/custom-stack/README.md)
is a buildable worked example — a Dockerfile, an overlay, and a hook — that
CI builds and boots.

## 8. The demo image

`ghcr.io/thedancingdeveloper-org/vogt-demo` is a separate, static-only
artefact: the PWA compiled once, seeded with demo data, served by a small
read-only Node static server. It has no Python core, no Rust engine, no PTY,
no proxy and no write route — `/api/*` and `/mcp` answer 404, anything but
`GET`/`HEAD` answers 405 — and it needs no token and no volume. `demo-build.json`
and `demo-manifest.json` record the exact source SHA and asset hashes it was
built from. It is what the public demo sites run:

- <https://vogt-demo.thedancingdeveloper.com/> — the demo at `/`;
- <https://vogt-mobile-demo.thedancingdeveloper.com/> — the mobile showcase,
  `/mobile-demo.html` served as the root document, framing the same PWA at
  phone width.

One digest serves both. [`deploy/demo.overlay.yml`](../deploy/demo.overlay.yml)
runs it hardened (`read_only`, no capabilities, loopback by default on port
8912) and requires a digest-pinned `VOGT_DEMO_IMAGE`;
[`deploy/mobile-demo.overlay.yml`](../deploy/mobile-demo.overlay.yml) layers
on top of it and changes only the root document, so a second Compose project
from the same digest gives the mobile-first hostname:

```console
cp deploy/demo.env.example deploy/demo.env      # set VOGT_DEMO_IMAGE to a digest
docker compose -p vogt-demo --env-file deploy/demo.env \
  -f deploy/demo.overlay.yml up -d --wait
docker compose -p vogt-mobile-demo --env-file deploy/demo.env \
  -f deploy/demo.overlay.yml -f deploy/mobile-demo.overlay.yml up -d --wait
```

`/index.html` remains the real PWA in both, so the showcase cannot recurse
into itself. To build the artefact locally:

```console
docker build -f engine/Dockerfile --target demo-runtime \
  --build-arg VOGT_SOURCE_REF=main \
  --build-arg VOGT_SOURCE_SHA="$(git rev-parse HEAD)" .
```

The demo image is published by builds on `main` (§9) and scanned; pin it by
the digest that `build.yml` reports.

## 9. Releases

Development happens on `main`; releases are `v*` tags on commits reachable
from it. A release publishes, for each of the core image (`vogt`), the stack
(`vogt-stack`) and the sidecar (`vogt-voice`):

- tags `X.Y.Z`, `X.Y` and `latest` — `latest` moves on a release and on
  nothing else (a pre-release tag such as `v1.0.0-rc.1` gets only its exact
  version);
- no image signature (signing was dropped); the digest is the pin, and the
  SBOM and provenance attestations are the record of what was built;
- an **SBOM** and **provenance** attestation attached to the digest.

### Release process: build once, promote by digest

A release does not build images. The bytes a release ships are the bytes that
were built, smoke-tested and deployed to a development lane before the tag
existed:

1. **Bump on `main`.** The version bump lands on `main` like any change, so
   the `build.yml` run for that commit bakes the release version into the
   images.
2. **Build once.** `build.yml` builds the three images for that commit, runs
   each before pushing it — the stack must start both halves and both agent
   CLIs, the sidecar must synthesise and transcribe with its baked models —
   then publishes them as `sha-<7-char commit>` with SBOM and provenance.
3. **Validate.** A development deployment pins those digests and runs its
   smoke test against them.
4. **Tag** `vX.Y.Z` on that same commit. `release.yml` then:
   - checks the tag is reachable from `main` and matches the package, PWA,
     mobile and workflow versions (`vogt-core check-product-version`, which
     also proves `build.yml` baked that version);
   - finds a `build.yml` run for the exact commit on `main` whose three
     image jobs succeeded (the demo image's job is not required), resolves
     each `sha-<commit>` tag to its digest, and verifies that digest carries
     its SBOM and provenance attestations;
   - retags each digest `X.Y.Z`, `X.Y` and `latest` with
     `docker buildx imagetools create --prefer-index=false <repo>@<digest>` —
     a registry-side copy of the original manifest, no pull and no rebuild —
     and asserts every new tag resolves to exactly the source digest;
   - builds and signs the Android APK (Android app signing, not cosign; the app is not a container image, so
     it is still built at tag time; `release-mobile.yml` builds the Play AAB
     the same way) and writes a GitHub Release carrying the APK and
     `vogt-release-manifest.json`.

`vogt-release-manifest.json` keeps every key of schema
`vogt-release-manifest.v1` (`source_sha`, `images.{core,merged_stack,voice}`
as `<repo>@<digest>`) and adds `image_digests`, `release_tags` and a
`promotion` block naming the `build.yml` run and `sha-` tag the digests came
from (`rebuilt: false`). A deployment can match `source_sha` and the three
digests against the receipt of the development deploy that ran them, and
refuse anything else.

**Failure modes, all fail-closed — a release never falls back to a rebuild:**

| Symptom | Cause | Recovery |
| ------- | ----- | -------- |
| `build.yml never ran for <sha> on main` | the tagged commit only touched docs (`build.yml` ignores `docs/**` and `*.md`), or a newer push cancelled its build before it started | tag the commit `build.yml` built (normally the bump), or dispatch `build.yml` on `main` while that commit is its head; then re-run the release |
| `did not publish every image` | an image job of that `build.yml` run failed or was cancelled | `gh run rerun <id> --failed`, then re-run the failed release jobs |
| `<repo>:sha-<short> is not in the registry` | the tag was never pushed or has been pruned | as above |
| `has no SBOM / Provenance attestation` | the digest was not pushed by `build.yml` | as above |
| `<repo>:<tag> resolves to <x>, not the promoted <y>` | the retag did not preserve the digest | do not deploy the tag; pin `@<digest>` from the manifest |

The tag-time `release.yml` run is idempotent: re-running it re-resolves the
same digests and re-points the same tags.

The shell is a remote WebView onto whichever deployed stack the user picks
on-device at first launch, so a server or PWA release reaches installed
phones without a new APK. The shell's lifecycle/connectivity/voice
validation — the emulator instrumentation suite and the device / Play
pre-launch checklists — is in
[`mobile-release-validation.md`](mobile-release-validation.md).

Publishing is not deploying: a release changes nothing you run until you pin
its digests (§6). Because a release digest *is* a `main` build digest, a
deployment already running the `sha-` build of the tagged commit is already
running the release; only its pin's spelling changes.

Pushes to `main` are **builds, not releases**. `build.yml` publishes the same
three images tagged `sha-<commit>` (with SBOM and provenance) and the
demo image as `main` and `main-<commit>`. No semver tag is created and
`latest` does not move, so "which build is that?" stays answerable. Pin the
release family for a deployment; a `sha-` image is a way to run a specific
commit, not a version. One visible consequence of promoting a `main` build:
the stack's build metadata names `main` as its source ref (with the tagged
commit's sha and the release version), not the `vX.Y.Z` tag.
