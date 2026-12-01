//! Turbo tokens: HS256 JWTs the dashboard mints and this server verifies locally.
//!
//! Claims: `iss` (`zr-dashboard`), `aud` (`zr-turbo`), `own` (numeric owner id), `mode` (`rw` or
//! `ro`), `exp`, `ep` (the owner's token epoch) and optionally `repo`, `lease` and `run`.
//! `owner` and `epoch` are accepted as spellings of `own` and `ep`. The header `kid` picks the
//! key: `current` or `previous`; without one both are tried, current first.

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use serde::Deserialize;

use super::config::{Secret, is_owner_id};

pub(crate) const ISSUER: &str = "zr-dashboard";
pub(crate) const AUDIENCE: &str = "zr-turbo";
/// Seconds of clock difference between the dashboard and this server that an `exp` tolerates.
const LEEWAY_SECONDS: u64 = 5;
/// Longest optional claim kept, so that no database rejects a row for its width.
const MAX_CLAIM_LENGTH: usize = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Mode {
    /// May read and write.
    Rw,
    /// May only read; a PUT is refused.
    Ro,
}

/// A text or numeric claim as text.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Scalar {
    Text(String),
    Number(u64),
}

impl Scalar {
    fn into_text(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Number(number) => number.to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RawClaims {
    #[serde(alias = "owner")]
    own: Scalar,
    mode: Mode,
    #[serde(alias = "epoch")]
    ep: i64,
    repo: Option<Scalar>,
    lease: Option<Scalar>,
    run: Option<Scalar>,
    trusted: Option<bool>,
}

/// Who a verified token speaks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurboToken {
    pub(crate) owner_id: String,
    pub(crate) mode: Mode,
    pub(crate) epoch: i64,
    pub(crate) repo_id: Option<String>,
    pub(crate) lease: Option<String>,
    pub(crate) run_id: Option<String>,
    /// Whether what the token writes is trusted: `false` entries expire sooner. Defaults to true.
    pub(crate) trusted: bool,
}

/// Why a token was refused. None of these carries the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenError {
    /// No `Authorization: Bearer` header.
    Missing,
    /// Not a JWT, a wrong algorithm, key, issuer or audience, or claims of the wrong shape.
    Invalid,
    Expired,
    /// The server has no key, so no token can verify.
    NoKey,
}

impl TokenError {
    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::Missing => "missing token",
            Self::Invalid => "invalid token",
            Self::Expired => "expired token",
            Self::NoKey => "no token key configured",
        }
    }
}

fn optional(claim: Option<Scalar>) -> Option<String> {
    claim
        .map(Scalar::into_text)
        .filter(|text| !text.is_empty() && text.len() <= MAX_CLAIM_LENGTH)
}

#[derive(Debug)]
pub(crate) struct TurboVerifier {
    current: Option<DecodingKey>,
    previous: Option<DecodingKey>,
}

impl TurboVerifier {
    pub(crate) fn new(current: Option<&Secret>, previous: Option<&Secret>) -> Self {
        Self {
            current: current.map(|secret| DecodingKey::from_secret(secret.expose())),
            previous: previous.map(|secret| DecodingKey::from_secret(secret.expose())),
        }
    }

    fn validation() -> Validation {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_issuer(&[ISSUER]);
        validation.set_audience(&[AUDIENCE]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        validation.leeway = LEEWAY_SECONDS;
        validation
    }

    /// Verifies signature, algorithm, issuer, audience and expiry, and reads the claims. Whether
    /// the owner may use turbo and its epoch is the caller's to check.
    pub(crate) fn verify(&self, token: &str) -> Result<TurboToken, TokenError> {
        let header = decode_header(token).map_err(|_error| TokenError::Invalid)?;
        let keys: Vec<&DecodingKey> = match header.kid.as_deref() {
            None => self.current.iter().chain(self.previous.iter()).collect(),
            Some("current") => self.current.iter().collect(),
            // Any other kid names a key that was current once: the previous one. The signature
            // decides.
            Some(_) => self.previous.iter().collect(),
        };
        if self.current.is_none() && self.previous.is_none() {
            return Err(TokenError::NoKey);
        }
        let validation = Self::validation();
        let mut failure = TokenError::Invalid;
        for key in keys {
            match decode::<RawClaims>(token, key, &validation) {
                Ok(data) => return Self::claims(data.claims),
                Err(error) => {
                    // A key that does not match is not a reason to stop: the other may.
                    if matches!(error.kind(), ErrorKind::ExpiredSignature) {
                        failure = TokenError::Expired;
                    }
                }
            }
        }
        Err(failure)
    }

    fn claims(raw: RawClaims) -> Result<TurboToken, TokenError> {
        let owner_id = raw.own.into_text();
        if !is_owner_id(&owner_id) {
            return Err(TokenError::Invalid);
        }
        Ok(TurboToken {
            owner_id,
            mode: raw.mode,
            epoch: raw.ep,
            repo_id: optional(raw.repo),
            lease: optional(raw.lease),
            run_id: optional(raw.run),
            trusted: raw.trusted.unwrap_or(true),
        })
    }
}

/// The bearer token of a request.
pub(crate) fn bearer(headers: &HeaderMap) -> Result<&str, TokenError> {
    let value = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or(TokenError::Missing)?;
    let (scheme, token) = value.split_once(' ').ok_or(TokenError::Invalid)?;
    if scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty() {
        Ok(token.trim())
    } else {
        Err(TokenError::Invalid)
    }
}

#[cfg(test)]
mod tests;
