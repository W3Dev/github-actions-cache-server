use serde_json::json;

use super::*;

#[test]
fn claims_of_any_json_type_become_text_or_nothing() {
    let context = TokenContext::from_claims(
        Some(&json!(174_719_341)),
        Some("42"),
        Some(&json!("9001")),
        Some(&json!({ "nested": true })),
        Some(&json!("x".repeat(65))),
    );
    assert_eq!(
        context.owner_id.as_deref(),
        Some("174719341"),
        "numbers are text"
    );
    assert_eq!(context.repo_id.as_deref(), Some("42"), "repository id");
    assert_eq!(context.run_id.as_deref(), Some("9001"), "strings are kept");
    assert_eq!(context.job_id, None, "an object is dropped");
    assert_eq!(context.runner_id, None, "an overlong id is dropped");
}

#[test]
fn only_verified_rejections_carry_an_identity() {
    let context = TokenContext::from_claims(Some(&json!("7")), Some("1"), None, None, None);
    let known = Rejection::known(Unauthorized("owner not allowed"), context);
    assert_eq!(
        known.event().owner_id.as_deref(),
        Some("7"),
        "owner is attributed"
    );
    let unknown = Rejection::unknown(Unauthorized("Invalid token"));
    assert_eq!(unknown.event().owner_id, None, "nothing is attributed");
    assert_eq!(unknown.event().kind, EventKind::AuthRejected, "kind");
}
