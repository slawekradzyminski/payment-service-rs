//! Bug mode end to end: the service with `APP_BUG_MODE=true`, over HTTP, against a real
//! PostgreSQL and the in-memory fake backend. Its own test binary, so the process-wide switch
//! stays out of the flow tests.

#![expect(
    clippy::cast_possible_wrap,
    clippy::zombie_processes,
    dead_code,
    unused_imports,
    reason = "the shared flow-test support code (a watcher process that outlives the test \
              binary on purpose, small casts), of which these tests use only part"
)]

#[path = "flows/support/mod.rs"]
mod support;

use serde_json::{Value, json};

use support::*;

async fn bug_app() -> TestApp {
    payment_service_rs::bugs::init(true);
    TestApp::with_env(&[("APP_BUG_MODE", "true")]).await
}

async fn post(t: &TestApp, body: &Value, key: &str) -> Response {
    let response = t
        .call(
            "POST",
            "/api/v1/payments",
            Some(&client("alice")),
            Some(body),
            &[("idempotency-key", key)],
        )
        .await;
    t.delivered().await;
    response
}

fn refund_event(id: u32, order: i64, amount: &str) -> Value {
    json!({
        "id": format!("00000000-0000-0000-0000-{id:012}"), "type": "card-refund.requested",
        "occurredAt": "2026-11-15T10:00:00Z", "orderId": order, "username": "alice",
        "data": {"requestId": format!("00000000-0000-0000-0001-{id:012}"), "orderId": order,
                 "amount": serde_json::from_str::<Value>(amount).unwrap(), "reason": "Customer refund"}
    })
}

async fn captured(t: &TestApp, order: i64, amount: &str) -> String {
    t.backend.order(order, "alice", amount);
    let response = t
        .pay(
            &client("alice"),
            order,
            VISA,
            &format!("key-captured-{order}"),
        )
        .await;
    assert_eq!(response.body["status"], "CAPTURED");
    response.body["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn bug_mode_b35() {
    let t = bug_app().await;
    t.backend.order(1, "alice", "10.00");
    // The clock starts on 2026-11-15.
    let mut body = card_body(1, VISA);
    body["card"]["expiryMonth"] = json!(11);
    body["card"]["expiryYear"] = json!(2026);
    let response = post(&t, &body, "key-bug-b35").await;
    assert_eq!(
        (response.status.as_u16(), response.body),
        (400, json!({"message": "Card has expired"}))
    );
}

#[tokio::test]
async fn bug_mode_b36() {
    let t = bug_app().await;
    t.backend.order(1, "alice", "10.00");
    let mut body = card_body(1, "3782 822463 10005");
    body["card"]["cvc"] = json!("1234");
    let response = post(&t, &body, "key-bug-b36").await;
    assert_eq!(response.status, 400, "{}", response.text);
    assert!(response.text.contains("CVC must be 3 or 4 digits"));
}

#[tokio::test]
async fn bug_mode_b37() {
    let t = bug_app().await;
    t.backend.order(1, "alice", "10.00");
    let response = t
        .pay(&client("alice"), 1, INSUFFICIENT, "key-bug-b37")
        .await;
    assert_eq!(response.body["status"], "CAPTURED", "{}", response.text);
    assert_eq!(t.backend.order_state(1).status, "PAID");
}

#[tokio::test]
async fn bug_mode_b38() {
    let t = bug_app().await;
    t.backend.order(1, "alice", "10.00");
    let challenged = t.pay(&client("alice"), 1, THREE_DS, "key-bug-b38").await;
    assert_eq!(challenged.body["status"], "REQUIRES_ACTION");
    let id = challenged.body["id"].as_str().unwrap();
    let answered = t.three_ds(&client("alice"), id, "000000").await;
    assert_eq!(answered.body["status"], "CAPTURED", "{}", answered.text);
    assert_eq!(t.backend.order_state(1).status, "PAID");
}

#[tokio::test]
async fn bug_mode_b39() {
    let t = bug_app().await;
    let id = captured(&t, 1, "25.98").await;
    t.backend.publish(refund_event(1, 1, "25.98"));
    assert_eq!(t.poll().await, 1);
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await
        .body;
    assert_eq!(read["status"], "PARTIALLY_REFUNDED");
    assert_eq!(read["refundedAmount"].to_string(), "25.98");
}

#[tokio::test]
async fn bug_mode_b40() {
    let t = bug_app().await;
    let id = captured(&t, 1, "25.98").await;
    t.backend.publish(refund_event(1, 1, "12.99"));
    assert_eq!(t.poll().await, 1);
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await
        .body;
    assert_eq!(read["refundedAmount"].to_string(), "12.00");
    assert_eq!(
        t.scalar_i64("SELECT (amount * 100)::bigint FROM refunds")
            .await,
        1200
    );
}
