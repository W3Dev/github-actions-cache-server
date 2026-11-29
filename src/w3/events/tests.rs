use super::*;

#[test]
fn kinds_round_trip_through_their_names() {
    for kind in EventKind::ALL {
        assert_eq!(EventKind::parse(kind.as_str()), Some(kind), "{kind:?}");
    }
    assert_eq!(
        EventKind::parse("lookup"),
        None,
        "unknown kinds are rejected"
    );
}

#[test]
fn clipping_never_splits_a_character() {
    assert_eq!(clip("abcdef".to_owned(), 3), "abc", "cut to size");
    assert_eq!(clip("ab".to_owned(), 3), "ab", "short is kept");
    // Each of these characters takes two bytes.
    assert_eq!(clip("\u{e9}\u{e9}".to_owned(), 3), "\u{e9}", "boundary");
}
