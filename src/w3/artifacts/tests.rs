use super::*;

const NOW: i64 = 1_700_000_000_000;

#[test]
fn an_expiry_is_capped_by_the_retention_and_defaults_to_it() {
    let cap = NOW + 30 * DAY_MS;
    assert_eq!(expires_at(None, NOW, 30), cap, "no request");
    assert_eq!(
        expires_at(Some(NOW + DAY_MS), NOW, 30),
        NOW + DAY_MS,
        "sooner"
    );
    assert_eq!(
        expires_at(Some(NOW + 90 * DAY_MS), NOW, 30),
        cap,
        "later is capped"
    );
    assert_eq!(
        expires_at(Some(NOW - 1), NOW, 30),
        cap,
        "the past is no request"
    );
    assert_eq!(
        expires_at(Some(i64::MAX), i64::MAX - 1, 30),
        i64::MAX,
        "no overflow"
    );
}

#[test]
fn the_key_depends_on_every_part_and_is_unambiguous() {
    let base = key_hash("1", "run", "name");
    assert_eq!(base, key_hash("1", "run", "name"), "stable");
    for other in [
        key_hash("2", "run", "name"),
        key_hash("1", "run2", "name"),
        key_hash("1", "run", "name2"),
        key_hash("1", "runname", ""),
    ] {
        assert_ne!(base, other);
    }
}

#[test]
fn timestamps_round_trip_through_rfc_3339() {
    assert_eq!(parse_timestamp("2023-11-14T22:13:20Z"), Some(NOW));
    assert_eq!(
        parse_timestamp("2023-11-14T22:13:20.500+00:00"),
        Some(NOW + 500)
    );
    assert_eq!(parse_timestamp("yesterday"), None);
    assert_eq!(format_timestamp(NOW + 500), "2023-11-14T22:13:20.500Z");
}
