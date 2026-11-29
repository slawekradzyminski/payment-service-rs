//! Correlation ids across hops and persisted hand-offs (Java `CorrelationFlowTest`).

use chrono::TimeDelta;
use serde_json::json;

use crate::support::*;

const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const CALLER_SPAN: &str = "00f067aa0ba902b7";

fn caller() -> String {
    format!("00-{TRACE}-{CALLER_SPAN}-01")
}

fn child_of_trace(traceparent: Option<&str>) -> bool {
    traceparent.is_some_and(|tp| {
        tp.starts_with(&format!("00-{TRACE}-"))
            && tp.ends_with("-01")
            && !tp.contains(CALLER_SPAN)
            && tp.len() == 55
    })
}

#[tokio::test]
async fn a_valid_request_id_is_answered_and_an_invalid_one_is_replaced() {
    let t = TestApp::new().await;
    let kept = t
        .call(
            "GET",
            "/actuator/health",
            None,
            None,
            &[("x-request-id", "my-req.1_x")],
        )
        .await;
    assert_eq!(kept.header("x-request-id"), Some("my-req.1_x"));
    let replaced = t
        .call(
            "GET",
            "/actuator/health",
            None,
            None,
            &[("x-request-id", "bad id;x")],
        )
        .await;
    let generated = replaced.header("x-request-id").unwrap();
    assert_eq!(generated.len(), 36);
    assert!(uuid::Uuid::parse_str(generated).is_ok());
}

#[tokio::test]
async fn rejected_requests_carry_the_request_id_too() {
    let t = TestApp::new().await;
    let unauthorized = t
        .call(
            "GET",
            "/api/v1/admin/payments",
            None,
            None,
            &[("x-request-id", "rejected-1")],
        )
        .await;
    assert_eq!(
        (
            unauthorized.status.as_u16(),
            unauthorized.header("x-request-id")
        ),
        (401, Some("rejected-1"))
    );
    let forbidden = t
        .call(
            "GET",
            "/api/v1/admin/payments",
            Some(&client("a")),
            None,
            &[("x-request-id", "rejected-2")],
        )
        .await;
    assert_eq!(
        (forbidden.status.as_u16(), forbidden.header("x-request-id")),
        (403, Some("rejected-2"))
    );
}

#[tokio::test]
async fn a_payment_keeps_the_ids_of_its_request_and_the_notification_carries_them() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let tp = caller();
    t.pay_with(
        &client("alice"),
        1,
        VISA,
        "key-corr-1",
        &[("x-request-id", "pay-req-1"), ("traceparent", tp.as_str())],
    )
    .await;
    let lookup = t
        .backend
        .calls()
        .into_iter()
        .find(|c| c.path == "/internal/v1/orders/1")
        .unwrap();
    assert_eq!(lookup.request_id.as_deref(), Some("pay-req-1"));
    assert!(
        child_of_trace(lookup.traceparent.as_deref()),
        "{:?}",
        lookup.traceparent
    );
    let result = &t.backend.results()[0];
    assert_eq!(result.request_id.as_deref(), Some("pay-req-1"));
    assert!(child_of_trace(result.traceparent.as_deref()));
    let stored: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT correlation_request_id, traceparent FROM payments")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(stored.0.as_deref(), Some("pay-req-1"));
    assert!(child_of_trace(stored.1.as_deref()));
    let outbox: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT correlation_request_id, traceparent FROM payment_outbox")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(outbox, stored);
}

#[tokio::test]
async fn without_incoming_ids_the_payment_gets_generated_ones() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let response = t.pay(&client("alice"), 1, VISA, "key-corr-gen").await;
    let generated = response.header("x-request-id").unwrap().to_owned();
    let stored: (Option<String>, Option<String>) =
        sqlx::query_as("SELECT correlation_request_id, traceparent FROM payments")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(stored.0.as_deref(), Some(generated.as_str()));
    assert!(payment_service_rs::correlation::parse_traceparent(stored.1.as_deref()).is_some());
}

#[tokio::test]
async fn settlement_and_retries_send_the_ids_of_the_request_that_created_the_payment() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.backend.fail_results(503, "down", 1);
    let tp = caller();
    t.pay_with(
        &client("alice"),
        1,
        SETTLES,
        "key-corr-async",
        &[("x-request-id", "async-req"), ("traceparent", tp.as_str())],
    )
    .await;
    t.advance(TimeDelta::seconds(10));
    t.settle().await;
    t.advance(TimeDelta::seconds(30));
    t.retry().await;
    let results = t.backend.results();
    assert_eq!(results.len(), 2);
    for result in results {
        assert_eq!(result.request_id.as_deref(), Some("async-req"));
        assert!(child_of_trace(result.traceparent.as_deref()));
    }
}

#[tokio::test]
async fn the_three_ds_result_is_sent_with_the_ids_of_the_request_that_created_the_payment() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let tp = caller();
    let created = t
        .pay_with(
            &client("alice"),
            1,
            THREE_DS,
            "key-corr-3ds",
            &[("x-request-id", "create-req"), ("traceparent", tp.as_str())],
        )
        .await;
    let id = created.body["id"].as_str().unwrap();
    t.call(
        "POST",
        &format!("/api/v1/payments/{id}/3ds"),
        Some(&client("alice")),
        Some(&json!({"code": "123456"})),
        &[("x-request-id", "answer-req")],
    )
    .await;
    t.delivered().await;
    assert_eq!(
        t.backend.results()[0].request_id.as_deref(),
        Some("create-req")
    );
}

#[tokio::test]
async fn a_card_refund_keeps_the_ids_of_the_backend_request_and_invalid_ids_are_not_used() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.pay(&client("alice"), 1, VISA, "key-corr-refund").await;
    let request = |n: u32| format!("00000000-0000-0000-0000-{n:012}");
    t.backend.publish(json!({"id": request(1), "type": "card-refund.requested", "orderId": 1, "requestId": "cancel-1", "traceId": "0af7651916cd43dd8448eb211c80319c", "spanId": "b7ad6b7169203331", "data": {"requestId": request(101), "orderId": 1, "amount": 1}}));
    t.backend.publish(json!({"id": request(2), "type": "card-refund.requested", "orderId": 1, "requestId": "bad id;", "traceId": "NOT-HEX", "data": {"requestId": request(102), "orderId": 1, "amount": 1}}));
    t.poll().await;
    let rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT correlation_request_id, trace_id FROM refunds ORDER BY created_at, request_id",
    )
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(
        rows[0],
        (
            Some("cancel-1".into()),
            Some("0af7651916cd43dd8448eb211c80319c".into())
        )
    );
    assert_eq!(rows[1], (None, None));
}
