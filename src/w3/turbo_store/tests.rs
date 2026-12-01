use super::*;

fn policy(owner: Option<&str>, repo: Option<&str>) -> Policy {
    Policy {
        owner_id: owner.map(str::to_owned),
        repo_id: repo.map(str::to_owned),
        ..Policy::default()
    }
}

#[test]
fn defaults_apply_without_policies() {
    let found = limits(&[], "1");
    assert_eq!(found.max_bytes, DEFAULT_OWNER_BYTES);
    assert_eq!(found.idle_ttl_days, 14);
    assert_eq!(found.untrusted_ttl_days, 3);
}

#[test]
fn an_owner_policy_beats_the_global_one_per_field() {
    let global = Policy {
        turbo_max_bytes: Some(100),
        turbo_idle_ttl_days: Some(7),
        ..policy(None, None)
    };
    let owner = Policy {
        turbo_max_bytes: Some(50),
        ..policy(Some("1"), None)
    };
    let found = limits(&[global.clone(), owner.clone()], "1");
    assert_eq!(found.max_bytes, 50, "the owner's cap");
    assert_eq!(
        found.idle_ttl_days, 7,
        "falls through to the global lifetime"
    );
    assert_eq!(
        limits(&[global, owner], "2").max_bytes,
        100,
        "another owner"
    );
}

#[test]
fn repository_policies_do_not_apply_to_turbo() {
    let scoped = Policy {
        turbo_max_bytes: Some(1),
        ..policy(Some("1"), Some("42"))
    };
    assert_eq!(limits(&[scoped], "1").max_bytes, DEFAULT_OWNER_BYTES);
}

#[test]
fn untrusted_entries_expire_no_later_than_trusted_ones() {
    let found = Limits {
        max_bytes: 1,
        idle_ttl_days: 14,
        untrusted_ttl_days: 3,
    };
    let now = 100 * DAY_MS;
    assert_eq!(found.trusted_cutoff(now), 86 * DAY_MS);
    assert_eq!(found.untrusted_cutoff(now), 97 * DAY_MS);
    let short = Limits {
        idle_ttl_days: 2,
        ..found
    };
    assert_eq!(
        short.untrusted_cutoff(now),
        98 * DAY_MS,
        "never longer than idle"
    );
}
