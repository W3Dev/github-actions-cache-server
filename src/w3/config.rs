//! Configuration of the fork's additions, read from the same variables as upstream's.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use crate::config::ConfigError;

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
}

impl Default for W3Config {
    fn default() -> Self {
        Self {
            allowed_owner_ids: BTreeSet::new(),
            require_owner_allowlist: false,
            events_retention_days: DEFAULT_EVENTS_RETENTION_DAYS,
            event_queue_capacity: DEFAULT_EVENT_QUEUE_CAPACITY,
            lookup_deadline: None,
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
        })
    }
}

#[cfg(test)]
mod tests;
