//! Prometheus metrics.

use prometheus::{IntCounter, IntCounterVec, IntGauge, Opts, Registry, TextEncoder};

use crate::db::Db;
use crate::error::Result;

/// Process-wide registry; scale with replicas and aggregate in `PromQL`.
#[derive(Debug)]
pub(crate) struct Metrics {
    registry: Registry,
    requests: IntCounterVec,
    uploads: IntCounter,
    storage_bytes: IntGauge,
    turbo_requests: IntCounterVec,
    turbo_put_bytes: IntCounter,
    turbo_auth_failures: IntCounter,
    turbo_analytics_events: IntCounter,
    turbo_stored_bytes: IntGauge,
}

/// Outcome of a download-URL lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LookupResult {
    Hit,
    Miss,
}

impl Metrics {
    pub(crate) fn new() -> Result<Self, prometheus::Error> {
        let registry = Registry::new();
        registry.register(Box::new(
            prometheus::process_collector::ProcessCollector::for_self(),
        ))?;
        let requests = IntCounterVec::new(
            Opts::new(
                "cache_requests_total",
                "Cache download-URL lookups by result. A restore-key prefix match counts as a hit.",
            ),
            &["result"],
        )?;
        // Materialise both series at 0 so dashboards see them before the first event.
        for result in ["hit", "miss"] {
            drop(requests.with_label_values(&[result]));
        }
        let uploads = IntCounter::new(
            "cache_uploads_total",
            "Cache uploads finalized into cache entries.",
        )?;
        let storage_bytes = IntGauge::new(
            "cache_storage_bytes",
            "Total bytes of finalized cache payloads tracked across storage locations.",
        )?;
        let turbo_requests = IntCounterVec::new(
            Opts::new(
                "turbo_requests_total",
                "Turbo remote cache requests by result: hit, miss, put or rejected.",
            ),
            &["result"],
        )?;
        for result in ["hit", "miss", "put", "rejected"] {
            drop(turbo_requests.with_label_values(&[result]));
        }
        let turbo_put_bytes =
            IntCounter::new("turbo_put_bytes_total", "Bytes of turbo artifacts stored.")?;
        let turbo_auth_failures = IntCounter::new(
            "turbo_auth_failures_total",
            "Turbo requests refused for their token, or for an owner without turbo.",
        )?;
        let turbo_analytics_events = IntCounter::new(
            "turbo_analytics_events_total",
            "Analytics events turbo sent, which are counted and discarded.",
        )?;
        let turbo_stored_bytes = IntGauge::new(
            "turbo_stored_bytes",
            "Bytes of turbo artifacts stored, as recorded at upload.",
        )?;
        registry.register(Box::new(turbo_requests.clone()))?;
        registry.register(Box::new(turbo_put_bytes.clone()))?;
        registry.register(Box::new(turbo_auth_failures.clone()))?;
        registry.register(Box::new(turbo_analytics_events.clone()))?;
        registry.register(Box::new(turbo_stored_bytes.clone()))?;
        registry.register(Box::new(requests.clone()))?;
        registry.register(Box::new(uploads.clone()))?;
        registry.register(Box::new(storage_bytes.clone()))?;
        Ok(Self {
            registry,
            requests,
            uploads,
            storage_bytes,
            turbo_requests,
            turbo_put_bytes,
            turbo_auth_failures,
            turbo_analytics_events,
            turbo_stored_bytes,
        })
    }

    pub(crate) fn record_lookup(&self, result: LookupResult) {
        let label = match result {
            LookupResult::Hit => "hit",
            LookupResult::Miss => "miss",
        };
        self.requests.with_label_values(&[label]).inc();
    }

    pub(crate) fn record_upload(&self) {
        self.uploads.inc();
    }

    /// Counts a turbo request; `result` is `hit`, `miss`, `put` or `rejected`.
    pub(crate) fn record_turbo(&self, result: &str) {
        self.turbo_requests.with_label_values(&[result]).inc();
    }

    pub(crate) fn record_turbo_put_bytes(&self, bytes: u64) {
        self.turbo_put_bytes.inc_by(bytes);
    }

    pub(crate) fn record_turbo_auth_failure(&self) {
        self.turbo_auth_failures.inc();
    }

    pub(crate) fn record_turbo_analytics(&self, events: u64) {
        self.turbo_analytics_events.inc_by(events);
    }

    /// Renders the text exposition, computing storage bytes from the recorded payload sizes;
    /// rows predating size tracking read as 0 until reconciled on the next startup.
    pub(crate) async fn render(&self, db: &Db) -> Result<String> {
        self.storage_bytes.set(db.stored_bytes().await?);
        self.turbo_stored_bytes.set(
            i64::try_from(crate::w3::turbo_store::stored_bytes(db, None).await?)
                .unwrap_or(i64::MAX),
        );
        Ok(TextEncoder::new().encode_to_string(&self.registry.gather())?)
    }
}
