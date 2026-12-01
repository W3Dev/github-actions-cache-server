use super::*;

fn vars(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|&(key, value)| (key.to_owned(), value.to_owned()))
        .collect()
}

#[test]
fn defaults_keep_upstream_behaviour() {
    let config = W3Config::from_set(&vars(&[])).unwrap();
    assert_eq!(config, W3Config::default(), "defaults");
    assert!(!config.require_owner_allowlist, "allowlist is off");
    assert_eq!(config.events_retention_days, 30, "30 days of events");
}

#[test]
fn parses_owner_ids_and_flags() {
    let config = W3Config::from_set(&vars(&[
        ("ALLOWED_OWNER_IDS", " 174719341, 42 ,,"),
        ("REQUIRE_OWNER_ALLOWLIST", "TRUE"),
        ("EVENTS_RETENTION_DAYS", "7"),
        ("EVENT_QUEUE_CAPACITY", "0"),
    ]))
    .unwrap();
    assert_eq!(
        config
            .allowed_owner_ids
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["174719341", "42"],
        "ids are trimmed and sorted"
    );
    assert!(config.require_owner_allowlist, "flag is case-insensitive");
    assert_eq!(config.events_retention_days, 7, "retention");
    assert_eq!(
        config.event_queue_capacity, 1,
        "the queue holds at least one event"
    );
}

#[test]
fn rejects_malformed_values() {
    for (name, value) in [
        ("ALLOWED_OWNER_IDS", "W3DevTech"),
        ("ALLOWED_OWNER_IDS", "1,x"),
        ("REQUIRE_OWNER_ALLOWLIST", "yes"),
        ("EVENTS_RETENTION_DAYS", "-1"),
        ("EVENTS_RETENTION_DAYS", "many"),
    ] {
        assert!(
            W3Config::from_set(&vars(&[(name, value)])).is_err(),
            "{name}={value} is rejected"
        );
    }
}

#[test]
fn turbo_is_off_by_default_and_needs_a_key_to_turn_on() {
    let config = W3Config::from_set(&vars(&[])).unwrap();
    assert!(!config.turbo_enabled, "off by default");
    assert_eq!(config.turbo_max_artifact_bytes, 2 * 1024 * 1024 * 1024);
    assert!(config.turbo_token_secret.is_none(), "no key");

    let enabled = W3Config::from_set(&vars(&[("TURBO_ENABLED", "true")]));
    assert!(enabled.is_err(), "enabled without a key is refused");

    let key = "k".repeat(32);
    let enabled_config = W3Config::from_set(&vars(&[
        ("TURBO_ENABLED", "true"),
        ("TURBO_TOKEN_SECRET", &key),
        ("TURBO_TOKEN_SECRET_PREVIOUS", &"p".repeat(40)),
        ("TURBO_MAX_ARTIFACT_BYTES", "1000"),
    ]))
    .unwrap();
    assert!(enabled_config.turbo_enabled, "on");
    assert!(
        enabled_config.turbo_token_secret_previous.is_some(),
        "previous key"
    );
    assert_eq!(enabled_config.turbo_max_artifact_bytes, 1000);
}

#[test]
fn a_short_turbo_key_is_refused_and_keys_are_not_printed() {
    let short = W3Config::from_set(&vars(&[("TURBO_TOKEN_SECRET", "short")]));
    assert!(short.is_err(), "too short");
    let key = "s".repeat(40);
    let config = W3Config::from_set(&vars(&[("TURBO_TOKEN_SECRET", &key)])).unwrap();
    assert!(!format!("{config:?}").contains(&key), "debug redacts keys");
}
