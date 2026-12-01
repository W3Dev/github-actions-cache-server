//! Configuration of the fork's additions, read from the same variables as upstream's.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use crate::config::ConfigError;

/// Largest single turbo artifact accepted unless `TURBO_MAX_ARTIFACT_BYTES` says otherwise.
const DEFAULT_TURBO_MAX_ARTIFACT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Bytes all turbo artifacts may occupy unless `TURBO_MAX_BYTES` says otherwise.
const DEFAULT_TURBO_MAX_BYTES: u64 = 40 * 1024 * 1024 * 1024;
/// Shortest `TURBO_TOKEN_SECRET`; HS256 keys shorter than the hash are guessable.
const MIN_TURBO_SECRET_BYTES: usize = 32;

/// A secret that never shows up in logs or debug output.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Secret(String);

impl Secret {
    pub(crate) fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub(crate) const fn expose(&self) -> &[u8] {
        self.0.as_bytes()
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// Days of event history kept unless `EVENTS_RETENTION_DAYS` says otherwise.
const DEFAULT_EVENTS_RETENTION_DAYS: u32 = 30;
/// Events that may wait for the writer before new ones are dropped.
const DEFAULT_EVENT_QUEUE_CAPACITY: usize = 10_000;

/// Fork-specific settings; every default keeps upstream's behaviour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct W3Config {
    /// Numeric organization ids (`repository_owner_id`) allowed in addition to the stored ones.
    pub(crate) allowed_owner_ids: BTreeSet<String>,
    /// Rejects tokens of owners that are not allowed; off accepts every owner.
    pub(crate) require_owner_allowlist: bool,
    /// Days events are kept; 0 keeps them forever.
    pub(crate) events_retention_days: u32,
    /// Capacity of the queue between request handlers and the event writer.
    pub(crate) event_queue_capacity: usize,
    /// How long a lookup may take before it is answered as a miss; `None` waits as long as it
    /// takes.
    pub(crate) lookup_deadline: Option<Duration>,
    /// Serves the Turborepo remote cache (`/v8`); off, the whole surface answers 404.
    pub(crate) turbo_enabled: bool,
    /// HS256 key of the turbo tokens the dashboard mints.
    pub(crate) turbo_token_secret: Option<Secret>,
    /// The key before a rotation, still accepted while the old tokens expire.
    pub(crate) turbo_token_secret_previous: Option<Secret>,
    /// Largest turbo artifact; a larger one is refused with 413.
    pub(crate) turbo_max_artifact_bytes: u64,
    /// Bytes all turbo artifacts may occupy together; least recently read ones are evicted past it.
    pub(crate) turbo_max_bytes: u64,
}

impl Default for W3Config {
    fn default() -> Self {
        Self {
            allowed_owner_ids: BTreeSet::new(),
            require_owner_allowlist: false,
            events_retention_days: DEFAULT_EVENTS_RETENTION_DAYS,
            event_queue_capacity: DEFAULT_EVENT_QUEUE_CAPACITY,
            lookup_deadline: None,
            turbo_enabled: false,
            turbo_token_secret: None,
            turbo_token_secret_previous: None,
            turbo_max_artifact_bytes: DEFAULT_TURBO_MAX_ARTIFACT_BYTES,
            turbo_max_bytes: DEFAULT_TURBO_MAX_BYTES,
        }
    }
}

/// Whether `id` is a numeric owner id as GitHub issues them.
pub(crate) fn is_owner_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 20 && id.bytes().all(|byte| byte.is_ascii_digit())
}

fn invalid(name: &str, problem: &str) -> ConfigError {
    ConfigError::Invalid(format!("{name}: {problem}"))
}

fn number<T: std::str::FromStr>(
    vars: &HashMap<String, String>,
    name: &str,
    default: T,
) -> Result<T, ConfigError> {
    vars.get(name).map_or(Ok(default), |raw| {
        raw.trim()
            .parse()
            .map_err(|_error| invalid(name, &format!("{raw:?} is not a non-negative integer")))
    })
}

fn flag(vars: &HashMap<String, String>, name: &str) -> Result<bool, ConfigError> {
    match vars.get(name).map(|raw| raw.trim().to_ascii_lowercase()) {
        None => Ok(false),
        Some(raw) if raw == "true" => Ok(true),
        Some(raw) if raw == "false" => Ok(false),
        Some(raw) => Err(invalid(name, &format!("{raw:?} is not true or false"))),
    }
}

impl W3Config {
    /// Reads the variables upstream's parser already collected; empty ones are absent.
    pub(crate) fn from_set(vars: &HashMap<String, String>) -> Result<Self, ConfigError> {
        let mut allowed_owner_ids = BTreeSet::new();
        for id in vars
            .get("ALLOWED_OWNER_IDS")
            .map(String::as_str)
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            if !is_owner_id(id) {
                return Err(invalid(
                    "ALLOWED_OWNER_IDS",
                    &format!("{id:?} is not a numeric owner id"),
                ));
            }
            allowed_owner_ids.insert(id.to_owned());
        }
        let require_owner_allowlist = flag(vars, "REQUIRE_OWNER_ALLOWLIST")?;
        // A typo must not lock every runner out.
        if require_owner_allowlist && allowed_owner_ids.is_empty() {
            tracing::warn!(
                "REQUIRE_OWNER_ALLOWLIST is on without ALLOWED_OWNER_IDS; only owners added \
                 through the management API are accepted"
            );
        }
        let turbo_enabled = flag(vars, "TURBO_ENABLED")?;
        let secret = |name: &str| -> Result<Option<Secret>, ConfigError> {
            let Some(value) = vars
                .get(name)
                .map(|raw| raw.trim())
                .filter(|raw| !raw.is_empty())
            else {
                return Ok(None);
            };
            if value.len() < MIN_TURBO_SECRET_BYTES {
                return Err(invalid(
                    name,
                    &format!("must be at least {MIN_TURBO_SECRET_BYTES} bytes"),
                ));
            }
            Ok(Some(Secret::new(value)))
        };
        let turbo_token_secret = secret("TURBO_TOKEN_SECRET")?;
        let turbo_token_secret_previous = secret("TURBO_TOKEN_SECRET_PREVIOUS")?;
        // Without a key no token verifies; refuse to start rather than serve a dead surface.
        if turbo_enabled && turbo_token_secret.is_none() {
            return Err(invalid(
                "TURBO_TOKEN_SECRET",
                "is required when TURBO_ENABLED is true",
            ));
        }
        Ok(Self {
            allowed_owner_ids,
            require_owner_allowlist,
            events_retention_days: number(
                vars,
                "EVENTS_RETENTION_DAYS",
                DEFAULT_EVENTS_RETENTION_DAYS,
            )?,
            event_queue_capacity: number(
                vars,
                "EVENT_QUEUE_CAPACITY",
                DEFAULT_EVENT_QUEUE_CAPACITY,
            )?
            .max(1),
            lookup_deadline: Some(number(vars, "LOOKUP_DEADLINE_MS", 0_u64)?)
                .filter(|millis| *millis != 0)
                .map(Duration::from_millis),
            turbo_enabled,
            turbo_token_secret,
            turbo_token_secret_previous,
            turbo_max_artifact_bytes: number(
                vars,
                "TURBO_MAX_ARTIFACT_BYTES",
                DEFAULT_TURBO_MAX_ARTIFACT_BYTES,
            )?,
            turbo_max_bytes: number(vars, "TURBO_MAX_BYTES", DEFAULT_TURBO_MAX_BYTES)?,
        })
    }
}

#[cfg(test)]
mod tests;
