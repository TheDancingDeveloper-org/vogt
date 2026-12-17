//! GitHub App installation tokens. Ports `src/vogt/adapters/github/app_auth.py`.
//!
//! A personal token's core rate limit is per *user*, shared with everything
//! else on that account; an App installation has its own 5,000 requests an
//! hour. The App signs a short RS256 JWT with its private key and exchanges it
//! for an installation token that lives an hour. Each installation's token is
//! kept until five minutes before it expires.
//!
//! With no installation configured, the installation for a request is
//! discovered from the owner in its path and remembered, so one App covers
//! several organisations. An owner the App is not installed on reads with the
//! personal token, and "not installed" is remembered for an hour.
//!
//! This module never opens a socket: the caller passes the fetch function, so
//! the client's injected transport serves tests and the real exchange serves
//! production.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Mutex;

use base64::Engine;
use serde_json::Value;

use crate::errors::VogtError;

/// GitHub refuses a JWT whose lifetime exceeds ten minutes; 9 leaves room for
/// clock skew on top of the backdated `iat`.
pub const JWT_LIFETIME_SECONDS: i64 = 540;
/// `iat` is backdated so a server clock slightly ahead of ours still accepts it.
pub const JWT_BACKDATE_SECONDS: i64 = 60;
/// Refresh this long before `expires_at`, so a sweep never starts on a token
/// that dies halfway through it.
pub const REFRESH_MARGIN_SECONDS: i64 = 300;
/// GitHub documents installation tokens as valid for one hour.
pub const DEFAULT_TOKEN_LIFETIME_SECONDS: i64 = 3600;
/// How long "the App is not installed on this owner" is remembered.
pub const NOT_INSTALLED_TTL_SECONDS: i64 = 3600;

/// DER `DigestInfo` prefix for SHA-256, which PKCS#1 v1.5 puts before the hash.
const SHA256_DIGEST_INFO: [u8; 19] = [
    0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05,
    0x00, 0x04, 0x20,
];

/// What a request resolved to: the bearer to send (`None` sends none) and the
/// rate-limit bucket it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub token: Option<String>,
    pub bucket: String,
    /// Whether an installation token is in use, so a 401 is worth one retry.
    pub from_app: bool,
}

pub type FetchResult = Result<(u16, Vec<u8>, BTreeMap<String, String>), VogtError>;
pub type Fetch<'a> = &'a dyn Fn(&str, &BTreeMap<String, String>, &[u8], &str) -> FetchResult;

pub struct AppAuth {
    app_id: String,
    key: rsa::RsaPrivateKey,
    installation_id: Option<i64>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// installation id to (token, expires_at)
    tokens: HashMap<i64, (String, i64)>,
    /// lower-cased owner to installation id
    owners: HashMap<String, i64>,
    /// lower-cased owner to when "not installed" stops being trusted
    not_installed: HashMap<String, i64>,
}

impl AppAuth {
    pub fn new(app_id: &str, key: rsa::RsaPrivateKey, installation_id: Option<i64>) -> Self {
        Self {
            app_id: app_id.to_string(),
            key,
            installation_id,
            state: Mutex::new(State::default()),
        }
    }

    /// Load the PEM, or `None` when the file is missing or not an RSA key.
    pub fn from_key_file(app_id: &str, path: &Path, installation_id: Option<i64>) -> Option<Self> {
        use rsa::pkcs1::DecodeRsaPrivateKey;
        use rsa::pkcs8::DecodePrivateKey;
        let text = std::fs::read_to_string(super::github::expand_user(path)).ok()?;
        let key = rsa::RsaPrivateKey::from_pkcs1_pem(&text)
            .or_else(|_| rsa::RsaPrivateKey::from_pkcs8_pem(&text))
            .ok()?;
        Some(Self::new(app_id, key, installation_id))
    }

    /// One `AppAuth` per App, installation setting and key file. The registry
    /// builds a client per project per sweep; without this each would mint
    /// its own installation token.
    pub fn shared(
        app_id: &str,
        path: &Path,
        installation_id: Option<i64>,
    ) -> Option<std::sync::Arc<Self>> {
        type Key = (String, Option<i64>, std::path::PathBuf);
        static AUTHS: std::sync::OnceLock<Mutex<HashMap<Key, std::sync::Arc<AppAuth>>>> =
            std::sync::OnceLock::new();
        let key = (
            app_id.to_string(),
            installation_id,
            super::github::expand_user(path),
        );
        let mut auths = AUTHS
            .get_or_init(Default::default)
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(known) = auths.get(&key) {
            return Some(std::sync::Arc::clone(known));
        }
        let auth = std::sync::Arc::new(Self::from_key_file(app_id, path, installation_id)?);
        auths.insert(key, std::sync::Arc::clone(&auth));
        Some(auth)
    }

    /// An RS256 App JWT: `iss` the App or client ID, `iat` now-60, `exp` now+540.
    pub fn jwt(&self, now: i64) -> Result<String, VogtError> {
        use sha2::Digest;
        let b64 = |raw: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        let header = serde_json::json!({"alg": "RS256", "typ": "JWT"});
        let claims = serde_json::json!({
            "iat": now - JWT_BACKDATE_SECONDS,
            "exp": now + JWT_LIFETIME_SECONDS,
            "iss": self.app_id,
        });
        let signing_input = format!(
            "{}.{}",
            b64(header.to_string().as_bytes()),
            b64(claims.to_string().as_bytes())
        );
        let hash = sha2::Sha256::digest(signing_input.as_bytes());
        let mut message = SHA256_DIGEST_INFO.to_vec();
        message.extend_from_slice(&hash);
        let signature = self
            .key
            .sign(rsa::Pkcs1v15Sign::new_unprefixed(), &message)
            .map_err(|_| {
                VogtError::GitHubUnavailable("could not sign the GitHub App JWT".into())
            })?;
        Ok(format!("{signing_input}.{}", b64(&signature)))
    }

    /// The bearer and bucket for a request to `path`. Goes to the network only
    /// to discover an owner's installation or to mint a token that is missing
    /// or within five minutes of expiry.
    pub fn resolve(
        &self,
        path: &str,
        fallback: Option<&str>,
        now: i64,
        fetch: Fetch<'_>,
    ) -> Result<Resolved, VogtError> {
        let Some(installation) = self.installation_for(path, now, fetch)? else {
            return Ok(Resolved {
                token: fallback.map(str::to_string),
                bucket: super::github::budget_key(fallback),
                from_app: false,
            });
        };
        let bucket = format!("github-app:{}:{installation}", self.app_id);
        let cached = self.lock().tokens.get(&installation).cloned();
        if let Some((token, expires)) = cached {
            if now < expires - REFRESH_MARGIN_SECONDS {
                return Ok(Resolved {
                    token: Some(token),
                    bucket,
                    from_app: true,
                });
            }
        }
        let (token, expires) = self.mint(installation, now, fetch)?;
        self.lock()
            .tokens
            .insert(installation, (token.clone(), expires));
        Ok(Resolved {
            token: Some(token),
            bucket,
            from_app: true,
        })
    }

    /// Drop the cached token for `path`'s installation, once a 401 shows it dead.
    pub fn invalidate(&self, path: &str) {
        let mut state = self.lock();
        let installation = self.installation_id.or_else(|| {
            let (owner, _) = owner_of(path)?;
            state.owners.get(&owner.to_lowercase()).copied()
        });
        if let Some(installation) = installation {
            state.tokens.remove(&installation);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn installation_for(
        &self,
        path: &str,
        now: i64,
        fetch: Fetch<'_>,
    ) -> Result<Option<i64>, VogtError> {
        if let Some(id) = self.installation_id {
            return Ok(Some(id));
        }
        let Some((owner, repo)) = owner_of(path) else {
            // Nothing in the path names an owner; one discovered installation
            // is unambiguous, more are not.
            let state = self.lock();
            let mut known: Vec<i64> = state.owners.values().copied().collect();
            known.sort_unstable();
            known.dedup();
            return match known.as_slice() {
                [only] => Ok(Some(*only)),
                _ => Err(VogtError::GitHubUnavailable(
                    "this GitHub request names no owner, and with no github_app_installation_id \
                     configured the App cannot tell which installation to use"
                        .into(),
                )),
            };
        };
        let owner = owner.to_lowercase();
        {
            let state = self.lock();
            if let Some(id) = state.owners.get(&owner) {
                return Ok(Some(*id));
            }
            if state
                .not_installed
                .get(&owner)
                .is_some_and(|until| now < *until)
            {
                return Ok(None);
            }
        }
        let mut candidates = vec![
            format!("/orgs/{owner}/installation"),
            format!("/users/{owner}/installation"),
        ];
        if let Some(repo) = repo {
            candidates.insert(0, format!("/repos/{owner}/{repo}/installation"));
        }
        let mut found = None;
        for candidate in candidates {
            if let Some(Value::Object(payload)) = self.app_get(&candidate, now, fetch)? {
                if let Some(id) = payload.get("id").and_then(Value::as_i64) {
                    found = Some(id);
                    break;
                }
            }
        }
        let mut state = self.lock();
        match found {
            Some(id) => {
                state.not_installed.remove(&owner);
                state.owners.insert(owner, id);
            }
            None => {
                state
                    .not_installed
                    .insert(owner, now + NOT_INSTALLED_TTL_SECONDS);
            }
        }
        Ok(found)
    }

    fn app_request(
        &self,
        path: &str,
        method: &str,
        body: &[u8],
        now: i64,
        fetch: Fetch<'_>,
    ) -> Result<(u16, Option<Value>), VogtError> {
        let mut headers = BTreeMap::new();
        headers.insert(
            "Accept".to_string(),
            "application/vnd.github+json".to_string(),
        );
        headers.insert("X-GitHub-Api-Version".to_string(), "2022-11-28".to_string());
        headers.insert(
            "User-Agent".to_string(),
            super::github::USER_AGENT.to_string(),
        );
        headers.insert(
            "Authorization".to_string(),
            format!("Bearer {}", self.jwt(now)?),
        );
        let url = format!("{}{path}", super::github::API_ROOT);
        let (status, raw, response_headers) = fetch(&url, &headers, body, method)?;
        if matches!(status, 403 | 429)
            && response_headers
                .get("x-ratelimit-remaining")
                .is_some_and(|remaining| remaining == "0")
        {
            return Err(VogtError::GitHubRateLimited(format!(
                "GitHub App rate limit exhausted on {path}"
            )));
        }
        let payload = if raw.iter().all(u8::is_ascii_whitespace) {
            None
        } else {
            serde_json::from_slice(&raw).ok()
        };
        Ok((status, payload))
    }

    fn app_get(&self, path: &str, now: i64, fetch: Fetch<'_>) -> Result<Option<Value>, VogtError> {
        let (status, payload) = self.app_request(path, "GET", b"", now, fetch)?;
        if status == 404 {
            return Ok(None);
        }
        if status >= 400 {
            return Err(VogtError::GitHubUnavailable(format!(
                "GitHub returned {status} for App request {path}"
            )));
        }
        Ok(payload)
    }

    fn mint(
        &self,
        installation: i64,
        now: i64,
        fetch: Fetch<'_>,
    ) -> Result<(String, i64), VogtError> {
        let path = format!("/app/installations/{installation}/access_tokens");
        let (status, payload) = self.app_request(&path, "POST", b"{}", now, fetch)?;
        let token = payload
            .as_ref()
            .and_then(|payload| payload.get("token"))
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty());
        let Some(token) = token.filter(|_| status < 400) else {
            return Err(VogtError::GitHubUnavailable(format!(
                "GitHub App {} could not mint a token for installation {installation} (HTTP {status})",
                self.app_id
            )));
        };
        let expires = payload
            .as_ref()
            .and_then(|payload| payload.get("expires_at"))
            .and_then(Value::as_str)
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map_or(now + DEFAULT_TOKEN_LIFETIME_SECONDS, |at| at.timestamp());
        Ok((token.to_string(), expires))
    }
}

/// The owner (and repository, if any) a request path is about.
fn owner_of(path: &str) -> Option<(String, Option<String>)> {
    let clean = path.split('?').next().unwrap_or("").trim_matches('/');
    let parts: Vec<&str> = clean.split('/').collect();
    match parts.as_slice() {
        ["repos", owner, repo, ..] => Some(((*owner).to_string(), Some((*repo).to_string()))),
        ["orgs" | "users", owner, ..] => Some(((*owner).to_string(), None)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn test_key() -> rsa::RsaPrivateKey {
        use rsa::pkcs1::DecodeRsaPrivateKey;
        rsa::RsaPrivateKey::from_pkcs1_pem(include_str!("github_app_test_key.pem"))
            .expect("test key parses")
    }

    #[test]
    fn jwt_has_three_segments_and_the_documented_claims() {
        let auth = AppAuth::new("12345", test_key(), Some(7));
        let token = auth.jwt(1_000_000).unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let decode = |s: &str| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(s)
                .unwrap()
        };
        let header: Value = serde_json::from_slice(&decode(parts[0])).unwrap();
        let claims: Value = serde_json::from_slice(&decode(parts[1])).unwrap();
        assert_eq!(header["alg"], "RS256");
        assert_eq!(claims["iss"], "12345");
        assert_eq!(claims["iat"], 1_000_000 - JWT_BACKDATE_SECONDS);
        assert_eq!(claims["exp"], 1_000_000 + JWT_LIFETIME_SECONDS);
        assert_eq!(decode(parts[2]).len(), 256);
    }

    #[test]
    fn a_minted_token_is_cached_until_five_minutes_before_expiry() {
        let auth = AppAuth::new("1", test_key(), Some(7));
        let calls = RefCell::new(Vec::<String>::new());
        let fetch = |url: &str, headers: &BTreeMap<String, String>, _: &[u8], method: &str| {
            calls.borrow_mut().push(format!("{method} {url}"));
            assert!(headers["Authorization"].starts_with("Bearer ey"));
            Ok((
                201,
                br#"{"token":"ghs_one","expires_at":"1970-01-01T01:00:00Z"}"#.to_vec(),
                BTreeMap::new(),
            ))
        };
        let first = auth.resolve("/repos/o/r/issues", None, 0, &fetch).unwrap();
        assert_eq!(first.token.as_deref(), Some("ghs_one"));
        assert_eq!(first.bucket, "github-app:1:7");
        auth.resolve("/repos/o/r/pulls", None, 100, &fetch).unwrap();
        assert_eq!(calls.borrow().len(), 1, "second read reuses the token");
        assert!(calls.borrow()[0].contains("/app/installations/7/access_tokens"));
        // Inside the refresh margin (expires at 3600, margin 300).
        auth.resolve("/repos/o/r/pulls", None, 3400, &fetch)
            .unwrap();
        assert_eq!(calls.borrow().len(), 2, "near expiry mints again");
    }

    #[test]
    fn an_owner_without_the_app_falls_back_and_is_remembered() {
        let auth = AppAuth::new("1", test_key(), None);
        let calls = RefCell::new(0);
        let fetch = |_: &str, _: &BTreeMap<String, String>, _: &[u8], _: &str| {
            *calls.borrow_mut() += 1;
            Ok((404, Vec::new(), BTreeMap::new()))
        };
        let resolved = auth
            .resolve("/repos/nobody/r/issues", Some("pat"), 0, &fetch)
            .unwrap();
        assert_eq!(resolved.token.as_deref(), Some("pat"));
        assert!(!resolved.from_app);
        let first = *calls.borrow();
        auth.resolve("/repos/nobody/r/pulls", Some("pat"), 10, &fetch)
            .unwrap();
        assert_eq!(*calls.borrow(), first, "not-installed is remembered");
    }

    #[test]
    fn owner_of_reads_repos_orgs_and_users_paths() {
        assert_eq!(
            owner_of("/repos/a/b/issues?x=1"),
            Some(("a".into(), Some("b".into())))
        );
        assert_eq!(owner_of("/orgs/a/installation"), Some(("a".into(), None)));
        assert_eq!(owner_of("/user"), None);
    }
}
