//! Access tokens (Java `JwtTokenValidatorTest`, `JwtTokenFilterTest`).

use chrono::Utc;
use serde_json::json;

use crate::support::*;

async fn admin_list(t: &TestApp, token: &str) -> Response {
    t.get("/api/v1/admin/payments", token).await
}

#[tokio::test]
async fn a_backend_token_authenticates_with_its_roles() {
    let t = TestApp::new().await;
    assert_eq!(admin_list(&t, &admin()).await.status, 200);
    assert_eq!(admin_list(&t, &client("alice")).await.status, 403);
    let strings = sign(
        include_str!("support/test-key.pem"),
        KID,
        &json!({"sub": "admin", "auth": ["ROLE_ADMIN", "NOT_A_ROLE"], "exp": Utc::now().timestamp() + 60}),
    );
    assert_eq!(
        admin_list(&t, &strings).await.status,
        200,
        "plain string roles"
    );
}

#[tokio::test]
async fn missing_and_invalid_tokens_are_401() {
    let t = TestApp::new().await;
    let missing = t
        .call("GET", "/api/v1/admin/payments", None, None, &[])
        .await;
    assert_eq!(
        (missing.status.as_u16(), missing.body.clone()),
        (401, json!({"message": "Unauthorized"}))
    );
    let invalid = json!({"message": "Invalid or expired token"});
    let key = include_str!("support/test-key.pem");
    let now = Utc::now().timestamp();
    for token in [
        format!("{}x", admin()),
        "not.a.token".to_owned(),
        String::new(),
        hmac_token(),
        unsigned_token(),
        sign_with_other_key(
            KID,
            &json!({"sub": "admin", "auth": ["ROLE_ADMIN"], "exp": now + 60}),
        ),
        sign(
            key,
            KID,
            &json!({"sub": "admin", "auth": ["ROLE_ADMIN"], "exp": now - 5}),
        ),
        sign(
            key,
            KID,
            &json!({"sub": "admin", "auth": ["ROLE_ADMIN"], "exp": now + 60, "nbf": now + 600}),
        ),
        // No exp: a token that would never expire.
        sign(key, KID, &json!({"sub": "admin", "auth": ["ROLE_ADMIN"]})),
        sign(key, KID, &json!({"auth": ["ROLE_ADMIN"], "exp": now + 60})),
        sign(
            key,
            KID,
            &json!({"sub": " ", "auth": ["ROLE_ADMIN"], "exp": now + 60}),
        ),
        sign(key, KID, &json!({"sub": "admin", "exp": now + 60})),
        sign(
            key,
            KID,
            &json!({"sub": "admin", "auth": [], "exp": now + 60}),
        ),
        sign(
            key,
            KID,
            &json!({"sub": "admin", "auth": ["NOT_A_ROLE"], "exp": now + 60}),
        ),
        sign(
            key,
            "unknown-kid",
            &json!({"sub": "admin", "auth": ["ROLE_ADMIN"], "exp": now + 60}),
        ),
    ] {
        let response = admin_list(&t, &token).await;
        assert_eq!(
            (response.status.as_u16(), response.body.clone()),
            (401, invalid.clone()),
            "{token}"
        );
    }
}

#[tokio::test]
async fn an_invalid_token_is_rejected_even_on_public_paths() {
    let t = TestApp::new().await;
    let response = t
        .call("GET", "/actuator/health", Some("garbage"), None, &[])
        .await;
    assert_eq!(response.status, 401);
    assert_eq!(
        t.call("GET", "/actuator/health", None, None, &[])
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn a_rotated_backend_key_is_fetched_on_first_use_and_unknown_kids_are_throttled() {
    let t = TestApp::with_env(&[("JWT_JWKS_REFRESH_INTERVAL", "10s")]).await;
    assert_eq!(admin_list(&t, &admin()).await.status, 200);
    let jwks_calls = || {
        t.backend
            .calls()
            .iter()
            .filter(|c| c.path == "/internal/v1/jwks.json")
            .count()
    };
    assert_eq!(jwks_calls(), 1);
    for _ in 0..5 {
        let forged = sign(
            include_str!("support/test-key.pem"),
            "forged",
            &json!({"sub": "admin", "auth": ["ROLE_ADMIN"], "exp": Utc::now().timestamp() + 60}),
        );
        assert_eq!(admin_list(&t, &forged).await.status, 401);
    }
    assert_eq!(
        jwks_calls(),
        1,
        "within the refresh interval nothing is refetched"
    );
    // Within the interval a rotated key is not visible yet...
    let mut keys = jwks();
    keys["keys"][0]["kid"] = json!("rotated");
    t.backend.set_jwks(keys);
    let rotated = sign(
        include_str!("support/test-key.pem"),
        "rotated",
        &json!({"sub": "admin", "auth": ["ROLE_ADMIN"], "exp": Utc::now().timestamp() + 60}),
    );
    assert_eq!(admin_list(&t, &rotated).await.status, 401);
}

#[tokio::test]
async fn a_failed_key_fetch_is_retried_by_the_next_request() {
    let t = TestApp::with_env(&[("JWT_JWKS_REFRESH_INTERVAL", "10m")]).await;
    t.backend.set_jwks_down(true);
    assert_eq!(admin_list(&t, &admin()).await.status, 503);
    t.backend.set_jwks_down(false);
    assert_eq!(
        admin_list(&t, &admin()).await.status,
        200,
        "the failed fetch does not count as a refresh"
    );
}

#[tokio::test]
async fn concurrent_first_requests_all_wait_for_the_one_refetch() {
    let t = std::sync::Arc::new(TestApp::new().await);
    let calls = futures_util::future::join_all((0..8).map(|_| {
        let t = t.clone();
        async move { admin_list(&t, &admin()).await.status.as_u16() }
    }))
    .await;
    assert!(calls.iter().all(|s| *s == 200), "{calls:?}");
    assert_eq!(
        t.backend
            .calls()
            .iter()
            .filter(|c| c.path == "/internal/v1/jwks.json")
            .count(),
        1
    );
}
