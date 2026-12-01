//! Retention policies: limits on what the cache keeps, per owner, per repository or globally.
//!
//! A policy row names an owner, a repository, both or neither (the global default). For each
//! entry, every limit is taken from the most specific row that sets it, in this order: owner and
//! repository, repository, owner, global. Rows with a `null` limit fall through to the next.
//!
//! `maxBytes` is a size cap rather than an age: a row with a repository caps that repository, a
//! row with only an owner caps the owner's total, and the global row is the default cap of each
//! repository without one of its own. [`plan`] decides what to delete and is pure, so it is
//! tested without storage; the cleanup task executes it through the storage deletion guards.

use std::collections::{BTreeMap, BTreeSet};

use sea_orm::ActiveValue::Set;
use sea_orm::{EntityTrait as _, QueryOrder as _, TransactionTrait as _};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use super::entities::policies;
use crate::db::{Db, now_ms};
use crate::error::Result;

const HOUR_MS: i64 = 60 * 60 * 1000;
const DAY_MS: i64 = 24 * HOUR_MS;
/// Scopes of pull request refs, the ones `prScopeTtlHours` applies to.
const PR_SCOPE_PREFIX: &str = "refs/pull/";

/// Whether a repository may restore entries saved by other repositories of its organization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ShareMode {
    /// Only the repository's own entries (upstream's behaviour).
    Off,
    /// Also entries other repositories saved from their default branch.
    DefaultBranch,
    /// Also any entry of any other repository, whatever the scope it was saved under.
    All,
}

impl ShareMode {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::DefaultBranch => "default-branch",
            Self::All => "all",
        }
    }

    /// A stored value; one this version does not know is read as `off`, the safe side.
    fn parse(raw: &str) -> Self {
        match raw {
            "default-branch" => Self::DefaultBranch,
            "all" => Self::All,
            _ => Self::Off,
        }
    }
}

/// One row of the policy list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Policy {
    pub(crate) owner_id: Option<String>,
    pub(crate) repo_id: Option<String>,
    pub(crate) max_bytes: Option<i64>,
    pub(crate) keep_newest_per_version: Option<i64>,
    pub(crate) pr_scope_ttl_hours: Option<i64>,
    pub(crate) idle_ttl_days: Option<i64>,
    pub(crate) share_across_repos: Option<ShareMode>,
    /// The longest a self-hosted artifact is kept, in days.
    pub(crate) artifact_retention_days: Option<i64>,
    /// Bytes of turbo artifacts an owner may keep.
    pub(crate) turbo_max_bytes: Option<i64>,
    /// Days a turbo artifact may go unread.
    pub(crate) turbo_idle_ttl_days: Option<i64>,
    /// Days an artifact written by an untrusted token may go unread.
    pub(crate) turbo_untrusted_ttl_days: Option<i64>,
}

/// Days an artifact is kept when no policy says otherwise, like GitHub's default.
pub(crate) const DEFAULT_ARTIFACT_RETENTION_DAYS: i64 = 30;

impl Policy {
    fn key(&self) -> String {
        format!(
            "{}/{}",
            self.owner_id.as_deref().unwrap_or_default(),
            self.repo_id.as_deref().unwrap_or_default()
        )
    }
}

impl From<policies::Model> for Policy {
    fn from(row: policies::Model) -> Self {
        Self {
            owner_id: row.owner_id,
            repo_id: row.repo_id,
            max_bytes: row.max_bytes,
            keep_newest_per_version: row.keep_newest_per_version,
            pr_scope_ttl_hours: row.pr_scope_ttl_hours,
            idle_ttl_days: row.idle_ttl_days,
            share_across_repos: row.share_across_repos.as_deref().map(ShareMode::parse),
            artifact_retention_days: row.artifact_retention_days,
            turbo_max_bytes: row.turbo_max_bytes,
            turbo_idle_ttl_days: row.turbo_idle_ttl_days,
            turbo_untrusted_ttl_days: row.turbo_untrusted_ttl_days,
        }
    }
}

/// Why a policy list was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub(crate) struct Invalid(pub(crate) String);

/// Checks a list before it replaces the stored one: positive limits, no policy twice.
pub(crate) fn validate(items: &[Policy]) -> Result<(), Invalid> {
    let mut seen = BTreeSet::new();
    for item in items {
        if !seen.insert(item.key()) {
            return Err(Invalid(format!(
                "Policy for owner {:?} and repo {:?} appears twice",
                item.owner_id, item.repo_id
            )));
        }
        for (name, value) in [
            ("maxBytes", item.max_bytes),
            ("keepNewestPerVersion", item.keep_newest_per_version),
            ("prScopeTtlHours", item.pr_scope_ttl_hours),
            ("idleTtlDays", item.idle_ttl_days),
            ("artifactRetentionDays", item.artifact_retention_days),
            ("turboMaxBytes", item.turbo_max_bytes),
            ("turboIdleTtlDays", item.turbo_idle_ttl_days),
            ("turboUntrustedTtlDays", item.turbo_untrusted_ttl_days),
        ] {
            if value.is_some_and(|value| value < 1) {
                return Err(Invalid(format!("{name} must be at least 1 or null")));
            }
        }
        if item.repo_id.as_deref().is_some_and(|repo| repo.len() > 200) {
            return Err(Invalid("repoId is too long".to_owned()));
        }
    }
    Ok(())
}

pub(crate) async fn load(db: &Db) -> Result<Vec<Policy>> {
    Ok(policies::Entity::find()
        .order_by_asc(policies::COLUMN.policy_key)
        .all(&db.pool)
        .await?
        .into_iter()
        .map(Policy::from)
        .collect())
}

/// Replaces the stored policies atomically.
pub(crate) async fn replace(db: &Db, items: &[Policy]) -> Result<()> {
    let tx = db.pool.begin().await?;
    policies::Entity::delete_many().exec(&tx).await?;
    if !items.is_empty() {
        let updated_at = now_ms();
        policies::Entity::insert_many(items.iter().map(|item| policies::ActiveModel {
            policy_key: Set(item.key()),
            owner_id: Set(item.owner_id.clone()),
            repo_id: Set(item.repo_id.clone()),
            max_bytes: Set(item.max_bytes),
            keep_newest_per_version: Set(item.keep_newest_per_version),
            pr_scope_ttl_hours: Set(item.pr_scope_ttl_hours),
            idle_ttl_days: Set(item.idle_ttl_days),
            share_across_repos: Set(item.share_across_repos.map(|mode| mode.as_str().to_owned())),
            artifact_retention_days: Set(item.artifact_retention_days),
            turbo_max_bytes: Set(item.turbo_max_bytes),
            turbo_idle_ttl_days: Set(item.turbo_idle_ttl_days),
            turbo_untrusted_ttl_days: Set(item.turbo_untrusted_ttl_days),
            updated_at: Set(updated_at),
        }))
        .exec_without_returning(&tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// How long a restore may see the policies as they were. Another replica's change takes this
/// long to arrive; this process's own changes invalidate at once.
const POLICY_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(10);

/// The policy list kept in memory, so that a restore that misses does not read the table.
#[derive(Debug, Default)]
pub(crate) struct PolicyCache {
    loaded: std::sync::Mutex<Option<(std::time::Instant, std::sync::Arc<[Policy]>)>>,
    /// Bumped by every `invalidate`, so a load that began before one is not cached.
    generation: std::sync::atomic::AtomicU64,
}

impl PolicyCache {
    pub(crate) fn invalidate(&self) {
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self
            .loaded
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    async fn policies(&self, db: &Db) -> Result<std::sync::Arc<[Policy]>> {
        let fresh = || {
            self.loaded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .filter(|(at, _)| at.elapsed() < POLICY_CACHE_TTL)
                .map(|(_, policies)| std::sync::Arc::clone(policies))
        };
        if let Some(policies) = fresh() {
            return Ok(policies);
        }
        let started = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        let policies: std::sync::Arc<[Policy]> = std::sync::Arc::from(load(db).await?);
        {
            let mut loaded = self
                .loaded
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // A policy change landed while loading: these may be the old ones, so use them once
            // without caching them.
            if self.generation.load(std::sync::atomic::Ordering::SeqCst) == started {
                *loaded = Some((std::time::Instant::now(), std::sync::Arc::clone(&policies)));
            }
        }
        Ok(policies)
    }

    /// The sharing mode of a repository's restores.
    pub(crate) async fn share_mode(
        &self,
        db: &Db,
        owner: Option<&str>,
        repo: &str,
    ) -> Result<ShareMode> {
        Ok(effective_share(&self.policies(db).await?, owner, repo))
    }

    /// The turbo limits of an owner.
    pub(crate) async fn turbo_limits(
        &self,
        db: &Db,
        owner: &str,
    ) -> Result<super::turbo_store::Limits> {
        Ok(super::turbo_store::limits(&self.policies(db).await?, owner))
    }

    /// The days an artifact of a repository is kept at most.
    pub(crate) async fn artifact_retention_days(
        &self,
        db: &Db,
        owner: Option<&str>,
        repo: &str,
    ) -> Result<i64> {
        Ok(Rules(&self.policies(db).await?)
            .applicable(owner, repo)
            .find_map(|policy| policy.artifact_retention_days)
            .unwrap_or(DEFAULT_ARTIFACT_RETENTION_DAYS))
    }
}

/// A cache entry as policies see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub(crate) location_id: String,
    pub(crate) folder_name: String,
    pub(crate) owner_id: Option<String>,
    pub(crate) repo_id: String,
    pub(crate) key: String,
    pub(crate) scope: String,
    pub(crate) version: String,
    /// Bytes of the payload as recorded at upload; 0 when unknown.
    pub(crate) size_bytes: u64,
    pub(crate) updated_at: i64,
    /// Last download, else the last save: the entry's recency.
    pub(crate) last_used_at: i64,
}

/// What a candidate was deleted for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
    Idle,
    PrScope,
    KeepNewest,
    RepoMaxBytes,
    OwnerMaxBytes,
}

/// The limits that apply to an entry, after falling through the policy list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Limits {
    keep_newest: Option<i64>,
    pr_ttl_hours: Option<i64>,
    idle_ttl_days: Option<i64>,
}

struct Rules<'a>(&'a [Policy]);

impl Rules<'_> {
    /// Rows applying to `owner` and `repo`, most specific first.
    fn applicable<'s>(
        &'s self,
        owner: Option<&'s str>,
        repo: &'s str,
    ) -> impl Iterator<Item = &'s Policy> {
        let specificity =
            move |policy: &Policy| match (policy.owner_id.as_deref(), policy.repo_id.as_deref()) {
                (Some(o), Some(r)) if Some(o) == owner && r == repo => Some(0),
                (None, Some(r)) if r == repo => Some(1),
                (Some(o), None) if Some(o) == owner => Some(2),
                (None, None) => Some(3),
                _ => None,
            };
        let mut rows: Vec<(u8, &Policy)> = self
            .0
            .iter()
            .filter_map(|policy| specificity(policy).map(|rank| (rank, policy)))
            .collect();
        rows.sort_by_key(|(rank, _)| *rank);
        rows.into_iter().map(|(_, policy)| policy)
    }

    fn limits(&self, owner: Option<&str>, repo: &str) -> Limits {
        let first = |pick: fn(&Policy) -> Option<i64>| self.applicable(owner, repo).find_map(pick);
        Limits {
            keep_newest: first(|policy| policy.keep_newest_per_version),
            pr_ttl_hours: first(|policy| policy.pr_scope_ttl_hours),
            idle_ttl_days: first(|policy| policy.idle_ttl_days),
        }
    }

    /// The cap of a repository: its own, else the global default. Owner-only rows cap the owner.
    fn repo_cap(&self, owner: Option<&str>, repo: &str) -> Option<i64> {
        self.applicable(owner, repo)
            .filter(|policy| policy.repo_id.is_some() || policy.owner_id.is_none())
            .find_map(|policy| policy.max_bytes)
    }

    /// The sharing mode that applies to `repo` of `owner`: the most specific policy that sets it,
    /// else `off`.
    fn share_mode(&self, owner: Option<&str>, repo: &str) -> ShareMode {
        self.applicable(owner, repo)
            .find_map(|policy| policy.share_across_repos)
            .unwrap_or(ShareMode::Off)
    }

    fn owner_cap(&self, owner: &str) -> Option<i64> {
        self.0
            .iter()
            .find(|policy| policy.owner_id.as_deref() == Some(owner) && policy.repo_id.is_none())
            .and_then(|policy| policy.max_bytes)
    }
}

/// The sharing mode of a repository's restores. Without an owner nothing is ever shared.
pub(crate) fn effective_share(policies: &[Policy], owner: Option<&str>, repo: &str) -> ShareMode {
    if owner.is_none() {
        return ShareMode::Off;
    }
    Rules(policies).share_mode(owner, repo)
}

/// A key without its run-specific tail: trailing `-` separated segments are removed while they
/// are a hex string of at least 6 characters with a letter in it (a hash), a run number of at
/// least 8 digits, or a UUID (also one spanning five segments). A short number (an attempt, `1`)
/// is removed only right behind another run-specific segment; on its own it is part of the key,
/// as in a matrix (`deps-node-18`, `deps-ubuntu-20-04`). The first segment is always kept, so a
/// key made only of such segments is its own family.
///
/// `pnpm-cache-Linux-x64-123baa0095a0` is `pnpm-cache-Linux-x64`, `zr-canary-46235780074-1` is
/// `zr-canary`. A word that happens to be hex of 6 or more letters (`decade`) at the end of a key
/// is taken for a hash.
pub(crate) fn key_family(key: &str) -> &str {
    fn is_hex(segment: &str) -> bool {
        !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_hexdigit())
    }
    fn is_digits(segment: &str) -> bool {
        !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_digit())
    }
    /// A hash or a run id, which no version number or matrix leg is.
    fn run_specific(segment: &str) -> bool {
        if is_digits(segment) {
            segment.len() >= 8
        } else {
            segment.len() >= 6 && is_hex(segment)
        }
    }
    // A UUID is five segments of 8, 4, 4, 4 and 12 hex digits, ending just before `end`.
    fn uuid_start(segments: &[&str], end: usize) -> Option<usize> {
        end.checked_sub(5)
            .filter(|&start| start >= 1)
            .filter(|&start| {
                segments.get(start..end).is_some_and(|tail| {
                    tail.iter()
                        .zip([8, 4, 4, 4, 12])
                        .all(|(segment, length)| segment.len() == length && is_hex(segment))
                })
            })
    }
    let segments: Vec<&str> = key.split('-').collect();
    let mut end = segments.len();
    while end > 1 {
        let last = segments.get(end.saturating_sub(1)).copied().unwrap_or("");
        if let Some(start) = uuid_start(&segments, end) {
            end = start;
        } else if run_specific(last) {
            end = end.saturating_sub(1);
        } else if is_digits(last) && end > 2 {
            // A short number counts only behind a run-specific segment or a UUID.
            let before = end.saturating_sub(1);
            let behind = segments
                .get(before.saturating_sub(1))
                .copied()
                .unwrap_or("");
            if run_specific(behind) || uuid_start(&segments, before).is_some() {
                end = before;
            } else {
                break;
            }
        } else {
            break;
        }
    }
    // `end` is a count of segments, so the family is the key up to the end of segment `end - 1`.
    let length = segments
        .iter()
        .take(end)
        .map(|segment| segment.len())
        .sum::<usize>()
        .saturating_add(end.saturating_sub(1));
    key.get(..length).unwrap_or(key)
}

/// Usage is brought down to this share of a cap, so the next upload does not trigger another
/// round; the same margin as the global budget's.
const CAP_TARGET_PERCENT: u64 = 90;

fn cap_target(cap: i64) -> u64 {
    u64::try_from(cap)
        .unwrap_or(0)
        .saturating_mul(CAP_TARGET_PERCENT)
        .checked_div(100)
        .unwrap_or(0)
}

/// What to delete as of `now`, in the order to delete it. Age limits come first, then
/// keep-newest, then caps by least recent use, so a cap never evicts what an age limit would
/// have removed anyway.
#[expect(
    clippy::indexing_slicing,
    reason = "every index comes from enumerating `candidates` itself, and `alive` and `limits` \
              have one slot per candidate"
)]
pub(crate) fn plan<'a>(
    candidates: &'a [Candidate],
    policies: &[Policy],
    now: i64,
) -> Vec<(&'a Candidate, Reason)> {
    let rules = Rules(policies);
    let mut doomed: Vec<(usize, Reason)> = Vec::new();
    let mut alive: Vec<bool> = vec![true; candidates.len()];
    let limits: Vec<Limits> = candidates
        .iter()
        .map(|candidate| rules.limits(candidate.owner_id.as_deref(), &candidate.repo_id))
        .collect();

    // Age limits.
    for (index, candidate) in candidates.iter().enumerate() {
        let limit = limits[index];
        let idle = limit.idle_ttl_days.is_some_and(|days| {
            candidate.last_used_at < now.saturating_sub(days.saturating_mul(DAY_MS))
        });
        let expired_pr = candidate.scope.starts_with(PR_SCOPE_PREFIX)
            && limit.pr_ttl_hours.is_some_and(|hours| {
                candidate.last_used_at < now.saturating_sub(hours.saturating_mul(HOUR_MS))
            });
        if idle || expired_pr {
            alive[index] = false;
            doomed.push((index, if idle { Reason::Idle } else { Reason::PrScope }));
        }
    }

    // Keep the newest N saves of each (repository, scope, version, key family).
    let mut groups: BTreeMap<(&str, &str, &str, &str), Vec<usize>> = BTreeMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if alive[index] && limits[index].keep_newest.is_some() {
            groups
                .entry((
                    &candidate.repo_id,
                    &candidate.scope,
                    &candidate.version,
                    key_family(&candidate.key),
                ))
                .or_default()
                .push(index);
        }
    }
    for mut group in groups.into_values() {
        group.sort_by_key(|&index| std::cmp::Reverse(candidates[index].updated_at));
        // The newest entry's limit speaks for the group.
        let keep = group
            .first()
            .and_then(|&index| limits[index].keep_newest)
            .and_then(|keep| usize::try_from(keep).ok())
            .unwrap_or(usize::MAX);
        for &index in group.iter().skip(keep) {
            alive[index] = false;
            doomed.push((index, Reason::KeepNewest));
        }
    }

    // Size caps, repositories first, then owners.
    let mut repos: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut owners: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if !alive[index] {
            continue;
        }
        repos.entry(&candidate.repo_id).or_default().push(index);
        if let Some(owner) = candidate.owner_id.as_deref() {
            owners.entry(owner).or_default().push(index);
        }
    }
    let mut evict = |members: &[usize], cap: Option<i64>, reason: Reason| {
        let Some(cap) = cap else { return };
        let mut members: Vec<usize> = members
            .iter()
            .copied()
            .filter(|&index| alive[index])
            .collect();
        let mut used: u64 = members
            .iter()
            .map(|&index| candidates[index].size_bytes)
            .fold(0, u64::saturating_add);
        if used <= u64::try_from(cap).unwrap_or(0) {
            return;
        }
        let target = cap_target(cap);
        members
            .sort_by_key(|&index| (candidates[index].last_used_at, candidates[index].updated_at));
        for index in members {
            if used <= target {
                break;
            }
            alive[index] = false;
            used = used.saturating_sub(candidates[index].size_bytes);
            doomed.push((index, reason));
        }
    };
    for (repo, members) in &repos {
        let owner = members
            .iter()
            .find_map(|&index| candidates[index].owner_id.as_deref());
        evict(members, rules.repo_cap(owner, repo), Reason::RepoMaxBytes);
    }
    for (owner, members) in &owners {
        evict(members, rules.owner_cap(owner), Reason::OwnerMaxBytes);
    }
    doomed
        .into_iter()
        .map(|(index, reason)| (&candidates[index], reason))
        .collect()
}

#[cfg(test)]
mod tests;
