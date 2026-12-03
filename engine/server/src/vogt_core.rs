//! The front door's view of vogt-core.
//!
//! The merged product publishes one port, and this engine is what listens on
//! it. Vogt's core runs beside it on loopback and is never published;
//! everything a client asks of the core arrives here first:
//!
//! | Front door | vogt-core | Auth |
//! |---|---|---|
//! | `/api/vogt/*` | `/api/*` | the caller's own core credential, forwarded |
//! | `/mcp` | `/mcp` | the client's own core token, forwarded untouched |
//! | `/api/auth/login`, `/api/install/*` | the same | none — the core self-gates |
//! | `/version`, `/connection-info`, `/health/{ready,live}` | the same | none — these are the probes |
//!
//! Three decisions a future reader will ask about:
//!
//! **Why the core sees the caller's own credential.** The core is the only
//! identity authority: a browser holds a session minted by a password login,
//! an agent holds an API token, and both are core tokens bound to an actor.
//! The bearer gate (`auth`) asks the core whose bearer it is, and `/api/vogt`
//! presents that same bearer, so the core's audit names the person or agent
//! who acted and never a shared proxy identity. The one exception is the
//! optional break-glass `ENGINE_TOKEN`, which has no actor of its own and is
//! lent the stack secret's — the one credential the two halves share.
//!
//! **Why the body is streamed rather than buffered.** `/mcp` is streamable
//! HTTP: a response is an SSE stream that stays open. Reading it to completion
//! before answering would turn every tool call into a hang.
//!
//! **Why an absent core is not a failure of this process.** The engine owns
//! PTYs. If the core is down, sessions must keep running and the
//! surfaces that need it say so in as many words — so these routes
//! answer 503 with a named reason, and readiness reports the outage without
//! declaring this container unready. See `api::check_vogt_core`.

use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    extract::{Request, State},
    http::{header, HeaderName, HeaderValue, StatusCode, Uri},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

use crate::app::AppState;
use crate::auth::AuthorizedIdentity;
use crate::config::Config;
use crate::core_auth::{CoreIdentity, ResolveError};
use crate::events::ServerEvent;
use crate::observability::{RequestId, REQUEST_ID_HEADER};

/// Front-door mount points. Public so the router and its tests name the same
/// strings, and so a change to one is a change to both.
pub const API_PREFIX: &str = "/api/vogt";

/// How many `/api/vogt/*` requests this door will have open against the core
/// at once, across both pools below. Beyond a pool's share a caller is told
/// `503` with a `Retry-After` rather than queued.
///
/// A cap and not a queue, because the core cannot cancel work: a request the
/// browser has abandoned still runs to completion there. On 2026-09-05 one
/// slow read, re-asked every 8 s by every open tab, stacked twenty-odd
/// copies of itself in the core's thread pool until `/api/sessions` and
/// `/mcp` were minutes behind it. Shedding at the door is what keeps
/// a slow read a slow read. The number is well above what a few tabs need
/// at once and well below the core's own thread pool, so a burst is refused
/// here before it can starve the core's other callers. `/mcp` is not capped:
/// its responses can be long-lived streams, and an agent's own tool call is
/// the thing the badges must not crowd out.
///
/// The total is split rather than shared (WI-1224). With one pool of 16 a
/// burst of badge and aggregate reads — each one second or more in the core,
/// and every tab asking at once — took every slot, and the cheap reads the
/// shell needs to draw at all (`sessions`, `preferences`) were shed behind
/// them. Heavy reads now get [`HEAVY_READS_IN_FLIGHT`] of the slots and
/// everything else the rest, so a flood of one kind cannot shed the other.
pub const PROXIED_READS_IN_FLIGHT: usize = HEAVY_READS_IN_FLIGHT + LIGHT_READS_IN_FLIGHT;

/// Slots for the aggregate reads named in [`HEAVY_READ_PATHS`]. Small: the
/// core serves them one at a time anyway (a single process), so a
/// fifth concurrent copy only waits behind the first four, and the core
/// shares one computation between concurrent badge reads.
pub const HEAVY_READS_IN_FLIGHT: usize = 4;

/// Slots for every other `/api/vogt/*` request: point reads, lists, writes.
pub const LIGHT_READS_IN_FLIGHT: usize = 12;

/// Core paths (after the `/api/vogt` → `/api` mapping) whose answer is an
/// aggregate over the whole estate, and so cost the core a second or more
/// where a point read costs milliseconds. Matched exactly, without the query.
pub const HEAVY_READ_PATHS: [&str; 5] = [
    "/api/place/metrics",
    "/api/backlog",
    "/api/bugs",
    "/api/board/list",
    "/api/inbox",
];

/// Which of the door's two in-flight pools a forwarded core path draws from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadPool {
    /// An aggregate read; see [`HEAVY_READ_PATHS`].
    Heavy,
    /// Everything else.
    Light,
}

impl ReadPool {
    /// Classify a core path (already mapped from `/api/vogt` to `/api`).
    pub fn for_core_path(path: &str) -> Self {
        let path = path.trim_end_matches('/');
        if HEAVY_READ_PATHS.contains(&path) {
            Self::Heavy
        } else {
            Self::Light
        }
    }

    fn capacity(self) -> usize {
        match self {
            Self::Heavy => HEAVY_READS_IN_FLIGHT,
            Self::Light => LIGHT_READS_IN_FLIGHT,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Heavy => "heavy",
            Self::Light => "light",
        }
    }
}

/// What a shed caller is told to wait before asking again, in seconds.
const RETRY_AFTER_SECONDS: &str = "2";

/// The `error.code` a shed response carries, and nothing else does. A
/// `Retry-After` alone cannot tell a shed from an outage: the gate's "the core
/// could not be asked about this bearer" `503` carries one too. The PWA reads
/// this to render "busy, asking again" rather than "Vogt is down" (WI-1224).
pub const BUSY_CODE: &str = "front_door_busy";
pub const MCP_PREFIX: &str = "/mcp";

/// The core's own prefixes, which the ones above map onto.
const CORE_API_PREFIX: &str = "/api";
const CORE_READY_PATH: &str = "/health/ready";
/// Under the core's `/api`: who a bearer is, as the core decides it.
const CORE_WHOAMI_PATH: &str = "/auth/whoami";
/// The password login, under the core's `/api`. Open on this door for the
/// reason the install surface is: it exists for a caller with no credential.
pub const LOGIN_PATH: &str = "/api/auth/login";
/// The one core route whose success must also drop the caller from this
/// door's identity cache, so a revoked session stops here as well as there.
const CORE_LOGOUT_PATH: &str = "/api/auth/logout";

/// Vogt's unauthenticated probes. Served here, at the same paths, by
/// the process that publishes the port — which is this one. Before this they
/// were not routed at all and the PWA catch-all answered them with
/// `index.html` at 200.
pub const PROBE_PATHS: [&str; 4] = [
    "/version",
    "/connection-info",
    "/health/ready",
    "/health/live",
];

/// How this door tells the core where clients actually arrive.
///
/// The core renders `connect` and `/connection-info`; it cannot know this
/// door's address or mount points, and inventing them is what made `connect`
/// hand out an unreachable URL. It honours these only when configured
/// as `fronted` — and they are **stripped from every inbound request** below,
/// so what reaches the core is what this process said and never what a caller
/// claimed.
const IDENTITY_HEADERS: [&str; 3] = ["x-vogt-public-url", "x-vogt-api-path", "x-vogt-mcp-path"];

/// Headers that describe one hop and must not be copied to the next. Listed
/// rather than derived because `reqwest` sets its own and a copied
/// `content-length` or `transfer-encoding` contradicts the body we actually
/// send.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub struct VogtCore {
    client: reqwest::Client,
    base: String,
    /// The stack secret. Not injected for anybody: `/api/vogt` presents each
    /// caller's own credential. It is what this engine's own reads use — the
    /// event feed it follows — and what the break-glass token is lent.
    fallback_token: Option<crate::secret::Secret<String>>,
    /// The address this door is published at, stated to the core on every
    /// forwarded request. `None` when nobody has configured one, in
    /// which case nothing is stated and the core answers for itself — an
    /// exposure value carries no default, and a URL this process
    /// guessed would be wrong in exactly the deployment the field exists for.
    public_url: Option<String>,
    /// The in-flight cap for the aggregate reads; see `HEAVY_READS_IN_FLIGHT`.
    heavy_in_flight: Arc<tokio::sync::Semaphore>,
    /// The in-flight cap for every other `/api/vogt/*` request; see
    /// `LIGHT_READS_IN_FLIGHT`.
    light_in_flight: Arc<tokio::sync::Semaphore>,
}

impl VogtCore {
    /// Build the proxy, or don't, and say which by returning `None`.
    ///
    /// An engine with no core configured is a supported deployment: it is
    /// the engine as it shipped, and it is required to keep working.
    pub fn from_config(cfg: &Config) -> Option<Arc<Self>> {
        let base = cfg
            .vogt_core_url
            .as_ref()?
            .trim_end_matches('/')
            .to_string();
        let client = reqwest::Client::builder()
            // No overall timeout: `/mcp` responses are long-lived SSE streams
            // and a deadline on the whole request would cut them. The connect
            // timeout is what protects against a core that is not listening.
            .connect_timeout(Duration::from_secs(2))
            // A proxy hands redirects to its client rather than resolving
            // them, so the client sees the location the core actually sent.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok()?;
        Some(Arc::new(Self {
            client,
            base,
            fallback_token: cfg.vogt_core_token.clone(),
            public_url: cfg.public_url.clone(),
            heavy_in_flight: Arc::new(tokio::sync::Semaphore::new(HEAVY_READS_IN_FLIGHT)),
            light_in_flight: Arc::new(tokio::sync::Semaphore::new(LIGHT_READS_IN_FLIGHT)),
        }))
    }

    /// Is the core answering, and what did it say?
    ///
    /// Deliberately reads `/health/ready` rather than any port-is-open check:
    /// the core reports its applied schema version there, and "listening but
    /// mid-migration" is the state worth telling an operator about.
    pub async fn probe(&self) -> (bool, String) {
        let url = format!("{}{CORE_READY_PATH}", self.base);
        let request = self
            .client
            .get(&url)
            .timeout(Duration::from_secs(2))
            .send()
            .await;
        match request {
            Ok(response) => {
                let status = response.status();
                let detail = response
                    .json::<serde_json::Value>()
                    .await
                    .ok()
                    .and_then(|body| {
                        let applied = body.get("observed_schema_version")?.to_string();
                        let declared = body.get("declared_schema_version")?.to_string();
                        Some(format!("schema {applied} of {declared}"))
                    })
                    .unwrap_or_else(|| status.to_string());
                if status.is_success() {
                    (true, format!("ready ({detail})"))
                } else {
                    (false, format!("not ready: {status} ({detail})"))
                }
            }
            Err(e) => (false, format!("unreachable: {}", terse(&e))),
        }
    }

    /// Ask the core whose bearer this is.
    ///
    /// `Ok(identity)` when the core recognises it; `Err(Rejected)` when the
    /// core answered 401 or 403 — it is not a credential here; and
    /// `Err(Unavailable)` for everything else, because a core that is down
    /// says nothing about the credential and must not be reported as if it
    /// had. The bearer is forwarded exactly as the caller sent it: this is
    /// the one request where the credential *is* the question.
    pub async fn whoami(&self, bearer: &str) -> std::result::Result<CoreIdentity, ResolveError> {
        let url = format!("{}{CORE_API_PREFIX}{CORE_WHOAMI_PATH}", self.base);
        let response = self
            .client
            .get(&url)
            .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .map_err(|e| ResolveError::Unavailable(terse(&e).to_string()))?;
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            // The core's diagnosis (WI-5135), read leniently: a body that
            // does not parse still leaves the refusal a refusal.
            let body = response.bytes().await.unwrap_or_default();
            return Err(ResolveError::Rejected(
                crate::core_auth::Rejection::from_core_body(&body),
            ));
        }
        if !status.is_success() {
            return Err(ResolveError::Unavailable(format!(
                "the core answered {status} to whoami"
            )));
        }
        response.json::<CoreIdentity>().await.map_err(|e| {
            ResolveError::Unavailable(format!(
                "the core's whoami answer did not parse: {}",
                terse(&e)
            ))
        })
    }

    /// One page of the core's `events.list` feed, on the engine's own behalf.
    ///
    /// Unlike everything else here this is not a proxy: no browser asked for
    /// it, so there is no caller identity to map and the deployment-wide
    /// `vogt_core_token` is the only credential available. A front door with
    /// no fallback token configured cannot read the feed at all, and says so
    /// rather than sending an unauthenticated request the core will refuse.
    ///
    /// Returns `(events, next_cursor)`. The core orders by `seq` ascending
    /// and returns the caller's own cursor when the page is empty, so a
    /// poller built on this never rewinds — see `list_events` in
    /// `services/history.py`, which is where that guarantee is made.
    pub async fn events_after(
        &self,
        cursor: u64,
        limit: u32,
    ) -> std::result::Result<(Vec<serde_json::Value>, u64), String> {
        let token = self
            .fallback_token
            .as_ref()
            .map(|t| t.expose().as_str())
            .ok_or("no vogt_core_token is configured for this front door")?;
        let url = format!(
            "{}{CORE_API_PREFIX}/events?after={cursor}&limit={limit}",
            self.base
        );
        let response = self
            .client
            .get(&url)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(|e| terse(&e).to_string())?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!("the core answered {status}"));
        }
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| format!("the core's answer did not parse: {}", terse(&e)))?;
        let events = body
            .get("events")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        // Falling back to the cursor we sent, never to 0: a malformed answer
        // must not rewind the feed and replay every event as new.
        let next = body
            .get("next_cursor")
            .and_then(|v| v.as_u64())
            .unwrap_or(cursor);
        Ok((events, next))
    }

    /// POST one core operation on the engine's own behalf, with the
    /// deployment's `vogt_core_token` — like `events_after`, no caller asked,
    /// so there is no identity to map. `path` is under the core's `/api`.
    /// `Err` names why: no token, unreachable, or the core's status.
    pub async fn post_json(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> std::result::Result<(), String> {
        self.post_json_answer(path, body).await.map(|_| ())
    }

    /// [`Self::post_json`], keeping the core's JSON answer.
    pub async fn post_json_answer(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, String> {
        let token = self
            .fallback_token
            .as_ref()
            .map(|t| t.expose().as_str())
            .ok_or("no vogt_core_token is configured for this front door")?;
        let url = format!("{}{CORE_API_PREFIX}{path}", self.base);
        let response = self
            .client
            .post(&url)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .json(body)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| terse(&e).to_string())?;
        let status = response.status();
        if status.is_success() {
            return Ok(response.json().await.unwrap_or(serde_json::Value::Null));
        }
        let said = response.text().await.unwrap_or_default();
        Err(format!(
            "the core answered {status}: {}",
            said.chars().take(300).collect::<String>()
        ))
    }

    /// GET one core read endpoint on the engine's own behalf, using the
    /// deployment's `vogt_core_token`. `path` is under the core's `/api`
    /// (and may include a query string).
    pub async fn get_json_answer(
        &self,
        path: &str,
    ) -> std::result::Result<serde_json::Value, String> {
        let token = self
            .fallback_token
            .as_ref()
            .map(|t| t.expose().as_str())
            .ok_or("no vogt_core_token is configured for this front door")?;
        let url = format!("{}{CORE_API_PREFIX}{path}", self.base);
        let response = self
            .client
            .get(&url)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| terse(&e).to_string())?;
        let status = response.status();
        if status.is_success() {
            return Ok(response.json().await.unwrap_or(serde_json::Value::Null));
        }
        let said = response.text().await.unwrap_or_default();
        Err(format!(
            "the core answered {status}: {}",
            said.chars().take(300).collect::<String>()
        ))
    }

    /// Forward one request to `upstream_path`, streaming both ways.
    ///
    /// `inject` is the core token to present as this request's credential, or
    /// `None` to hand the core whatever the caller sent — which is what `/mcp`
    /// and the probes want and what `/api/vogt` must never do.
    async fn forward(
        &self,
        upstream_path: &str,
        inject: Option<&str>,
        request: Request,
    ) -> Response {
        let query = request
            .uri()
            .query()
            .map(|q| format!("?{q}"))
            .unwrap_or_default();
        let url = format!("{}{upstream_path}{query}", self.base);

        let method = request.method().clone();
        let headers = request.headers().clone();
        // Whatever `access_log` decided this request is called — either the
        // caller's own id or the one minted for it. Stated to the core rather
        // than forwarded from the caller, for the same reason the identity
        // headers below are: what reaches the core is what this process said.
        let request_id = request
            .extensions()
            .get::<RequestId>()
            .map(|id| id.0.clone());
        let body = reqwest::Body::wrap_stream(request.into_body().into_data_stream());

        let mut outbound = self.client.request(method, &url);
        for (name, value) in headers.iter() {
            if is_hop_by_hop(name) || name == header::HOST {
                continue;
            }
            // The core is told who to trust by us, not by the caller: a
            // front-door token in this header would only ever be rejected.
            if inject.is_some() && name == header::AUTHORIZATION {
                continue;
            }
            // Where clients arrive is this process's fact, and a caller must
            // not be able to state it: `connect` renders a document meant to
            // be pasted beside a token, so a forwarded identity a caller chose
            // is a phishing primitive. Dropped unconditionally, then set from
            // configuration below.
            if is_identity_header(name) {
                continue;
            }
            // Dropped here and set below, so the core reads one id and it is
            // the one this door's own log line carries.
            if name == REQUEST_ID_HEADER {
                continue;
            }
            outbound = outbound.header(name, value);
        }
        if let Some(id) = request_id.as_deref() {
            outbound = outbound.header(REQUEST_ID_HEADER, id);
        }
        if let Some(token) = inject {
            outbound = outbound.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        if let Some(url) = self.public_url.as_deref() {
            outbound = outbound
                .header("x-vogt-public-url", url)
                .header("x-vogt-api-path", API_PREFIX)
                .header("x-vogt-mcp-path", MCP_PREFIX);
        }
        outbound = outbound.body(body);

        match outbound.send().await {
            Ok(response) => {
                let status = response.status();
                let mut out = Response::builder().status(status);
                if let Some(headers_mut) = out.headers_mut() {
                    for (name, value) in response.headers().iter() {
                        if is_hop_by_hop(name) || name == header::CONTENT_LENGTH {
                            continue;
                        }
                        headers_mut.append(name.clone(), value.clone());
                    }
                }
                out.body(Body::from_stream(response.bytes_stream()))
                    .unwrap_or_else(|_| unavailable("the core's answer could not be relayed"))
            }
            Err(e) => bad_gateway(&format!("vogt-core did not answer: {}", terse(&e))),
        }
    }
}

fn is_hop_by_hop(name: &HeaderName) -> bool {
    HOP_BY_HOP.contains(&name.as_str())
}

/// Does this header claim to state where clients arrive? See `IDENTITY_HEADERS`
/// for why a caller is never allowed to.
fn is_identity_header(name: &HeaderName) -> bool {
    IDENTITY_HEADERS.contains(&name.as_str())
}

/// `reqwest`'s `Display` includes the full URL, which carries the loopback
/// port and every query parameter. A client is told what went wrong, not
/// where the core lives.
fn terse(error: &reqwest::Error) -> &'static str {
    if error.is_connect() {
        "connection refused"
    } else if error.is_timeout() {
        "timed out"
    } else if error.is_body() || error.is_decode() {
        "the response body ended early"
    } else {
        "the request failed"
    }
}

// -- handlers ---------------------------------------------------------------

/// `/api/vogt/*` → the core's `/api/*`, with the caller's paired core token
/// injected.
///
/// The identity comes from the request extension `require_bearer` inserted
/// after it authorized the caller; there is no second look at the incoming
/// credential here, and there must not be one.
pub async fn api(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let Some(core) = state.vogt_core.as_ref() else {
        return not_configured();
    };

    // Refuse dot-segment traversal. axum's `/api/vogt/{*path}`
    // matches raw `..`/`%2e%2e` segments, and map_prefix string-substitutes,
    // so `GET /api/vogt/../health/ready` would reach core paths outside `/api`
    // with the injected core token attached. The core token is exactly what
    // this handler adds, so this is where the guard belongs.
    if has_dot_segment(request.uri().path()) {
        return refusal(
            StatusCode::BAD_REQUEST,
            "forwarded path must not contain '.' or '..' segments",
        );
    }

    let identity = request.extensions().get::<AuthorizedIdentity>().cloned();
    // The caller's own credential — the bearer the core resolved to them —
    // or, for the break-glass token, the stack secret it borrows. There is
    // no third source: the core sees exactly who acted, or nobody does.
    let injected = identity
        .as_ref()
        .and_then(|caller| caller.core_bearer.clone());
    let injected = injected.as_ref().map(|t| t.expose().as_str());

    let Some(injected) = injected else {
        // Nothing to present. Forwarding anyway would send an unauthenticated
        // request to the core and return its 401 as if the caller had got
        // something wrong, so say what is actually missing.
        return unavailable(&match identity.as_ref() {
            Some(caller) => format!(
                "\"{}\" carries no vogt-core credential, and no stack secret \
                 (vogt_core_token) is configured for this front door to lend it",
                caller.name
            ),
            None => "this request carries no identity, and no stack secret \
                     (vogt_core_token) is configured for this front door"
                .to_string(),
        });
    };

    let path = map_prefix(request.uri(), API_PREFIX, CORE_API_PREFIX);
    // Held until the core has started answering, which for `/api/*` is
    // when the work is done; the body that follows is a JSON document, not
    // a stream. `try_acquire` rather than `acquire`: waiting here is the
    // queue this cap exists to refuse. The pool is chosen by path, so a
    // flood of aggregate reads is shed from its own slots and never from
    // the ones a session list or a preference read needs.
    let pool = ReadPool::for_core_path(&path);
    let semaphore = match pool {
        ReadPool::Heavy => &core.heavy_in_flight,
        ReadPool::Light => &core.light_in_flight,
    };
    let Ok(_permit) = Arc::clone(semaphore).try_acquire_owned() else {
        return busy(pool);
    };
    let is_logout = path == CORE_LOGOUT_PATH;
    let response = core.forward(&path, Some(injected), request).await;
    if is_logout && response.status().is_success() {
        // The core has revoked the credential; forget what it resolved to,
        // so the next request with it is refused here rather than served
        // from the cache until the TTL.
        state.core_identities.evict(injected);
    }
    response
}

/// The password login, passed through untouched.
///
/// Same trust story as the install surface: the core owns the credential
/// check, the throttle and the audit row, and a browser that holds no
/// session yet is exactly the caller this route exists for. Nothing is
/// injected — a login attributed to the stack secret would put the wrong
/// name on the session it mints.
pub async fn login(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let Some(core) = state.vogt_core.as_ref() else {
        return not_configured();
    };
    let path = request.uri().path().to_string();
    core.forward(&path, None, request).await
}

/// `/mcp` → the core's `/mcp`, credential untouched.
///
/// Unchanged by the per-token mapping above, and deliberately: the credential
/// on an MCP request is already a core token bound to an actor.
pub async fn mcp(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let Some(core) = state.vogt_core.as_ref() else {
        return not_configured();
    };
    let path = map_prefix(request.uri(), MCP_PREFIX, MCP_PREFIX);
    core.forward(&path, None, request).await
}

/// The first-run install surface, passed through untouched.
///
/// Same trust story as `/mcp`: the core is the sole authority. Its bootstrap
/// answers only while its token store holds no tokens at all and refuses with
/// `install_closed` the moment one exists, so the door adds no gate of its
/// own here — a browser that has no credential yet is exactly the caller this
/// surface exists for. Nothing is injected either: a bootstrap attributed to
/// the deployment's shared pairing would put the wrong name on the first
/// operator, and a later wizard step may present the caller's own core token,
/// which must reach the core exactly as `/mcp`'s credentials do.
pub const INSTALL_PATHS: [&str; 2] = ["/api/install/status", "/api/install/bootstrap"];

pub async fn install(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let Some(core) = state.vogt_core.as_ref() else {
        return not_configured();
    };
    let path = request.uri().path().to_string();
    core.forward(&path, None, request).await
}

/// The unauthenticated probes, at the same paths, answered by the core.
///
/// `AGENTS.md` and `connect` both advertise these as the way to discover a
/// Vogt instance without a credential, and behind this door they were not
/// routed at all: the PWA catch-all answered them with `index.html` at **200**
/// A caller could not tell from the status that it had been handed a
/// web page, which is why the rule is now that a probe is served or refused and
/// never answered by a fallback. It broke `vogt-mcp-remote` at launch and made
/// a healthy `/mcp` look like a dead server.
///
/// Unauthenticated, like `/mcp` and for the plainer reason: a probe that needs
/// a token is not a probe, and a compose healthcheck calls one.
///
/// `/connection-info` is not synthesised here. The core renders it — and
/// `connect` with it — against the identity `forward` states on every request,
/// so the hundred lines of prose and JSON that make up a client configuration
/// live in one place rather than being mirrored into this language.
pub async fn probe(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let Some(core) = state.vogt_core.as_ref() else {
        return not_configured();
    };
    let path = request.uri().path().to_string();
    core.forward(&path, None, request).await
}

fn map_prefix(uri: &Uri, from: &str, to: &str) -> String {
    let path = uri.path();
    match path.strip_prefix(from) {
        Some(rest) => format!("{to}{rest}"),
        None => path.to_string(),
    }
}

/// Whether any `/`-separated segment of a raw request path is a dot segment
/// (`.`/`..`), including percent-encoded forms (`%2e`, `%2E`). Used to refuse
/// proxy-prefix escapes before the path is string-substituted and
/// reqwest normalises it.
fn has_dot_segment(raw_path: &str) -> bool {
    raw_path.split('/').any(|seg| {
        let decoded = seg.to_ascii_lowercase().replace("%2e", ".");
        decoded == "." || decoded == ".."
    })
}

// -- refusals, each with a reason ----------------------------------

/// Too many requests of one kind already open against the core. A refusal
/// with a reason, a `Retry-After` and the `BUSY_CODE`, so a client that backs
/// off can, one that does not is at least not queued, and neither mistakes a
/// door that is busy for a core that is gone.
fn busy(pool: ReadPool) -> Response {
    let reason = format!(
        "this front door already has {} {} requests open against vogt-core; retry shortly",
        pool.capacity(),
        pool.label()
    );
    let mut response = coded_refusal(StatusCode::SERVICE_UNAVAILABLE, BUSY_CODE, &reason);
    if let Ok(value) = HeaderValue::from_str(RETRY_AFTER_SECONDS) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn not_configured() -> Response {
    unavailable("this front door has no vogt-core configured (VOGT_CORE_URL is unset)")
}

fn unavailable(reason: &str) -> Response {
    refusal(StatusCode::SERVICE_UNAVAILABLE, reason)
}

fn bad_gateway(reason: &str) -> Response {
    refusal(StatusCode::BAD_GATEWAY, reason)
}

fn refusal(status: StatusCode, reason: &str) -> Response {
    front_door_response(status, json!({ "error": { "message": reason } }))
}

/// A refusal a client is expected to tell apart by more than its status: the
/// same body as `refusal`, plus the `code` the core's own errors carry.
fn coded_refusal(status: StatusCode, code: &str, reason: &str) -> Response {
    front_door_response(
        status,
        json!({ "error": { "code": code, "message": reason } }),
    )
}

fn front_door_response(status: StatusCode, body: serde_json::Value) -> Response {
    let mut response = (status, Json(body)).into_response();
    // Says which half of the product refused, so an operator reading a 503 in
    // a browser console knows whether to look at the engine or the core.
    response.headers_mut().insert(
        HeaderName::from_static("x-vogt-front-door"),
        HeaderValue::from_static("engine"),
    );
    response
}

/// Everything the engine can say about the core without asking it, for
/// `/api/config` and the absent-state views built on it.
pub fn public_status(state: &AppState) -> serde_json::Value {
    json!({
        "configured": state.vogt_core.is_some(),
        "api_prefix": API_PREFIX,
        "mcp_prefix": MCP_PREFIX,
    })
}

// -- republishing the core's changes onto this stream -------------

/// How often the front door asks vogt-core what has changed.
///
/// A poll and not a subscription, because the core's feed is a cursor
/// (`events.list`, `after` + `limit`) and not a stream. The client-side
/// difference is what matters: one poll here, in one process, replaces every
/// open board polling on its own, and what reaches the browser is a push on
/// the event stream it already has open. A surface can then say "live"
/// without it being a lie.
const EVENT_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// The page size one `events.list` read asks for.
const EVENT_POLL_LIMIT: u32 = 50;

/// The most pages one poll drains before it waits for the next tick.
///
/// A poll reads page after page until the core has nothing newer, so the
/// follower keeps up however fast the core writes. Before WI-2328 it read one
/// page of 50 per 5 s tick, a ceiling of 10 events/s. A busy estate's sweeps
/// alone run past that, so the follower fell behind and stayed behind,
/// re-delivering hours-old changes to every browser at exactly 10/s, and
/// each one made every open board and badge read again. This cap only bounds
/// one tick's work after a long outage; the next tick carries on from the
/// cursor, so nothing is skipped.
const EVENT_POLL_MAX_PAGES: usize = 40;

/// The seq of the newest event in the core's feed, or 0 when it is empty.
///
/// The feed has no "latest" read: `events.list` pages forward from a cursor,
/// and `next_cursor` is the seq of the last row returned. This used to ask
/// for one event after 0 and keep that cursor, which is the *oldest* event,
/// so every engine start replayed the core's whole history onto the stream
/// (81,000 events on prod, 2026-10-24; at the old 10/s ceiling a replay
/// outlasted the time between restarts, which is why prod ran permanently
/// behind). "Are there events after x?" is true below the head and false at
/// or above it, so a doubling search then a bisection finds it in about
/// 2·log2(head) one-event reads.
async fn find_head<F, Fut>(mut fetch: F) -> std::result::Result<u64, String>
where
    F: FnMut(u64) -> Fut,
    Fut: std::future::Future<Output = std::result::Result<(Vec<serde_json::Value>, u64), String>>,
{
    let mut has_after = async |after: u64| -> std::result::Result<bool, String> {
        Ok(!fetch(after).await?.0.is_empty())
    };
    if !has_after(0).await? {
        return Ok(0);
    }
    // Invariant: events exist after `lo`, none after `hi`.
    let (mut lo, mut hi) = (0u64, 1u64);
    while has_after(hi).await? {
        lo = hi;
        hi = hi.saturating_mul(2);
    }
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if has_after(mid).await? {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    Ok(hi)
}

/// Read everything after `cursor`, page by page, up to `max_pages` pages.
///
/// Returns the events in order and the cursor after the last one read. A
/// page shorter than `limit` means the core has nothing newer. A failed read
/// returns what was read before it, with the cursor after that, so the next
/// tick retries from there.
async fn drain_events<F, Fut>(
    mut cursor: u64,
    limit: u32,
    max_pages: usize,
    mut fetch: F,
) -> (Vec<serde_json::Value>, u64)
where
    F: FnMut(u64, u32) -> Fut,
    Fut: std::future::Future<Output = std::result::Result<(Vec<serde_json::Value>, u64), String>>,
{
    let mut out = Vec::new();
    for _ in 0..max_pages {
        let Ok((events, next)) = fetch(cursor, limit).await else {
            break;
        };
        let short = events.len() < limit as usize;
        out.extend(events);
        // A core that answers with no progress has nothing newer, whatever
        // the page length says; stop rather than spin on the same cursor.
        let stalled = next <= cursor;
        cursor = next.max(cursor);
        if short || stalled {
            break;
        }
    }
    (out, cursor)
}

/// Follow vogt-core's event feed and republish onto the engine's bus.
///
/// Starts from the core's *current* head rather than from zero: an event
/// stream is for what happens next, and replaying an estate's history into a
/// live UI at boot would be indistinguishable from everything changing at
/// once. A restart therefore misses whatever happened while the engine was
/// down — which is correct for a notification, and is why nothing in the
/// product treats this stream as a record. `events.list` is the record.
pub fn spawn_event_follower(state: Arc<AppState>) {
    let Some(core) = state.vogt_core.clone() else {
        return;
    };
    if core.fallback_token.is_none() {
        // Without a core token the feed cannot be read, and asking anyway
        // would produce a 401 every five seconds for as long as the process
        // lives.
        tracing::info!("vogt event follower not started: no core token configured");
        return;
    }
    Arc::clone(&state.boot_tasks).spawn("vogt-event-follower", async move {
        // Start at the head. Retried rather than falling back to 0: the core
        // usually restarts with the engine, and a cursor of 0 replays its
        // whole history onto every open client (WI-2328).
        let mut cursor = loop {
            match find_head(|after| core.events_after(after, 1)).await {
                Ok(head) => break head,
                Err(detail) => {
                    tracing::info!(%detail, "vogt event follower: head not readable yet, retrying");
                    tokio::time::sleep(EVENT_POLL_INTERVAL).await;
                }
            }
        };
        loop {
            tokio::time::sleep(EVENT_POLL_INTERVAL).await;
            // A core that is down is not an error here: the surfaces report
            // their own outage, and the cursor is kept so the first
            // successful poll after it returns catches up.
            let (events, next) = drain_events(
                cursor,
                EVENT_POLL_LIMIT,
                EVENT_POLL_MAX_PAGES,
                |after, limit| core.events_after(after, limit),
            )
            .await;
            for event in events {
                let Some(kind) = event.get("kind").and_then(|v| v.as_str()) else {
                    continue;
                };
                state.bus.publish(ServerEvent::VogtChanged {
                    kind: kind.to_string(),
                    entity_kind: event
                        .get("entity_kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    entity_id: event
                        .get("entity_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    seq: event
                        .get("seq")
                        .and_then(|v| v.as_i64())
                        .unwrap_or_default(),
                    // The per-kind payload, verbatim, so an agent-task trigger
                    // can match on what changed and not only that
                    // something did. A malformed or absent summary becomes
                    // `null`, which the matcher treats as "no fields to match".
                    summary: event
                        .get("summary")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                });
            }
            cursor = next;
        }
    });
}

#[cfg(test)]
mod drain_tests {
    use super::drain_events;
    use serde_json::json;
    use std::cell::RefCell;

    type Page = std::future::Ready<Result<(Vec<serde_json::Value>, u64), String>>;

    /// A fake core holding `total` events with seqs 1..=total.
    fn core(total: u64) -> impl Fn(u64, u32) -> Page {
        move |after, limit| {
            let end = (after + u64::from(limit)).min(total);
            let events = (after + 1..=end)
                .map(|seq| json!({ "kind": "sweep.completed", "seq": seq }))
                .collect();
            std::future::ready(Ok((events, end.max(after))))
        }
    }

    /// A core whose feed holds seqs 1..=head, answering one-event reads.
    fn one_after(head: u64, calls: &RefCell<u32>) -> impl FnMut(u64) -> Page + '_ {
        move |after| {
            *calls.borrow_mut() += 1;
            let events = if after < head {
                vec![json!({ "seq": after + 1 })]
            } else {
                vec![]
            };
            std::future::ready(Ok((events, after.max(after.min(head)))))
        }
    }

    #[tokio::test]
    async fn the_head_is_the_newest_event_not_the_oldest() {
        // The old start read one event after 0 and kept seq 1, so every
        // engine start replayed 81,264 events on prod (WI-2328).
        for head in [1, 2, 3, 7, 64, 65, 81_264] {
            let calls = RefCell::new(0);
            assert_eq!(
                super::find_head(one_after(head, &calls)).await,
                Ok(head),
                "head {head}"
            );
            assert!(
                *calls.borrow() <= 2 * (64 - head.leading_zeros()) + 2,
                "head {head}: {} reads",
                calls.borrow()
            );
        }
    }

    #[tokio::test]
    async fn an_empty_feed_starts_at_zero() {
        let calls = RefCell::new(0);
        assert_eq!(super::find_head(one_after(0, &calls)).await, Ok(0));
        assert_eq!(*calls.borrow(), 1);
    }

    #[tokio::test]
    async fn a_core_that_is_not_up_is_an_error_not_zero() {
        let result = super::find_head(|_| {
            std::future::ready(Err::<(Vec<serde_json::Value>, u64), _>(
                "core away".to_string(),
            ))
        })
        .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn a_backlog_is_drained_in_one_poll() {
        // 1,700 events behind: the old one-page poll took 34 ticks (170 s)
        // and never caught up with a core writing faster than 10/s.
        let (events, cursor) = drain_events(0, 50, 40, core(1_700)).await;
        assert_eq!(events.len(), 1_700);
        assert_eq!(cursor, 1_700);
    }

    #[tokio::test]
    async fn an_idle_core_costs_one_read() {
        let calls = RefCell::new(0);
        let fake = core(10);
        let (events, cursor) = drain_events(10, 50, 40, |a, l| {
            *calls.borrow_mut() += 1;
            fake(a, l)
        })
        .await;
        assert!(events.is_empty());
        assert_eq!(cursor, 10);
        assert_eq!(*calls.borrow(), 1);
    }

    #[tokio::test]
    async fn the_page_cap_bounds_one_tick_and_the_cursor_resumes() {
        let (events, cursor) = drain_events(0, 50, 3, core(1_000)).await;
        assert_eq!(events.len(), 150);
        assert_eq!(cursor, 150);
        let (rest, cursor) = drain_events(cursor, 50, 40, core(1_000)).await;
        assert_eq!(rest.len(), 850);
        assert_eq!(cursor, 1_000);
    }

    #[tokio::test]
    async fn a_failed_read_keeps_what_was_read() {
        let calls = RefCell::new(0);
        let fake = core(500);
        let (events, cursor) = drain_events(0, 50, 40, |a, l| {
            *calls.borrow_mut() += 1;
            if *calls.borrow() == 3 {
                return std::future::ready(Err("core away".to_string()));
            }
            fake(a, l)
        })
        .await;
        assert_eq!(events.len(), 100);
        assert_eq!(cursor, 100);
    }

    #[tokio::test]
    async fn a_core_that_makes_no_progress_does_not_spin() {
        let calls = RefCell::new(0);
        let (events, cursor) = drain_events(7, 50, 40, |a, _| {
            *calls.borrow_mut() += 1;
            let full: Vec<_> = (0..50).map(|i| json!({ "kind": "x", "seq": i })).collect();
            std::future::ready(Ok((full, a)))
        })
        .await;
        assert_eq!(events.len(), 50);
        assert_eq!(cursor, 7);
        assert_eq!(*calls.borrow(), 1);
    }
}

#[cfg(test)]
mod dot_segment_tests {
    use super::has_dot_segment;

    #[test]
    fn rejects_dot_segments_including_encoded() {
        for p in [
            "/api/vogt/../health/ready",
            "/api/vogt/%2e%2e/health/ready",
            "/api/vogt/foo/../bar",
            "/api/vogt/%2E%2E/x",
            "/api/vogt/.",
        ] {
            assert!(has_dot_segment(p), "{p} should be rejected");
        }
    }

    #[test]
    fn allows_ordinary_paths() {
        for p in [
            "/api/vogt/work/list",
            "/api/vogt/projects/my.project/brief",
            "/api/vogt/a..b/c",
        ] {
            assert!(!has_dot_segment(p), "{p} should be allowed");
        }
    }
}

#[cfg(test)]
mod read_pool_tests {
    use super::{ReadPool, HEAVY_READ_PATHS};

    #[test]
    fn aggregate_reads_draw_from_the_heavy_pool() {
        for path in HEAVY_READ_PATHS {
            assert_eq!(ReadPool::for_core_path(path), ReadPool::Heavy, "{path}");
        }
        assert_eq!(
            ReadPool::for_core_path("/api/place/metrics/"),
            ReadPool::Heavy
        );
    }

    #[test]
    fn everything_else_draws_from_the_light_pool() {
        for path in [
            "/api/sessions",
            "/api/preferences",
            "/api/work",
            "/api/work/get",
            "/api/inbox/archive",
            "/api/backlogs",
            "/api/place",
        ] {
            assert_eq!(ReadPool::for_core_path(path), ReadPool::Light, "{path}");
        }
    }
}
