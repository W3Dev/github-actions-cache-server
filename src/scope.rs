//! Authorization from the GitHub Actions runtime token.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::jwk::{
    AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyOperations, PublicKeyUse,
};
use jsonwebtoken::{Algorithm, AlgorithmFamily, DecodingKey, Header, Validation};
use serde::Deserialize;
use tokio::sync::{Mutex, OnceCell};

use crate::config::Config;
use crate::error::{Failure, Result};
use crate::w3::{Rejection, TokenContext};

/// Permission bit that allows restoring from a scope.
const READ_PERMISSION: u32 = 1;
/// Permission bit that allows saving to a scope.
const WRITE_PERMISSION: u32 = 2;

/// A cache scope the token grants, with its permission bits.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct ScopeGrant {
    #[serde(rename = "Scope")]
    pub(crate) scope: String,
    #[serde(rename = "Permission")]
    pub(crate) permission: u32,
}

/// Scopes and repository a request may access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CacheScope {
    /// Never empty.
    pub(crate) scopes: Vec<ScopeGrant>,
    pub(crate) repo_id: String,
}

impl CacheScope {
    pub(crate) fn write_scope(&self) -> Option<&ScopeGrant> {
        self.scopes
            .iter()
            .find(|grant| grant.permission & WRITE_PERMISSION != 0)
    }

    /// Whether the job that holds this token ran on the repository's default branch, as far as
    /// the token shows: its only grant is writable. A job on another branch is also granted
    /// read-only access to the default branch, so a writable grant next to a read-only one is
    /// a feature branch or pull request. Refs of pull requests and tags are never the default
    /// branch, whatever their grants.
    ///
    /// A heuristic: the token carries no trigger, so a `pull_request_target` or `workflow_run` job
    /// running untrusted code with a default-branch write token is counted as the default branch.
    ///
    /// UNVERIFIED against live tokens for tags, `schedule` and `workflow_dispatch` runs; it errs
    /// on `false`, which only hides an entry from `default-branch` sharing.
    pub(crate) fn is_default_branch(&self) -> bool {
        let [only] = self.scopes.as_slice() else {
            return false;
        };
        only.permission & WRITE_PERMISSION != 0
            && !only.scope.starts_with("refs/pull/")
            && !only.scope.starts_with("refs/tags/")
    }

    /// Readable scope names by descending permission, the order restores search them in.
    pub(crate) fn read_scopes(&self) -> Vec<String> {
        let mut grants: Vec<ScopeGrant> = self
            .scopes
            .iter()
            .filter(|grant| grant.permission & READ_PERMISSION != 0)
            .cloned()
            .collect();
        grants.sort_by_key(|grant| std::cmp::Reverse(grant.permission));
        grants.into_iter().map(|grant| grant.scope).collect()
    }
}

/// Why a request was not authorized; always answered with 401.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Unauthorized(pub(crate) &'static str);

#[derive(Debug, Deserialize)]
struct Claims {
    ac: Option<String>,
    repository_id: Option<String>,
    // The fork's attribution claims. Any JSON type is accepted: an unexpected shape must cost
    // the event its field, never the request its token.
    repository_owner_id: Option<serde_json::Value>,
    run_id: Option<serde_json::Value>,
    job_id: Option<serde_json::Value>,
    runner_id: Option<serde_json::Value>,
    /// Space separated scopes; `Actions.Results:<run>:<job>` ones grant artifacts.
    scp: Option<serde_json::Value>,
}

impl Claims {
    fn context(&self) -> TokenContext {
        TokenContext::from_claims(
            self.repository_owner_id.as_ref(),
            self.repository_id.as_deref(),
            self.run_id.as_ref(),
            self.job_id.as_ref(),
            self.runner_id.as_ref(),
        )
    }
}

/// What a runtime token grants for artifacts: whose it is and which workflow run and job
/// (backend ids) it was issued for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResultsAccess {
    pub(crate) context: TokenContext,
    /// `(workflow_run_backend_id, workflow_job_run_backend_id)` of each `Actions.Results` scope.
    pub(crate) runs: Vec<(String, String)>,
}

impl ResultsAccess {
    /// Whether the token was issued for this run (any of its jobs).
    pub(crate) fn covers_run(&self, run: &str) -> bool {
        !run.is_empty() && self.runs.iter().any(|(granted_run, _)| granted_run == run)
    }

    /// Whether the token was issued for exactly this run and job.
    pub(crate) fn covers(&self, run: &str, job: &str) -> bool {
        !run.is_empty()
            && !job.is_empty()
            && self
                .runs
                .iter()
                .any(|(granted_run, granted_job)| granted_run == run && granted_job == job)
    }
}

/// The `(run, job)` pairs of the `Actions.Results:<run>:<job>` scopes in a `scp` claim.
fn results_scopes(scp: &str) -> Vec<(String, String)> {
    scp.split_whitespace()
        .filter_map(|scope| {
            let mut parts = scope.splitn(3, ':');
            let (name, run, job) = (parts.next()?, parts.next()?, parts.next()?);
            (name == "Actions.Results" && !run.is_empty() && !job.is_empty())
                .then(|| (run.to_owned(), job.to_owned()))
        })
        .collect()
}

/// Matches the original server's OIDC and JWKS fetch timeout.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

const JWKS_MAX_AGE: Duration = Duration::from_mins(10);
const JWKS_COOLDOWN: Duration = Duration::from_secs(30);

/// A remote JWK set, cached and refetched when a token names an unknown key.
#[derive(Debug)]
struct RemoteJwks {
    url: String,
    cached: Mutex<Option<(JwkSet, Instant)>>,
}

impl RemoteJwks {
    fn new(url: String) -> Arc<Self> {
        Arc::new(Self {
            url,
            cached: Mutex::new(None),
        })
    }

    /// The keys that may have signed a token with `header`.
    async fn keys(&self, http: &reqwest::Client, header: &Header) -> Result<Vec<Jwk>> {
        let select = |set: &JwkSet| {
            set.keys
                .iter()
                .filter(|jwk| selects(jwk, header))
                .cloned()
                .collect::<Vec<_>>()
        };
        if let Some((set, fetched_at)) = self.cached.lock().await.as_ref() {
            let keys = select(set);
            // An unknown key refetches the set, but at most once per cooldown.
            if (!keys.is_empty() && fetched_at.elapsed() < JWKS_MAX_AGE)
                || fetched_at.elapsed() < JWKS_COOLDOWN
            {
                return Ok(keys);
            }
        }
        let set: JwkSet = http
            .get(&self.url)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let keys = select(&set);
        *self.cached.lock().await = Some((set, Instant::now()));
        Ok(keys)
    }
}

/// Whether `jwk` may verify a token with `header`, selected like the original server's `jose`: by
/// `kid`, key type and `alg`, and only among keys meant for verifying signatures.
fn selects(jwk: &Jwk, header: &Header) -> bool {
    let common = &jwk.common;
    let fits_algorithm = match (&jwk.algorithm, header.alg) {
        (AlgorithmParameters::RSA(_), alg) => alg.family() == AlgorithmFamily::Rsa,
        (AlgorithmParameters::EllipticCurve(key), Algorithm::ES256) => {
            key.curve == EllipticCurve::P256
        }
        (AlgorithmParameters::EllipticCurve(key), Algorithm::ES384) => {
            key.curve == EllipticCurve::P384
        }
        (AlgorithmParameters::OctetKeyPair(key), Algorithm::EdDSA) => {
            key.curve == EllipticCurve::Ed25519
        }
        _ => false,
    };
    fits_algorithm
        && header
            .kid
            .as_ref()
            .is_none_or(|kid| common.key_id.as_ref() == Some(kid))
        && common
            .public_key_use
            .as_ref()
            .is_none_or(|key_use| *key_use == PublicKeyUse::Signature)
        && common
            .key_operations
            .as_ref()
            .is_none_or(|operations| operations.contains(&KeyOperations::Verify))
        && common.key_algorithm.is_none_or(|algorithm| {
            Algorithm::try_from(algorithm).is_ok_and(|algorithm| algorithm == header.alg)
        })
}

/// Verifies runtime tokens against the configured issuer.
#[derive(Debug)]
pub(crate) struct TokenVerifier {
    issuer: String,
    audience: Option<Vec<String>>,
    skip_validation: bool,
    http: reqwest::Client,
    override_jwks: Option<Arc<RemoteJwks>>,
    discovered_jwks: OnceCell<Arc<RemoteJwks>>,
    fallback_jwks: Arc<RemoteJwks>,
}

impl TokenVerifier {
    pub(crate) fn new(config: &Config) -> Result<Self> {
        if config.skip_token_validation {
            tracing::warn!("token validation is disabled; this must not be used in production");
        }
        let issuer = config.actions_token_issuer.clone();
        Ok(Self {
            fallback_jwks: RemoteJwks::new(format!("{issuer}/.well-known/jwks")),
            override_jwks: config
                .actions_token_jwks_url
                .as_ref()
                .map(|url| RemoteJwks::new(url.to_string())),
            discovered_jwks: OnceCell::new(),
            skip_validation: config.skip_token_validation,
            audience: config.actions_token_audience.clone(),
            issuer,
            http: reqwest::Client::builder().timeout(FETCH_TIMEOUT).build()?,
        })
    }

    /// The JWKS URL can't be derived from the issuer: an enterprise with a custom issuer value
    /// (`{host}/{enterpriseSlug}`) still serves its JWKS at `{host}`. Ask the OIDC discovery
    /// document instead.
    pub(crate) async fn discover_jwks_url(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Discovery {
            jwks_uri: Option<String>,
        }
        let url = format!("{}/.well-known/openid-configuration", self.issuer);
        let response = self.http.get(&url).send().await?;
        if !response.status().is_success() {
            return Err(Failure::msg(format!(
                "Unexpected status {}",
                response.status()
            )));
        }
        response
            .json::<Discovery>()
            .await?
            .jwks_uri
            .ok_or_else(|| Failure::msg(format!("Discovery document at {url} has no `jwks_uri`")))
    }

    async fn jwks(&self) -> Arc<RemoteJwks> {
        if let Some(jwks) = &self.override_jwks {
            return Arc::clone(jwks);
        }
        let discovered = self
            .discovered_jwks
            .get_or_try_init(|| async { self.discover_jwks_url().await.map(RemoteJwks::new) })
            .await;
        match discovered {
            Ok(jwks) => Arc::clone(jwks),
            Err(error) => {
                tracing::warn!(
                    %error,
                    fallback = self.fallback_jwks.url,
                    "OIDC discovery failed; set ACTIONS_TOKEN_JWKS_URL if validation keeps failing"
                );
                // Deliberately not cached, so the next request retries discovery instead of
                // pinning the process to a URL that may well be the wrong one.
                Arc::clone(&self.fallback_jwks)
            }
        }
    }

    async fn claims(&self, token: &str) -> Result<Claims> {
        if self.skip_validation {
            return Ok(jsonwebtoken::dangerous::insecure_decode::<Claims>(token)?.claims);
        }
        let header = jsonwebtoken::decode_header(token)?;
        let keys = self.jwks().await.keys(&self.http, &header).await?;
        // The issuer and `exp` are required, `nbf` is checked when present, all without leeway.
        // The audience is checked only when configured, and then required.
        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[&self.issuer]);
        validation.validate_nbf = true;
        validation.leeway = 0;
        if let Some(audience) = &self.audience {
            validation.set_audience(audience);
            validation.set_required_spec_claims(&["iss", "exp", "aud"]);
        } else {
            validation.validate_aud = false;
            validation.set_required_spec_claims(&["iss", "exp"]);
        }
        // Without a `kid`, several keys can match; like `jose`, the first that verifies wins.
        let mut verified = Err(Failure::msg("no matching key in JWKS"));
        for jwk in &keys {
            verified = DecodingKey::from_jwk(jwk)
                .and_then(|key| jsonwebtoken::decode::<Claims>(token, &key, &validation))
                .map(|data| data.claims)
                .map_err(Failure::from);
            if verified.is_ok() {
                break;
            }
        }
        verified
    }

    /// Authorizes a request from its `Authorization: Bearer` runtime token.
    #[cfg(test)]
    pub(crate) async fn cache_scope(
        &self,
        headers: &HeaderMap,
    ) -> Result<CacheScope, Unauthorized> {
        self.cache_access(headers)
            .await
            .map(|(scope, _context)| scope)
            .map_err(|rejection| rejection.reason)
    }

    /// Authorizes a request like [`Self::cache_scope`], and says whose it is: the token's owner,
    /// repository and job. A rejection carries them too once the token was verified.
    pub(crate) async fn cache_access(
        &self,
        headers: &HeaderMap,
    ) -> Result<(CacheScope, TokenContext), Box<Rejection>> {
        let token = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .ok_or_else(|| {
                Rejection::unknown(Unauthorized("Authorization header missing or malformed"))
            })?;
        let claims = self.claims(token).await.map_err(|error| {
            tracing::debug!(reason = rejection_reason(&error), "invalid token");
            Rejection::unknown(Unauthorized("Invalid token"))
        })?;
        let context = claims.context();
        let reject = |reason| Rejection::known(Unauthorized(reason), context.clone());
        let Some(scopes) = claims.ac.filter(|ac| !ac.is_empty()) else {
            return Err(reject("Token does not contain cache scopes"));
        };
        let scopes: Vec<ScopeGrant> = serde_json::from_str(&scopes)
            .map_err(|_parse_error| reject("Invalid JSON in cache scopes"))?;
        if scopes.is_empty() {
            return Err(reject("Token does not contain any cache scopes"));
        }
        if scopes.iter().any(|grant| grant.scope.is_empty()) {
            return Err(reject("Invalid cache scopes"));
        }
        let Some(repo_id) = claims.repository_id.filter(|id| !id.is_empty()) else {
            return Err(reject("Token does not contain repository id"));
        };
        Ok((CacheScope { scopes, repo_id }, context))
    }

    /// Verifies a request's runtime token for the artifact service: whose it is, and the runs it
    /// was issued for. `None` for a missing or invalid token, which the caller hands to GitHub
    /// to refuse. Unlike [`Self::cache_access`], cache scopes are not required.
    pub(crate) async fn results_access(&self, headers: &HeaderMap) -> Option<ResultsAccess> {
        let token = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))?;
        let claims = self
            .claims(token)
            .await
            .inspect_err(|error| {
                tracing::debug!(reason = rejection_reason(error), "invalid token");
            })
            .ok()?;
        let runs = match &claims.scp {
            Some(serde_json::Value::String(scp)) => results_scopes(scp),
            _ => Vec::new(),
        };
        Some(ResultsAccess {
            context: claims.context(),
            runs,
        })
    }
}

/// Why a token was rejected, without the token or its claims: JSON errors quote the values they
/// failed on.
fn rejection_reason(error: &Failure) -> String {
    let Failure::Token(error) = error else {
        return error.to_string();
    };
    if let ErrorKind::MissingRequiredClaim(claim) = error.kind() {
        return format!("missing claim `{claim}`");
    }
    if let ErrorKind::InvalidClaimFormat(claim) = error.kind() {
        return format!("invalid claim `{claim}`");
    }
    if matches!(
        error.kind(),
        ErrorKind::Json(_) | ErrorKind::Base64(_) | ErrorKind::Utf8(_)
    ) {
        return "malformed token".to_owned();
    }
    error.to_string()
}

#[cfg(test)]
mod tests;
