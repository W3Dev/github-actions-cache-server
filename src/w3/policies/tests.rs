use super::*;

const NOW: i64 = 100 * DAY_MS;

fn candidate(id: &str, repo: &str, scope: &str, size: u64, age_ms: i64) -> Candidate {
    Candidate {
        location_id: id.to_owned(),
        folder_name: format!("folder-{id}"),
        owner_id: Some("7".to_owned()),
        repo_id: repo.to_owned(),
        key: "deps".to_owned(),
        scope: scope.to_owned(),
        version: "v1".to_owned(),
        size_bytes: size,
        updated_at: NOW.saturating_sub(age_ms),
        last_used_at: NOW.saturating_sub(age_ms),
    }
}

fn ids(doomed: &[(&Candidate, Reason)]) -> Vec<String> {
    let mut ids: Vec<String> = doomed
        .iter()
        .map(|(candidate, _)| candidate.location_id.clone())
        .collect();
    ids.sort();
    ids
}

#[test]
fn no_policies_delete_nothing() {
    let candidates = [candidate("a", "1", "refs/heads/main", 10, 90 * DAY_MS)];
    assert_eq!(plan(&candidates, &[], NOW), vec![]);
}

#[test]
fn idle_ttl_deletes_entries_unused_for_longer() {
    let candidates = [
        candidate("old", "1", "refs/heads/main", 10, 8 * DAY_MS),
        candidate("new", "1", "refs/heads/main", 10, 6 * DAY_MS),
    ];
    let policies = [Policy {
        idle_ttl_days: Some(7),
        ..Policy::default()
    }];
    let doomed = plan(&candidates, &policies, NOW);
    assert_eq!(ids(&doomed), ["old"]);
    assert_eq!(doomed[0].1, Reason::Idle);
}

#[test]
fn pr_ttl_applies_to_pull_request_scopes_only() {
    let candidates = [
        candidate("pr", "1", "refs/pull/5/merge", 10, 30 * HOUR_MS),
        candidate("main", "1", "refs/heads/main", 10, 30 * HOUR_MS),
        candidate("fresh-pr", "1", "refs/pull/6/merge", 10, 2 * HOUR_MS),
    ];
    let policies = [Policy {
        pr_scope_ttl_hours: Some(24),
        ..Policy::default()
    }];
    let doomed = plan(&candidates, &policies, NOW);
    assert_eq!(ids(&doomed), ["pr"]);
    assert_eq!(doomed[0].1, Reason::PrScope);
}

#[test]
fn keep_newest_is_per_repo_scope_and_version() {
    let mut other_version = candidate("v2", "1", "refs/heads/main", 1, 9 * HOUR_MS);
    other_version.version = "v2".to_owned();
    let candidates = [
        candidate("a", "1", "refs/heads/main", 1, HOUR_MS),
        candidate("b", "1", "refs/heads/main", 1, 2 * HOUR_MS),
        candidate("c", "1", "refs/heads/main", 1, 3 * HOUR_MS),
        candidate("other-scope", "1", "refs/heads/dev", 1, 4 * HOUR_MS),
        candidate("other-repo", "2", "refs/heads/main", 1, 5 * HOUR_MS),
        other_version,
    ];
    let policies = [Policy {
        keep_newest_per_version: Some(2),
        ..Policy::default()
    }];
    let doomed = plan(&candidates, &policies, NOW);
    assert_eq!(ids(&doomed), ["c"], "only the third newest goes");
    assert_eq!(doomed[0].1, Reason::KeepNewest);
}

#[test]
fn keep_newest_groups_by_key_family() {
    let keyed = |id: &str, key: &str, age: i64| {
        let mut candidate = candidate(id, "1", "refs/heads/main", 1, age);
        candidate.key = key.to_owned();
        candidate
    };
    let candidates = [
        keyed("linux-new", "deps-Linux-abc123def", HOUR_MS),
        keyed("linux-mid", "deps-Linux-0123456789ab", 2 * HOUR_MS),
        keyed("linux-old", "deps-Linux-fedcba98", 3 * HOUR_MS),
        keyed("mac-new", "deps-macOS-abc123def", 4 * HOUR_MS),
        keyed("mac-old", "deps-macOS-111222333", 5 * HOUR_MS),
        keyed("other", "tools-1", 6 * HOUR_MS),
        keyed("node18", "deps-node-18", 7 * HOUR_MS),
        keyed("node20", "deps-node-20", 8 * HOUR_MS),
    ];
    let policies = [Policy {
        keep_newest_per_version: Some(1),
        ..Policy::default()
    }];
    let doomed = plan(&candidates, &policies, NOW);
    assert_eq!(
        ids(&doomed),
        ["linux-mid", "linux-old", "mac-old"],
        "the newest of each family stays, in every family"
    );
}

#[test]
fn key_families_strip_run_specific_tails() {
    for (key, family) in [
        (
            "pnpm-cache-Linux-x64-123baa0095a0f3d1c5b7e9a2",
            "pnpm-cache-Linux-x64",
        ),
        ("deps-ubuntu-abc123def", "deps-ubuntu"),
        ("zr-canary-46235780074-1", "zr-canary"),
        ("cache-9f8b7c6d-1a2b-4c3d-8e4f-0123456789ab", "cache"),
        (
            "build-Linux-9f8b7c6d-1a2b-4c3d-8e4f-0123456789ab-7",
            "build-Linux",
        ),
        ("npm-Linux-x64", "npm-Linux-x64"),
        ("node-v20-Linux", "node-v20-Linux"),
        ("short-abcde", "short-abcde"),
        ("hash-abcdef", "hash"),
        ("plain", "plain"),
        ("", ""),
        ("12345678", "12345678"),
        ("a-12345678-deadbeef", "a"),
        ("go-mod--abc123def", "go-mod-"),
        ("-abc123def", ""),
        ("deps-node-18", "deps-node-18"),
        ("deps-node-20", "deps-node-20"),
        ("cache-3-11", "cache-3-11"),
        ("deps-ubuntu-20-04", "deps-ubuntu-20-04"),
        ("deps-ubuntu-22-04-46235780074", "deps-ubuntu-22-04"),
        ("deps-ubuntu-22-04-46235780074-2", "deps-ubuntu-22-04"),
        ("tools-1", "tools-1"),
        ("a-123456", "a-123456"),
        ("a-123456789", "a"),
    ] {
        assert_eq!(key_family(key), family, "{key}");
    }
}

#[test]
fn repo_cap_evicts_least_recently_used_down_to_ninety_percent() {
    let candidates = [
        candidate("lru", "1", "refs/heads/main", 40, 5 * HOUR_MS),
        candidate("mid", "1", "refs/heads/main", 40, 3 * HOUR_MS),
        candidate("mru", "1", "refs/heads/main", 40, HOUR_MS),
        candidate("elsewhere", "2", "refs/heads/main", 40, 9 * HOUR_MS),
    ];
    let policies = [Policy {
        repo_id: Some("1".to_owned()),
        max_bytes: Some(100),
        ..Policy::default()
    }];
    let doomed = plan(&candidates, &policies, NOW);
    // 120 > 100: evict until at most 90, which the oldest alone achieves (80).
    assert_eq!(ids(&doomed), ["lru"]);
    assert!(
        doomed
            .iter()
            .all(|&(_, reason)| reason == Reason::RepoMaxBytes)
    );
}

#[test]
fn a_cap_at_or_above_usage_deletes_nothing() {
    let candidates = [candidate("a", "1", "refs/heads/main", 100, HOUR_MS)];
    let policies = [Policy {
        repo_id: Some("1".to_owned()),
        max_bytes: Some(100),
        ..Policy::default()
    }];
    assert_eq!(plan(&candidates, &policies, NOW), vec![]);
}

#[test]
fn owner_cap_counts_all_the_owners_repositories() {
    let candidates = [
        candidate("a", "1", "refs/heads/main", 50, 5 * HOUR_MS),
        candidate("b", "2", "refs/heads/main", 50, 3 * HOUR_MS),
        candidate("c", "3", "refs/heads/main", 50, HOUR_MS),
    ];
    let policies = [Policy {
        owner_id: Some("7".to_owned()),
        max_bytes: Some(120),
        ..Policy::default()
    }];
    let doomed = plan(&candidates, &policies, NOW);
    assert_eq!(
        ids(&doomed),
        ["a"],
        "150 over the cap of 120 goes down to 100, below the 108 target"
    );
    assert!(
        doomed
            .iter()
            .all(|&(_, reason)| reason == Reason::OwnerMaxBytes)
    );
}

#[test]
fn the_global_cap_is_the_default_of_each_repository() {
    let candidates = [
        candidate("a1", "1", "refs/heads/main", 60, 5 * HOUR_MS),
        candidate("a2", "1", "refs/heads/main", 60, HOUR_MS),
        candidate("b", "2", "refs/heads/main", 60, 5 * HOUR_MS),
    ];
    let policies = [
        Policy {
            max_bytes: Some(100),
            ..Policy::default()
        },
        Policy {
            repo_id: Some("2".to_owned()),
            max_bytes: Some(1000),
            ..Policy::default()
        },
    ];
    let doomed = plan(&candidates, &policies, NOW);
    assert_eq!(ids(&doomed), ["a1"], "repo 2 has its own larger cap");
}

#[test]
fn the_most_specific_policy_wins_per_limit() {
    let candidates = [candidate("a", "1", "refs/heads/main", 1, 5 * DAY_MS)];
    let policies = [
        Policy {
            idle_ttl_days: Some(30),
            ..Policy::default()
        },
        Policy {
            owner_id: Some("7".to_owned()),
            idle_ttl_days: Some(10),
            ..Policy::default()
        },
        Policy {
            repo_id: Some("1".to_owned()),
            idle_ttl_days: Some(3),
            ..Policy::default()
        },
    ];
    assert_eq!(
        plan(&candidates, &policies, NOW).len(),
        1,
        "repo beats owner beats global"
    );

    let mut with_pair = policies.to_vec();
    with_pair.push(Policy {
        owner_id: Some("7".to_owned()),
        repo_id: Some("1".to_owned()),
        idle_ttl_days: Some(20),
        ..Policy::default()
    });
    assert_eq!(
        plan(&candidates, &with_pair, NOW),
        vec![],
        "owner and repository beat repository"
    );

    // A null limit falls through to the next policy.
    let fall_through = [
        Policy {
            idle_ttl_days: Some(3),
            ..Policy::default()
        },
        Policy {
            repo_id: Some("1".to_owned()),
            max_bytes: Some(1_000_000),
            ..Policy::default()
        },
    ];
    assert_eq!(plan(&candidates, &fall_through, NOW).len(), 1);
}

#[test]
fn an_entry_is_deleted_once_and_age_limits_come_before_caps() {
    let candidates = [
        candidate("stale", "1", "refs/heads/main", 90, 9 * DAY_MS),
        candidate("fresh", "1", "refs/heads/main", 90, HOUR_MS),
    ];
    let policies = [Policy {
        idle_ttl_days: Some(7),
        max_bytes: Some(100),
        ..Policy::default()
    }];
    let doomed = plan(&candidates, &policies, NOW);
    assert_eq!(
        doomed.len(),
        1,
        "the cap is met once the stale entry is gone"
    );
    assert_eq!(doomed[0].1, Reason::Idle);
}

#[test]
fn validation_rejects_duplicates_and_non_positive_limits() {
    let item = |owner: Option<&str>, max: Option<i64>| Policy {
        owner_id: owner.map(str::to_owned),
        max_bytes: max,
        ..Policy::default()
    };
    validate(&[item(None, Some(1)), item(Some("1"), None)]).unwrap();
    assert!(validate(&[item(None, None), item(None, None)]).is_err());
    assert!(validate(&[item(None, Some(0))]).is_err());
    assert!(validate(&[item(None, Some(-5))]).is_err());
}

#[test]
fn sharing_follows_the_most_specific_policy_and_defaults_to_off() {
    let policy = |owner: Option<&str>, repo: Option<&str>, share| Policy {
        owner_id: owner.map(str::to_owned),
        repo_id: repo.map(str::to_owned),
        share_across_repos: share,
        ..Policy::default()
    };
    assert_eq!(
        effective_share(&[], Some("7"), "1"),
        ShareMode::Off,
        "no policy"
    );
    let policies = [
        policy(None, None, Some(ShareMode::DefaultBranch)),
        policy(Some("7"), None, Some(ShareMode::All)),
        policy(Some("7"), Some("2"), Some(ShareMode::Off)),
        policy(None, Some("3"), Some(ShareMode::Off)),
        policy(Some("8"), None, None),
    ];
    for (owner, repo, expected, why) in [
        (Some("9"), "1", ShareMode::DefaultBranch, "global default"),
        (Some("7"), "1", ShareMode::All, "owner overrides global"),
        (
            Some("7"),
            "2",
            ShareMode::Off,
            "owner and repo is most specific",
        ),
        (Some("9"), "3", ShareMode::Off, "repo overrides global"),
        (Some("7"), "3", ShareMode::Off, "repo overrides owner"),
        (Some("8"), "1", ShareMode::DefaultBranch, "null inherits"),
        (
            None,
            "1",
            ShareMode::Off,
            "a token without an owner never shares",
        ),
    ] {
        assert_eq!(effective_share(&policies, owner, repo), expected, "{why}");
    }
}
