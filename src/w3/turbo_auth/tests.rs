use jsonwebtoken::{EncodingKey, Header};
use serde_json::{Value, json};

use super::*;

fn secret(byte: char) -> Secret {
    Secret::new(byte.to_string().repeat(32))
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn claims() -> Value {
    json!({
        "iss": ISSUER,
        "aud": AUDIENCE,
        "own": "174719341",
        "mode": "rw",
        "ep": 3,
        "exp": now().saturating_add(3600),
    })
}

fn mint_with(claims: &Value, key: &Secret, kid: Option<&str>, algorithm: Algorithm) -> String {
    let mut header = Header::new(algorithm);
    header.kid = kid.map(str::to_owned);
    jsonwebtoken::encode(&header, claims, &EncodingKey::from_secret(key.expose())).unwrap()
}

fn mint(claims: &Value, key: &Secret) -> String {
    mint_with(claims, key, None, Algorithm::HS256)
}

fn verifier() -> TurboVerifier {
    TurboVerifier::new(Some(&secret('a')), Some(&secret('b')))
}

#[test]
fn a_valid_token_yields_its_claims() {
    let mut body = claims();
    body["repo"] = json!(42);
    body["lease"] = json!("lease-1");
    body["run"] = json!("9001");
    let token = verifier().verify(&mint(&body, &secret('a'))).unwrap();
    assert_eq!(token.owner_id, "174719341");
    assert_eq!(token.mode, Mode::Rw);
    assert_eq!(token.epoch, 3);
    assert_eq!(token.repo_id.as_deref(), Some("42"), "numeric repo");
    assert_eq!(token.lease.as_deref(), Some("lease-1"));
    assert_eq!(token.run_id.as_deref(), Some("9001"));
}

#[test]
fn optional_claims_may_be_absent_and_a_numeric_owner_is_accepted() {
    let mut body = claims();
    body["own"] = json!(174_719_341);
    body["mode"] = json!("ro");
    let token = verifier().verify(&mint(&body, &secret('a'))).unwrap();
    assert_eq!(token.owner_id, "174719341");
    assert_eq!(token.mode, Mode::Ro);
    assert_eq!(
        (token.repo_id, token.lease, token.run_id),
        (None, None, None)
    );
}

#[test]
fn owner_and_epoch_are_accepted_as_claim_names() {
    let mut body = claims();
    let object = body.as_object_mut().unwrap();
    let owner = object.remove("own").unwrap();
    let epoch = object.remove("ep").unwrap();
    object.insert("owner".to_owned(), owner);
    object.insert("epoch".to_owned(), epoch);
    let token = verifier().verify(&mint(&body, &secret('a'))).unwrap();
    assert_eq!((token.owner_id.as_str(), token.epoch), ("174719341", 3));
}

#[test]
fn a_wrong_signature_is_invalid() {
    let token = mint(&claims(), &secret('z'));
    assert_eq!(verifier().verify(&token), Err(TokenError::Invalid));
}

#[test]
fn an_expired_token_is_expired() {
    let mut body = claims();
    body["exp"] = json!(now().saturating_sub(3600));
    assert_eq!(
        verifier().verify(&mint(&body, &secret('a'))),
        Err(TokenError::Expired)
    );
}

#[test]
fn issuer_audience_and_claim_shape_are_enforced() {
    for (name, change) in [
        ("issuer", ("iss", json!("someone"))),
        ("audience", ("aud", json!("other"))),
        ("mode", ("mode", json!("admin"))),
        ("owner not numeric", ("own", json!("acme"))),
        ("owner empty", ("own", json!(""))),
    ] {
        let mut body = claims();
        body[change.0] = change.1;
        assert_eq!(
            verifier().verify(&mint(&body, &secret('a'))),
            Err(TokenError::Invalid),
            "{name}"
        );
    }
    for missing in ["iss", "aud", "exp", "own", "mode", "ep"] {
        let mut body = claims();
        body.as_object_mut().unwrap().remove(missing);
        assert_eq!(
            verifier().verify(&mint(&body, &secret('a'))),
            Err(TokenError::Invalid),
            "missing {missing}"
        );
    }
}

#[test]
fn only_hs256_is_accepted() {
    let token = mint_with(&claims(), &secret('a'), None, Algorithm::HS512);
    assert_eq!(verifier().verify(&token), Err(TokenError::Invalid));
    // "alg": "none" tokens are not even decodable as JWTs here.
    let unsigned = "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.e30.";
    assert_eq!(verifier().verify(unsigned), Err(TokenError::Invalid));
    assert_eq!(verifier().verify("garbage"), Err(TokenError::Invalid));
}

#[test]
fn the_previous_key_still_verifies_during_a_rotation() {
    let old = mint(&claims(), &secret('b'));
    assert!(verifier().verify(&old).is_ok(), "no kid: both keys tried");
    let rotated = TurboVerifier::new(Some(&secret('c')), Some(&secret('a')));
    assert!(
        rotated.verify(&mint(&claims(), &secret('a'))).is_ok(),
        "previous"
    );
    let finished = TurboVerifier::new(Some(&secret('c')), None);
    assert_eq!(
        finished.verify(&mint(&claims(), &secret('a'))),
        Err(TokenError::Invalid),
        "after the overlap the old key is dead"
    );
}

#[test]
fn kid_selects_the_key() {
    let current = mint_with(&claims(), &secret('a'), Some("current"), Algorithm::HS256);
    let previous = mint_with(&claims(), &secret('b'), Some("previous"), Algorithm::HS256);
    assert!(verifier().verify(&current).is_ok(), "current");
    assert!(verifier().verify(&previous).is_ok(), "previous");
    let mislabeled = mint_with(&claims(), &secret('b'), Some("current"), Algorithm::HS256);
    assert_eq!(
        verifier().verify(&mislabeled),
        Err(TokenError::Invalid),
        "kid current does not fall back to previous"
    );
    let other = mint_with(&claims(), &secret('b'), Some("other"), Algorithm::HS256);
    assert!(
        verifier().verify(&other).is_ok(),
        "another kid is the previous key"
    );
    let unknown = mint_with(&claims(), &secret('a'), Some("other"), Algorithm::HS256);
    assert_eq!(
        verifier().verify(&unknown),
        Err(TokenError::Invalid),
        "another kid does not reach the current key"
    );
}

#[test]
fn without_a_key_nothing_verifies() {
    let none = TurboVerifier::new(None, None);
    assert_eq!(
        none.verify(&mint(&claims(), &secret('a'))),
        Err(TokenError::NoKey)
    );
}

#[test]
fn the_bearer_token_is_read_from_the_header() {
    let mut headers = HeaderMap::new();
    assert_eq!(bearer(&headers), Err(TokenError::Missing));
    headers.insert(AUTHORIZATION, "Basic abc".parse().unwrap());
    assert_eq!(bearer(&headers), Err(TokenError::Invalid));
    headers.insert(AUTHORIZATION, "Bearer ".parse().unwrap());
    assert_eq!(bearer(&headers), Err(TokenError::Invalid));
    headers.insert(AUTHORIZATION, "bearer abc.def".parse().unwrap());
    assert_eq!(bearer(&headers), Ok("abc.def"));
}
