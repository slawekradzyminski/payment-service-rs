//! Spring-compatible HTTP details: error bodies, actuator, OpenAPI and security headers (Java
//! `OpenApiDocumentationTest` and the parity check's findings).

use axum::body::Body;
use axum::http::Request;
use serde_json::json;

use crate::support::*;

#[tokio::test]
async fn unknown_paths_are_401_anonymously_and_spring_404_when_authenticated() {
    let t = TestApp::new().await;
    assert_eq!(t.call("GET", "/nope", None, None, &[]).await.status, 401);
    let not_found = t.get("/nope", &client("alice")).await;
    assert_eq!(not_found.status, 404);
    assert_eq!(not_found.body["status"], 404);
    assert_eq!(not_found.body["error"], "Not Found");
    assert_eq!(not_found.body["path"], "/nope");
    assert!(not_found.body["timestamp"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        t.call(
            "POST",
            "/internal/v1/payments/refunds",
            None,
            Some(&json!({})),
            &[]
        )
        .await
        .status,
        401
    );
}

#[tokio::test]
async fn a_wrong_method_is_405_with_allow_and_a_wrong_content_type_is_415() {
    let t = TestApp::new().await;
    let wrong = t
        .call(
            "DELETE",
            "/api/v1/payments/abc",
            Some(&client("alice")),
            None,
            &[],
        )
        .await;
    assert_eq!(wrong.status, 405, "{:?} {}", wrong.headers, wrong.text);
    assert_eq!(wrong.header("allow"), Some("GET"));
    assert_eq!(wrong.body["error"], "Method Not Allowed");
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/payments")
        .header("authorization", format!("Bearer {}", client("alice")))
        .header("content-type", "text/plain")
        .body(Body::from("x"))
        .unwrap();
    let unsupported = t.send(request).await;
    assert_eq!(unsupported.status, 415);
    assert_eq!(
        unsupported.header("accept"),
        Some("application/json, application/yaml, application/*+json")
    );
    let empty = t
        .call(
            "POST",
            "/api/v1/payments",
            Some(&client("alice")),
            None,
            &[],
        )
        .await;
    assert_eq!(
        (empty.status.as_u16(), empty.body.clone()),
        (400, json!({"message": "Malformed JSON request"}))
    );
}

#[tokio::test]
async fn health_shows_the_probe_groups_and_the_probes_are_up() {
    let t = TestApp::new().await;
    let health = t.call("GET", "/actuator/health", None, None, &[]).await;
    assert_eq!(
        health.text,
        r#"{"groups":["liveness","readiness"],"status":"UP"}"#
    );
    assert_eq!(
        health.header("content-type"),
        Some("application/vnd.spring-boot.actuator.v3+json")
    );
    let json = t
        .call(
            "GET",
            "/actuator/health",
            None,
            None,
            &[("accept", "application/json")],
        )
        .await;
    assert_eq!(json.header("content-type"), Some("application/json"));
    for probe in ["liveness", "readiness"] {
        assert_eq!(
            t.call("GET", &format!("/actuator/health/{probe}"), None, None, &[])
                .await
                .text,
            r#"{"status":"UP"}"#
        );
    }
    assert_eq!(
        t.call("GET", "/actuator/health/db", None, None, &[])
            .await
            .status,
        404
    );
    assert_eq!(
        t.call("GET", "/actuator/info", None, None, &[])
            .await
            .status,
        401
    );
    let links = t.get("/actuator", &client("alice")).await;
    assert_eq!(
        links.body["_links"]["health"]["href"],
        "http://localhost:4004/actuator/health"
    );
}

#[tokio::test]
async fn health_is_down_without_the_database() {
    let t = TestApp::new().await;
    t.pool.close().await;
    let health = t.call("GET", "/actuator/health", None, None, &[]).await;
    assert_eq!(health.status, 503);
    assert_eq!(
        health.text,
        r#"{"groups":["liveness","readiness"],"status":"DOWN"}"#
    );
}

#[tokio::test]
async fn the_api_docs_are_public_and_follow_the_forwarded_headers() {
    let t = TestApp::new().await;
    let docs = t
        .call(
            "GET",
            "/v3/api-docs",
            None,
            None,
            &[
                ("host", "awesome.byst.re"),
                ("x-forwarded-proto", "https"),
                ("x-forwarded-port", "443"),
            ],
        )
        .await;
    assert_eq!(docs.status, 200);
    assert_eq!(docs.body["servers"][0]["url"], "https://awesome.byst.re");
    assert!(docs.body["paths"]["/api/v1/payments/{id}/3ds"].is_object());
    assert!(!docs.text.contains("/internal/"));
    let yaml = t.call("GET", "/v3/api-docs.yaml", None, None, &[]).await;
    assert!(yaml.text.starts_with("openapi: 3.1.0"));
    let metrics = t.call("GET", "/actuator/prometheus", None, None, &[]).await;
    assert!(metrics.text.contains("# TYPE payment_outbox_pending gauge"));
}

#[tokio::test]
async fn every_response_carries_spring_securitys_headers() {
    let t = TestApp::new().await;
    for response in [
        t.call("GET", "/actuator/health", None, None, &[]).await,
        t.call("GET", "/api/v1/admin/payments", None, None, &[])
            .await,
    ] {
        assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(response.header("x-frame-options"), Some("DENY"));
        assert_eq!(
            response.header("cache-control"),
            Some("no-cache, no-store, max-age=0, must-revalidate")
        );
        assert_eq!(response.header("x-xss-protection"), Some("0"));
    }
}
