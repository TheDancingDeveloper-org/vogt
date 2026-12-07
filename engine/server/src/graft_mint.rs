//! Per-session graft tokens (WI-3229 item 1 / WI-3231 part 2).
//!
//! A pod used to clone with one engine-wide graft token. Now the engine holds
//! a *mint* token (`ENGINE_GRAFT_MINT_TOKEN_FILE`, a service-kind graft token
//! the engine never hands to a pod) and, when it creates a session's pod,
//! calls graft's `AdminService.MintToken` for a token of its own for that
//! session: subject `vogt-session-<id>`, the session id and work item stamped
//! on it, and scopes for the session's repo and line only. Graft enforces that
//! the minted token is a subset of the mint token on every axis, so the engine
//! cannot hand out more than it holds.
//!
//! An oversight session (D41 amendment, WI-4386) is the one exception: its
//! grant asks for `kind: "oversight"` and adds `mirror:bind`/`mirror:export`,
//! so it can create and change a mirror through the API. The engine marks a
//! grant from the session's recorded role only, never from the agent's own
//! request, so a worker's token stays an agent token with no mirror rights.
//!
//! The token reaches the pod in the bootstrap response, like the session
//! token: it is held in memory ([`crate::agent_stream::AgentAuth`]) from mint
//! until the pod's single bootstrap request, then written by the entrypoint to
//! a 0600 file. It is never an env value, an argument or a log field, and its
//! `Debug` is redacted.
//!
//! Lifetime: the TTL is the session's whole-session clock budget plus
//! [`TTL_SLACK_S`], capped at graft's 12 h `max_token_ttl_s`. It is the
//! backstop: when the session's pod is torn down (stop, kill, exit or remove)
//! the engine calls graft's `AdminService.RevokeToken` with its mint credential
//! (WI-3235), which refuses the token from then on. A revoke that fails is
//! logged and audited and never holds up the stop. A woken session gets a new
//! pod and so a new token.

use std::{future::Future, path::PathBuf, pin::Pin, time::Duration};

use tonic::{
    codegen::http::uri::PathAndQuery,
    metadata::{Ascii, MetadataValue},
    transport::{Channel, ClientTlsConfig, Endpoint},
    Code,
};
use uuid::Uuid;
use vogt_engine_contract::SessionBudget;

use crate::error::{ApiError, Result};

/// Graft's `max_token_ttl_s` default (12 h): the longest a minted token lives.
pub const MAX_TTL_S: u64 = 12 * 3600;
/// Added to the session's whole-session clock budget, so a token outlives the
/// budget watcher's stop by long enough for the session to land its work.
pub const TTL_SLACK_S: u64 = 30 * 60;

const MINT_PATH: &str = "/graft.v1.AdminService/MintToken";
const REVOKE_PATH: &str = "/graft.v1.AdminService/RevokeToken";
/// The graft protocol version this client speaks (`graft-protocol` header).
const PROTOCOL_VERSION: &str = "0.1";
const MINT_TIMEOUT: Duration = Duration::from_secs(15);

/// `graft.v1.MintTokenRequest`, hand-written from `graft.proto` so the engine
/// needs neither protoc nor an unpublished crate.
#[derive(Clone, PartialEq, prost::Message)]
pub struct MintTokenRequest {
    #[prost(string, tag = "1")]
    pub subject: String,
    #[prost(string, repeated, tag = "2")]
    pub scopes: Vec<String>,
    #[prost(uint64, tag = "3")]
    pub ttl_s: u64,
    #[prost(string, optional, tag = "4")]
    pub session: Option<String>,
    #[prost(string, optional, tag = "5")]
    pub work_item: Option<String>,
    /// The token kind asked for (D41 amendment, WI-4386): `oversight` only for
    /// an oversight session. Absent mints the engine's delegation kind.
    #[prost(string, optional, tag = "6")]
    pub kind: Option<String>,
}

/// `graft.v1.Token`. The derived `Debug` would print the token, so this type
/// is private to the module and only ever moved into a [`GraftToken`].
#[derive(Clone, PartialEq, prost::Message)]
struct TokenReply {
    #[prost(string, tag = "1")]
    token: String,
}

/// `graft.v1.RevokeTokenRequest`. Private for the same reason as
/// [`TokenReply`]: the derived `Debug` would print the token.
#[derive(Clone, PartialEq, prost::Message)]
struct RevokeTokenRequest {
    #[prost(string, tag = "1")]
    token: String,
}

/// `graft.v1.Empty`.
#[derive(Clone, PartialEq, prost::Message)]
struct Empty {}

/// A minted graft token. `Debug` and `Display` are redacted; the value leaves
/// only through [`GraftToken::expose`], into the bootstrap response.
#[derive(Clone, PartialEq, Eq)]
pub struct GraftToken(String);

impl GraftToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Debug for GraftToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GraftToken(<redacted>)")
    }
}

/// What a session's graft token must allow: its repo and line, its identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionGrant {
    /// The session the token is bound to: the core's `ses_...` id when the
    /// start carried one, else the engine's UUID. Graft compares it with
    /// `agent.session` on every write, so it must be the id the worker's
    /// brief names (WI-4124).
    pub session: String,
    pub repo: String,
    pub line: String,
    pub work_item: Option<String>,
    pub ttl_s: u64,
    /// Set only for an oversight session (D41 amendment, WI-4386). Its token
    /// is the `oversight` kind and may hold `mirror:bind`.
    pub oversight: bool,
}

impl SessionGrant {
    /// The grant for one session's pod. The session id, `repo` and `line` must
    /// be plain names: they are spliced into the subject and scope strings.
    pub fn new(
        session: impl Into<String>,
        repo: &str,
        line: &str,
        work_item: Option<&str>,
        budget: Option<&SessionBudget>,
    ) -> Result<Self> {
        let session = session.into();
        for (what, value) in [
            ("session", session.as_str()),
            ("repo", repo),
            ("line", line),
        ] {
            if !is_plain_name(value) {
                return Err(ApiError::BadRequest(format!(
                    "graft {what} {value:?} is not a plain name"
                )));
            }
        }
        Ok(Self {
            session,
            repo: repo.to_owned(),
            line: line.to_owned(),
            // The work item is a free-form label on the session; graft takes
            // only a short token without whitespace, and refuses the whole mint
            // otherwise. A label it would refuse is left off, not fatal.
            work_item: work_item
                .filter(|w| {
                    !w.is_empty()
                        && w.len() <= 128
                        && !w.chars().any(|c| c.is_whitespace() || c.is_control())
                })
                .map(str::to_owned),
            ttl_s: ttl_for(budget),
            oversight: false,
        })
    }

    /// Mark this grant as an oversight session's (D41 amendment, WI-4386):
    /// its token is minted as the `oversight` kind and carries the mirror
    /// grants. Worker grants never call this.
    pub fn for_oversight(mut self) -> Self {
        self.oversight = true;
        self
    }

    pub fn subject(&self) -> String {
        format!("vogt-session-{}", self.session)
    }

    /// The repo's read, write and drafts scopes and `land` on this line only.
    /// Never the base line, never another repo, never admin. An oversight
    /// session also holds `mirror:bind` and `mirror:export` (D41 amendment,
    /// WI-4386); its upstream stays bounded by the server's `allowed_hosts`.
    pub fn scopes(&self) -> Vec<String> {
        let repo = &self.repo;
        let mut scopes = vec![
            format!("repo:{repo}:read"),
            format!("repo:{repo}:write"),
            format!("repo:{repo}:drafts"),
            format!("repo:{repo}:land:{}", self.line),
        ];
        if self.oversight {
            scopes.push("mirror:bind".to_owned());
            scopes.push("mirror:export".to_owned());
        }
        scopes
    }

    fn request(&self) -> MintTokenRequest {
        MintTokenRequest {
            subject: self.subject(),
            scopes: self.scopes(),
            ttl_s: self.ttl_s,
            session: Some(self.session.clone()),
            work_item: self.work_item.clone(),
            kind: self.oversight.then(|| "oversight".to_owned()),
        }
    }
}

fn is_plain_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.len() <= 64
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Session budget plus slack, capped at [`MAX_TTL_S`]. A session with no
/// whole-session clock budget gets the cap.
pub fn ttl_for(budget: Option<&SessionBudget>) -> u64 {
    match budget
        .and_then(|b| b.session_wall_clock_minutes)
        .filter(|m| *m > 0)
    {
        Some(minutes) => (u64::from(minutes) * 60 + TTL_SLACK_S).min(MAX_TTL_S),
        None => MAX_TTL_S,
    }
}

pub type MintFuture<'a> = Pin<Box<dyn Future<Output = Result<GraftToken>> + Send + 'a>>;
pub type RevokeFuture<'a> = Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;

/// Mints graft tokens for sessions. The production implementation is
/// [`GrpcGraftMinter`]; tests substitute a fake.
pub trait GraftMinter: Send + Sync {
    fn mint<'a>(&'a self, grant: &'a SessionGrant) -> MintFuture<'a>;

    /// Revoke `token`, minted for `session`, now that its pod is gone: graft
    /// refuses it for writes from then on. Failure is the caller's to log; the
    /// token still expires on its own.
    fn revoke<'a>(&'a self, session: Uuid, token: &'a GraftToken) -> RevokeFuture<'a>;
}

/// The `AdminService` client for `MintToken` and `RevokeToken`.
pub struct GrpcGraftMinter {
    endpoint: String,
    token_file: PathBuf,
    channel: tokio::sync::OnceCell<Channel>,
}

impl GrpcGraftMinter {
    /// `endpoint` is graft's URL (`http://host:port`); `token_file` is the
    /// mounted mint token, read on every mint so a rotation needs no restart.
    pub fn new(endpoint: impl Into<String>, token_file: impl Into<PathBuf>) -> Self {
        Self {
            endpoint: endpoint.into(),
            token_file: token_file.into(),
            channel: tokio::sync::OnceCell::new(),
        }
    }

    /// The mounted mint token's path, for [`check_mint_token_file`].
    pub fn token_file(&self) -> &std::path::Path {
        &self.token_file
    }

    async fn channel(&self) -> Result<Channel> {
        self.channel
            .get_or_try_init(|| async {
                let mut endpoint = Endpoint::from_shared(self.endpoint.clone())
                    .map_err(|_| ApiError::Config("graft endpoint is not a valid URL".into()))?
                    .connect_timeout(MINT_TIMEOUT)
                    .timeout(MINT_TIMEOUT);
                if self.endpoint.starts_with("https://") {
                    endpoint = endpoint
                        .tls_config(ClientTlsConfig::new().with_webpki_roots())
                        .map_err(|_| ApiError::Config("graft endpoint TLS setup failed".into()))?;
                }
                Ok(endpoint.connect_lazy())
            })
            .await
            .cloned()
    }

    async fn read_mint_token(&self) -> Result<String> {
        let text = tokio::fs::read_to_string(&self.token_file)
            .await
            .map_err(|e| {
                ApiError::Config(format!(
                    "ENGINE_GRAFT_MINT_TOKEN_FILE is unreadable ({})",
                    e.kind()
                ))
            })?;
        let token = text.trim();
        if token.is_empty() {
            return Err(ApiError::Config(
                "ENGINE_GRAFT_MINT_TOKEN_FILE is empty".into(),
            ));
        }
        Ok(token.to_owned())
    }

    /// One authenticated unary call to graft, mapped onto engine errors. The
    /// mint token goes in the `authorization` metadata, marked sensitive; no
    /// error carries a token.
    async fn unary<Req, Resp>(&self, path: &'static str, message: Req) -> Result<Resp>
    where
        Req: prost::Message + 'static,
        Resp: prost::Message + Default + 'static,
    {
        let mint_token = self.read_mint_token().await?;
        let channel = self.channel().await?;
        let mut request = tonic::Request::new(message);
        let md = request.metadata_mut();
        md.insert(
            "graft-protocol",
            MetadataValue::from_static(PROTOCOL_VERSION),
        );
        let mut auth: MetadataValue<Ascii> = format!("Bearer {mint_token}")
            .parse()
            .map_err(|_| ApiError::Config("ENGINE_GRAFT_MINT_TOKEN_FILE is not a token".into()))?;
        auth.set_sensitive(true);
        md.insert("authorization", auth);

        let mut grpc = tonic::client::Grpc::new(channel);
        grpc.ready().await.map_err(|_| unreachable_graft())?;
        grpc.unary::<_, Resp, _>(
            request,
            PathAndQuery::from_static(path),
            tonic_prost::ProstCodec::<Req, Resp>::default(),
        )
        .await
        .map(tonic::Response::into_inner)
        .map_err(|status| match status.code() {
            Code::Unauthenticated | Code::PermissionDenied => ApiError::Forbidden(format!(
                "graft refused the engine's mint token ({:?}){}; if the repo is new, widen \
                 the mint token to its scopes (docs/ENGINE.md, \"Onboarding a graft repo\")",
                status.code(),
                graft_reason(status.message())
            )),
            Code::InvalidArgument | Code::OutOfRange | Code::ResourceExhausted => {
                ApiError::BadGateway(format!(
                    "graft refused the session token request ({:?})",
                    status.code()
                ))
            }
            _ => unreachable_graft(),
        })
    }

    async fn call(&self, grant: &SessionGrant) -> Result<GraftToken> {
        let reply: TokenReply = self.unary(MINT_PATH, grant.request()).await?;
        if reply.token.is_empty() {
            return Err(ApiError::BadGateway("graft minted an empty token".into()));
        }
        Ok(GraftToken(reply.token))
    }

    async fn revoke_call(&self, token: &GraftToken) -> Result<()> {
        let _: Empty = self
            .unary(
                REVOKE_PATH,
                RevokeTokenRequest {
                    token: token.expose().to_owned(),
                },
            )
            .await?;
        Ok(())
    }
}

/// Graft's own refusal text (e.g. `permission denied: needs
/// repo:email-rs:read`), so a refused start names the missing scope
/// (WI-5133). Control characters are dropped and it is bounded; graft never
/// puts a token in a status message.
fn graft_reason(message: &str) -> String {
    let clean: String = message
        .chars()
        .filter(|c| !c.is_control())
        .take(240)
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        String::new()
    } else {
        format!(": {clean}")
    }
}

/// Days before expiry at which the mint token counts as expiring soon.
pub const EXPIRY_WARN_DAYS: i64 = 7;

/// What the engine's mint token allows, read from its payload claims
/// (WI-5133). Holds no token text: only the expiry and the scope strings.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MintTokenClaims {
    /// Unix seconds; `None` when the token carries no expiry.
    pub expires_at: Option<i64>,
    pub scopes: Vec<String>,
}

/// The mint token's health for the graft-sourced projects (WI-5133): when it
/// expires, whether that is within [`EXPIRY_WARN_DAYS`], and which repos it
/// cannot mint for.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MintTokenCheck {
    pub expires_at: Option<i64>,
    pub expiring_soon: bool,
    pub expired: bool,
    /// Repos whose `repo:<name>:read` the token does not hold, sorted.
    pub missing_repos: Vec<String>,
}

impl MintTokenCheck {
    pub fn ok(&self) -> bool {
        !self.expiring_soon && self.missing_repos.is_empty()
    }
}

/// Decode a graft token's payload claims. The token is dot-separated with a
/// base64url JSON payload (the first segment that decodes to a JSON object
/// holding scopes);
/// expiry is `exp` or `expires_at` (unix seconds) and scopes are `scopes` or
/// `scope`, as an array or one space-separated string. An error never carries
/// any of the token.
pub fn decode_claims(token: &str) -> Result<MintTokenClaims> {
    use base64::Engine as _;
    let undecodable = || ApiError::Config("the graft mint token's claims cannot be read".into());
    let b64 = |part: &str| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(part.trim_end_matches('='))
            .ok()
    };
    let as_claims = |bytes: &[u8]| {
        serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(bytes)
            .ok()
            .filter(|m| m.contains_key("scopes") || m.contains_key("scope"))
    };
    let token = token.trim();
    // Graft tokens are PASETO v4.public:
    // `v4.public.<b64url(payload_json || 64-byte Ed25519 sig)>[.<b64url(footer)>]`.
    const PASETO_V4_PUBLIC: &str = "v4.public.";
    const ED25519_SIG_LEN: usize = 64;
    let payload = if let Some(rest) = token.strip_prefix(PASETO_V4_PUBLIC) {
        let mut parts = rest.split('.');
        let body = parts
            .next()
            .filter(|b| !b.is_empty())
            .ok_or_else(undecodable)?;
        if parts.count() > 1 {
            return Err(undecodable());
        }
        let bytes = b64(body).ok_or_else(undecodable)?;
        if bytes.len() <= ED25519_SIG_LEN {
            return Err(undecodable());
        }
        as_claims(&bytes[..bytes.len() - ED25519_SIG_LEN]).ok_or_else(undecodable)?
    } else {
        // Fallback: a JWT-style token whose payload segment is plain JSON.
        token
            .split('.')
            .filter_map(b64)
            .find_map(|bytes| as_claims(&bytes))
            .ok_or_else(undecodable)?
    };
    let expires_at = ["exp", "expires_at"]
        .iter()
        .find_map(|k| payload.get(*k).and_then(serde_json::Value::as_i64));
    let scopes = ["scopes", "scope"]
        .iter()
        .find_map(|k| payload.get(*k))
        .map(|v| match v {
            serde_json::Value::Array(items) => items
                .iter()
                .filter_map(|i| i.as_str().map(str::to_owned))
                .collect(),
            serde_json::Value::String(s) => s.split_whitespace().map(str::to_owned).collect(),
            _ => Vec::new(),
        })
        .ok_or_else(undecodable)?;
    Ok(MintTokenClaims { expires_at, scopes })
}

/// Whether `scopes` let the engine mint `repo:<repo>:read` for a session: an
/// exact `repo:<repo>:<anything>` or `repo:*:<anything>` grant for that repo,
/// or `repo:<repo>:*` / `repo:*:*`. Graft delegates only scopes the caller
/// holds, so the read scope is the first a mint asks for and the one it
/// refuses (`needs repo:<name>:read`); `admin` covers every action.
pub fn covers_repo(scopes: &[String], repo: &str) -> bool {
    scopes.iter().any(|scope| {
        let mut parts = scope.splitn(3, ':');
        let (Some("repo"), Some(name), Some(action)) = (parts.next(), parts.next(), parts.next())
        else {
            return false;
        };
        (name == repo || name == "*") && matches!(action, "read" | "admin" | "*")
    })
}

/// Check claims against the graft-sourced project repos at `now` (unix s).
pub fn check_claims<'a>(
    claims: &MintTokenClaims,
    repos: impl IntoIterator<Item = &'a str>,
    now: i64,
) -> MintTokenCheck {
    let mut missing: Vec<String> = repos
        .into_iter()
        .filter(|r| !covers_repo(&claims.scopes, r))
        .map(str::to_owned)
        .collect();
    missing.sort();
    missing.dedup();
    let expired = claims.expires_at.is_some_and(|e| e <= now);
    let expiring_soon = claims
        .expires_at
        .is_some_and(|e| e - now <= EXPIRY_WARN_DAYS * 86_400);
    MintTokenCheck {
        expires_at: claims.expires_at,
        expiring_soon,
        expired,
        missing_repos: missing,
    }
}

/// Read `ENGINE_GRAFT_MINT_TOKEN_FILE` and check it (WI-5133). The token is
/// read into memory, decoded and dropped; nothing of it is logged or returned.
pub fn check_mint_token_file<'a>(
    path: &std::path::Path,
    repos: impl IntoIterator<Item = &'a str>,
    now: i64,
) -> Result<MintTokenCheck> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        ApiError::Config(format!(
            "ENGINE_GRAFT_MINT_TOKEN_FILE is unreadable ({})",
            e.kind()
        ))
    })?;
    let claims = decode_claims(&text)?;
    Ok(check_claims(&claims, repos, now))
}

fn unreachable_graft() -> ApiError {
    ApiError::BadGateway("graft could not be reached".into())
}

impl GraftMinter for GrpcGraftMinter {
    fn mint<'a>(&'a self, grant: &'a SessionGrant) -> MintFuture<'a> {
        Box::pin(self.call(grant))
    }
    fn revoke<'a>(&'a self, _session: Uuid, token: &'a GraftToken) -> RevokeFuture<'a> {
        Box::pin(self.revoke_call(token))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tonic::codegen::{http, Body, StdError};

    fn session() -> String {
        "ses_01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string()
    }

    #[test]
    fn scopes_are_the_sessions_repo_and_line_only() {
        let g = SessionGrant::new(session(), "vogt", "rust-2", Some("WI-3229"), None).unwrap();
        assert_eq!(
            g.scopes(),
            [
                "repo:vogt:read",
                "repo:vogt:write",
                "repo:vogt:drafts",
                "repo:vogt:land:rust-2"
            ]
        );
        let req = g.request();
        assert_eq!(req.subject, "vogt-session-ses_01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(
            req.session.as_deref(),
            Some("ses_01ARZ3NDEKTSV4RRFFQ69G5FAV")
        );
        assert_eq!(req.work_item.as_deref(), Some("WI-3229"));
        assert_eq!(req.kind, None);
        assert!(!g.scopes().iter().any(|s| s.starts_with("mirror:")));
        // Another line gives another land scope and nothing broader.
        let other = SessionGrant::new(session(), "rusttorrent", "backlog-1", None, None).unwrap();
        assert!(other
            .scopes()
            .contains(&"repo:rusttorrent:land:backlog-1".to_string()));
        assert!(other.scopes().iter().all(|s| !s.contains("vogt")));
        assert_eq!(other.request().work_item, None);
    }

    #[test]
    fn an_oversight_grant_holds_mirror_bind_and_asks_for_the_oversight_kind() {
        let g = SessionGrant::new(session(), "vogt", "rust-2", None, None)
            .unwrap()
            .for_oversight();
        let scopes = g.scopes();
        assert!(scopes.contains(&"mirror:bind".to_string()));
        assert!(scopes.contains(&"mirror:export".to_string()));
        assert_eq!(
            scopes.iter().filter(|s| s.starts_with("mirror:")).count(),
            2
        );
        // Still only this session's repo and line, never admin or a base line.
        assert!(scopes.contains(&"repo:vogt:land:rust-2".to_string()));
        assert!(!scopes.iter().any(|s| s.contains(":admin")));
        assert_eq!(g.request().kind.as_deref(), Some("oversight"));
    }

    #[test]
    fn a_work_item_label_graft_would_refuse_is_left_off_not_fatal() {
        let grant =
            |w: &str| SessionGrant::new(session(), "vogt", "rust-2", Some(w), None).unwrap();
        assert_eq!(grant("WI-3229").work_item.as_deref(), Some("WI-3229"));
        assert_eq!(grant("two words").work_item, None);
        assert_eq!(grant("tab\there").work_item, None);
        assert_eq!(grant(&"x".repeat(129)).work_item, None);
        assert_eq!(grant("").work_item, None);
    }

    #[test]
    fn repo_and_line_cannot_smuggle_extra_scopes() {
        for bad in ["", "a:b", "a b", "a\nb", "-x", "a/b", &"x".repeat(65)] {
            assert!(SessionGrant::new(session(), bad, "rust-2", None, None).is_err());
            assert!(SessionGrant::new(session(), "vogt", bad, None, None).is_err());
            assert!(SessionGrant::new(bad, "vogt", "rust-2", None, None).is_err());
        }
    }

    #[test]
    fn ttl_is_the_session_budget_plus_slack_capped_at_twelve_hours() {
        let budget = |m| SessionBudget {
            session_wall_clock_minutes: m,
            ..Default::default()
        };
        assert_eq!(ttl_for(Some(&budget(Some(90)))), 90 * 60 + TTL_SLACK_S);
        assert_eq!(ttl_for(Some(&budget(Some(100_000)))), MAX_TTL_S);
        // The cap is exact: 12 h minus the slack still fits, one minute more is cut.
        assert_eq!(ttl_for(Some(&budget(Some(690)))), MAX_TTL_S);
        assert_eq!(ttl_for(Some(&budget(Some(689)))), 689 * 60 + TTL_SLACK_S);
        // No whole-session clock budget (or zero, which means none): the cap.
        assert_eq!(ttl_for(Some(&budget(None))), MAX_TTL_S);
        assert_eq!(ttl_for(Some(&budget(Some(0)))), MAX_TTL_S);
        assert_eq!(ttl_for(None), MAX_TTL_S);
    }

    #[test]
    fn a_token_never_prints() {
        let t = GraftToken::new("secret-graft-token-value");
        assert!(!format!("{t:?}").contains("secret-graft-token-value"));
    }

    /// What the fake graft saw.
    #[derive(Default, Clone)]
    struct Seen {
        authorization: Option<String>,
        protocol: Option<String>,
        path: Option<String>,
        request: Option<MintTokenRequest>,
    }

    /// A fake graft `AdminService` that answers MintToken with `reply`.
    #[derive(Clone)]
    struct FakeGraft {
        seen: Arc<Mutex<Seen>>,
        reply: std::result::Result<String, tonic::Code>,
    }
    impl tonic::server::NamedService for FakeGraft {
        const NAME: &'static str = "graft.v1.AdminService";
    }
    struct Mint(FakeGraft, http::HeaderMap, String);
    impl tonic::server::UnaryService<MintTokenRequest> for Mint {
        type Response = TokenReply;
        type Future =
            std::future::Ready<std::result::Result<tonic::Response<TokenReply>, tonic::Status>>;
        fn call(&mut self, request: tonic::Request<MintTokenRequest>) -> Self::Future {
            let mut seen = self.0.seen.lock().unwrap();
            seen.authorization = self
                .1
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            seen.protocol = self
                .1
                .get("graft-protocol")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            seen.path = Some(self.2.clone());
            seen.request = Some(request.into_inner());
            std::future::ready(match &self.0.reply {
                Ok(token) => Ok(tonic::Response::new(TokenReply {
                    token: token.clone(),
                })),
                Err(code) => Err(tonic::Status::new(
                    *code,
                    "permission denied: needs repo:email-rs:read",
                )),
            })
        }
    }
    impl<B> tower::Service<http::Request<B>> for FakeGraft
    where
        B: Body + Send + 'static,
        B::Error: Into<StdError> + Send + 'static,
    {
        type Response = http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future =
            Pin<Box<dyn Future<Output = std::result::Result<Self::Response, Self::Error>> + Send>>;
        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn call(&mut self, req: http::Request<B>) -> Self::Future {
            let svc = Mint(
                self.clone(),
                req.headers().clone(),
                req.uri().path().to_owned(),
            );
            Box::pin(async move {
                let mut grpc = tonic::server::Grpc::new(tonic_prost::ProstCodec::<
                    TokenReply,
                    MintTokenRequest,
                >::default());
                Ok(grpc.unary(svc, req).await)
            })
        }
    }

    async fn serve(reply: std::result::Result<String, tonic::Code>) -> (String, Arc<Mutex<Seen>>) {
        let seen = Arc::new(Mutex::new(Seen::default()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let svc = FakeGraft {
            seen: Arc::clone(&seen),
            reply,
        };
        tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(svc)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        (format!("http://{addr}"), seen)
    }

    fn mint_file(dir: &tempfile::TempDir, body: &str) -> PathBuf {
        let path = dir.path().join("graft-mint-token");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[tokio::test]
    async fn the_client_sends_the_grant_and_the_mint_token_and_returns_the_minted_one() {
        let (url, seen) = serve(Ok("minted-session-token".into())).await;
        let dir = tempfile::tempdir().unwrap();
        let minter = GrpcGraftMinter::new(url, mint_file(&dir, "engine-mint-token\n"));
        let grant = SessionGrant::new(
            session(),
            "vogt",
            "rust-2",
            Some("WI-3229"),
            Some(&SessionBudget {
                session_wall_clock_minutes: Some(90),
                ..Default::default()
            }),
        )
        .unwrap();
        let token = minter.mint(&grant).await.unwrap();
        assert_eq!(token.expose(), "minted-session-token");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.path.as_deref(), Some(MINT_PATH));
        assert_eq!(
            seen.authorization.as_deref(),
            Some("Bearer engine-mint-token")
        );
        assert_eq!(seen.protocol.as_deref(), Some("0.1"));
        let req = seen.request.unwrap();
        assert_eq!(req.scopes, grant.scopes());
        assert_eq!(req.ttl_s, 90 * 60 + TTL_SLACK_S);
        assert_eq!(req.subject, grant.subject());
        assert_eq!(req.session.as_deref(), Some(session().as_str()));
        assert_eq!(req.work_item.as_deref(), Some("WI-3229"));
        assert_eq!(req.kind, None);
    }

    #[tokio::test]
    async fn a_refusal_names_the_code_and_leaks_no_token() {
        let (url, _) = serve(Err(tonic::Code::PermissionDenied)).await;
        let dir = tempfile::tempdir().unwrap();
        let minter = GrpcGraftMinter::new(url, mint_file(&dir, "engine-mint-token"));
        let grant = SessionGrant::new(session(), "vogt", "rust-2", None, None).unwrap();
        let err = minter.mint(&grant).await.unwrap_err();
        assert!(matches!(err, ApiError::Forbidden(_)), "{err:?}");
        let text = format!("{err} {err:?}");
        assert!(!text.contains("engine-mint-token"), "{text}");
    }

    #[tokio::test]
    async fn a_refusal_carries_grafts_reason_naming_the_missing_scope() {
        let (url, _) = serve(Err(tonic::Code::PermissionDenied)).await;
        let dir = tempfile::tempdir().unwrap();
        let minter = GrpcGraftMinter::new(url, mint_file(&dir, "engine-mint-token"));
        let grant = SessionGrant::new(session(), "email-rs", "backlog-1", None, None).unwrap();
        let err = minter.mint(&grant).await.unwrap_err().to_string();
        assert!(err.contains("needs repo:email-rs:read"), "{err}");
        assert!(err.contains("Onboarding a graft repo"), "{err}");
        assert!(!err.contains("engine-mint-token"), "{err}");
    }

    #[tokio::test]
    async fn replacing_the_mint_token_file_is_used_by_the_next_mint_without_a_restart() {
        // WI-5134: a rotated token (ExternalSecret rewrites the file) must be
        // picked up on the next mint; the minter caches no token.
        let (url, seen) = serve(Ok("minted".into())).await;
        let dir = tempfile::tempdir().unwrap();
        let path = mint_file(&dir, "old-mint-token\n");
        let minter = GrpcGraftMinter::new(url, path.clone());
        let grant = SessionGrant::new(session(), "vogt", "rust-2", None, None).unwrap();
        minter.mint(&grant).await.unwrap();
        assert_eq!(
            seen.lock().unwrap().authorization.as_deref(),
            Some("Bearer old-mint-token")
        );
        // Replace it the way a projected secret does: write aside, rename over.
        let next = dir.path().join("graft-mint-token.new");
        std::fs::write(&next, "new-mint-token\n").unwrap();
        std::fs::rename(&next, &path).unwrap();
        minter.mint(&grant).await.unwrap();
        assert_eq!(
            seen.lock().unwrap().authorization.as_deref(),
            Some("Bearer new-mint-token")
        );
    }

    fn token_with(payload: serde_json::Value) -> String {
        use base64::Engine as _;
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        format!(
            "{}.{}.{}",
            b64(br#"{"alg":"EdDSA"}"#),
            b64(payload.to_string().as_bytes()),
            b64(b"signature-bytes")
        )
    }

    const NOW: i64 = 1_796_000_000;

    #[test]
    fn exact_and_wildcard_repo_scopes_cover_a_repo() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(covers_repo(&s(&["repo:vogt:*"]), "vogt"));
        assert!(covers_repo(&s(&["repo:vogt:read"]), "vogt"));
        for wild in ["repo:*:admin", "repo:*:read", "repo:*:*"] {
            assert!(covers_repo(&s(&[wild]), "email-rs"), "{wild}");
        }
        // Write or land alone does not let graft delegate read.
        assert!(!covers_repo(&s(&["repo:*:write"]), "email-rs"));
        assert!(!covers_repo(&s(&["repo:*:land:backlog-1"]), "email-rs"));
        assert!(!covers_repo(&s(&["repo:vogt:*"]), "vogt-web"));
        assert!(!covers_repo(&s(&["repo:vogt"]), "vogt"));
        assert!(!covers_repo(&s(&["mirror:bind"]), "vogt"));
    }

    #[test]
    fn the_check_names_repos_the_token_cannot_mint_for() {
        // The 2026-12-03 incident: a token minted before email-rs and rdpapp
        // were onboarded.
        let token = token_with(serde_json::json!({
            "sub": "vogt-dev-engine",
            "exp": NOW + 30 * 86_400,
            "scopes": ["repo:vogt:*", "repo:rusttorrent:*"]
        }));
        let claims = decode_claims(&token).unwrap();
        let check = check_claims(&claims, ["vogt", "rdpapp", "email-rs", "rusttorrent"], NOW);
        assert_eq!(check.missing_repos, ["email-rs", "rdpapp"]);
        assert!(!check.expiring_soon && !check.expired);
        assert!(!check.ok());
        let wild = decode_claims(&token_with(serde_json::json!({
            "exp": NOW + 30 * 86_400, "scope": "repo:*:admin mirror:bind"
        })))
        .unwrap();
        assert!(check_claims(&wild, ["email-rs", "rdpapp"], NOW).ok());
    }

    #[test]
    fn expiry_within_seven_days_or_past_is_expiring_soon() {
        let at = |exp: i64| MintTokenClaims {
            expires_at: Some(exp),
            scopes: vec!["repo:*:read".into()],
        };
        let c = check_claims(&at(NOW + 8 * 86_400), ["vogt"], NOW);
        assert!(!c.expiring_soon && c.ok());
        let c = check_claims(&at(NOW + 7 * 86_400), ["vogt"], NOW);
        assert!(c.expiring_soon && !c.expired && !c.ok());
        let c = check_claims(&at(NOW - 1), ["vogt"], NOW);
        assert!(c.expiring_soon && c.expired);
        assert_eq!(c.expires_at, Some(NOW - 1));
    }

    #[test]
    fn the_file_check_never_returns_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let token = token_with(serde_json::json!({
            "exp": NOW + 86_400, "scopes": ["repo:vogt:*"], "nonce": "secret-nonce"
        }));
        let path = mint_file(&dir, &format!("{token}\n"));
        let check = check_mint_token_file(&path, ["vogt"], NOW).unwrap();
        assert!(check.expiring_soon);
        let shown = format!("{check:?} {}", serde_json::to_string(&check).unwrap());
        assert!(
            !shown.contains("secret-nonce") && !shown.contains(&token),
            "{shown}"
        );
        // An opaque token is a config error that does not echo it.
        let opaque = mint_file(&dir, "opaque-secret-token");
        let err = check_mint_token_file(&opaque, ["vogt"], NOW).unwrap_err();
        assert!(!format!("{err} {err:?}").contains("opaque-secret-token"));
    }

    fn paseto_v4_public(payload: &serde_json::Value, footer: Option<&[u8]>) -> String {
        use base64::Engine as _;
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let mut body = payload.to_string().into_bytes();
        body.extend_from_slice(&[0xab_u8; 64]);
        let token = format!("v4.public.{}", b64(&body));
        match footer {
            Some(f) => format!("{token}.{}", b64(f)),
            None => token,
        }
    }

    #[test]
    fn a_paseto_v4_public_token_yields_exp_and_scopes() {
        let payload = serde_json::json!({
            "sub": "vogt-engine", "kind": "service",
            "scopes": ["repo:vogt:*", "repo:email-rs:read"],
            "exp": NOW + 30 * 86_400, "jti": "secret-jti"
        });
        let dir = tempfile::tempdir().unwrap();
        for footer in [None, Some(&br#"{"kid":"k1"}"#[..])] {
            let token = paseto_v4_public(&payload, footer);
            let claims = decode_claims(&token).unwrap();
            assert_eq!(claims.expires_at, Some(NOW + 30 * 86_400));
            assert_eq!(claims.scopes, ["repo:vogt:*", "repo:email-rs:read"]);
            let path = mint_file(&dir, &format!("{token}\n"));
            let check = check_mint_token_file(&path, ["vogt", "email-rs", "rdpapp"], NOW).unwrap();
            assert_eq!(check.expires_at, Some(NOW + 30 * 86_400));
            assert!(!check.expiring_soon && !check.expired);
            assert_eq!(check.missing_repos, ["rdpapp"]);
            let shown = format!("{check:?}");
            assert!(!shown.contains("secret-jti") && !shown.contains(&token));
        }
    }

    #[test]
    fn a_truncated_or_malformed_paseto_token_is_a_redacted_config_error() {
        use base64::Engine as _;
        let b64 = |b: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b);
        let sig_only = b64(&[0x5a_u8; 64]);
        let truncated = format!("v4.public.{sig_only}");
        let too_many = format!(
            "{}.footer.extra",
            paseto_v4_public(&serde_json::json!({"exp": 1, "scopes": []}), None)
        );
        for bad in [truncated.as_str(), "v4.public.", too_many.as_str()] {
            let err = decode_claims(bad).unwrap_err();
            assert!(matches!(err, ApiError::Config(_)), "{err:?}");
            let shown = format!("{err} {err:?}");
            assert!(
                !shown.contains("v4.public") && !shown.contains(&sig_only),
                "{shown}"
            );
        }
    }

    #[tokio::test]
    async fn an_unreachable_graft_is_a_bad_gateway() {
        let dir = tempfile::tempdir().unwrap();
        // Port 1 on loopback: nothing listens.
        let minter =
            GrpcGraftMinter::new("http://127.0.0.1:1", mint_file(&dir, "engine-mint-token"));
        let grant = SessionGrant::new(session(), "vogt", "rust-2", None, None).unwrap();
        let err = minter.mint(&grant).await.unwrap_err();
        assert!(matches!(err, ApiError::BadGateway(_)), "{err:?}");
    }

    #[tokio::test]
    async fn a_missing_or_empty_mint_token_file_is_a_config_error() {
        let dir = tempfile::tempdir().unwrap();
        let grant = SessionGrant::new(session(), "vogt", "rust-2", None, None).unwrap();
        let missing = GrpcGraftMinter::new("http://127.0.0.1:1", dir.path().join("nope"));
        assert!(matches!(
            missing.mint(&grant).await.unwrap_err(),
            ApiError::Config(_)
        ));
        let empty = GrpcGraftMinter::new("http://127.0.0.1:1", mint_file(&dir, " \n"));
        assert!(matches!(
            empty.mint(&grant).await.unwrap_err(),
            ApiError::Config(_)
        ));
    }
}
