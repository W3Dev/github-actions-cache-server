//! Who a request is from, and whether their owner may use the cache.

use axum::http::HeaderMap;

use super::events::{EventKind, NewEvent};
use crate::routes::AppState;
use crate::scope::{CacheScope, Unauthorized};

/// Longest identifier an event stores, so that no database rejects a row for its width.
const MAX_ID_LENGTH: usize = 64;

/// A JSON string or integer as text; anything else, or something implausibly long, is absent.
fn scalar(value: Option<&serde_json::Value>, max_length: usize) -> Option<String> {
    let text = match value? {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Number(number) => number.to_string(),
        serde_json::Value::Null
        | serde_json::Value::Bool(_)
        | serde_json::Value::Array(_)
        | serde_json::Value::Object(_) => return None,
    };
    (!text.is_empty() && text.len() <= max_length).then_some(text)
}

/// The identity claims of a runtime token, as far as it has them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[expect(
    clippy::struct_field_names,
    reason = "the fields are the ids of the claims they come from"
)]
pub(crate) struct TokenContext {
    /// `repository_owner_id`: the numeric organization id.
    pub(crate) owner_id: Option<String>,
    pub(crate) repo_id: Option<String>,
    pub(crate) run_id: Option<String>,
    pub(crate) job_id: Option<String>,
    pub(crate) runner_id: Option<String>,
}

impl TokenContext {
    pub(crate) fn from_claims(
        owner_id: Option<&serde_json::Value>,
        repo_id: Option<&str>,
        run_id: Option<&serde_json::Value>,
        job_id: Option<&serde_json::Value>,
        runner_id: Option<&serde_json::Value>,
    ) -> Self {
        let id = |value| scalar(value, MAX_ID_LENGTH);
        Self {
            owner_id: id(owner_id),
            repo_id: repo_id
                .filter(|repo_id| !repo_id.is_empty() && repo_id.len() <= 255)
                .map(str::to_owned),
            run_id: id(run_id),
            job_id: id(job_id),
            runner_id: id(runner_id),
        }
    }

    /// An event of `kind` from this token's job.
    pub(crate) fn event(&self, kind: EventKind) -> NewEvent {
        NewEvent {
            owner_id: self.owner_id.clone(),
            repo_id: self.repo_id.clone(),
            run_id: self.run_id.clone(),
            job_id: self.job_id.clone(),
            runner_id: self.runner_id.clone(),
            ..NewEvent::new(kind)
        }
    }
}

/// Why a request was refused, and whose it was when that is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rejection {
    pub(crate) reason: Unauthorized,
    /// Only for tokens whose signature was verified; claims of any other are not evidence.
    context: Option<TokenContext>,
}

impl Rejection {
    pub(crate) fn unknown(reason: Unauthorized) -> Box<Self> {
        Box::new(Self {
            reason,
            context: None,
        })
    }

    pub(crate) fn known(reason: Unauthorized, context: TokenContext) -> Box<Self> {
        Box::new(Self {
            reason,
            context: Some(context),
        })
    }

    /// The event to log, only for a refusal of a verified token. A request with a missing or
    /// invalid token is anonymous: logging it would let anything that can reach the port fill
    /// the table.
    fn event(&self) -> Option<NewEvent> {
        self.context
            .as_ref()
            .map(|context| context.event(EventKind::AuthRejected))
    }
}

impl AppState {
    /// Authorizes a cache request: a valid token, from an owner the allowlist permits. A refusal
    /// is logged as an event.
    pub(crate) async fn authorize(
        &self,
        headers: &HeaderMap,
    ) -> Result<(CacheScope, TokenContext), Unauthorized> {
        let outcome = self
            .verifier
            .cache_access(headers)
            .await
            .and_then(|(scope, context)| {
                if self.w3.owners.permits(context.owner_id.as_deref()) {
                    Ok((scope, context))
                } else {
                    Err(Rejection::known(Unauthorized("owner not allowed"), context))
                }
            });
        outcome.map_err(|rejection| {
            if let Some(event) = rejection.event() {
                self.w3.rejections.record(&self.w3.events, event);
            }
            rejection.reason
        })
    }
}

#[cfg(test)]
mod tests;
