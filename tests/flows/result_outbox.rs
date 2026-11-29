//! The signed result notification and its outbox (Java `ResultOutboxFlowTest`,
//! `OutboxMetricsFlowTest`, `PaymentResultDispatcherTest`).

use chrono::TimeDelta;
use payment_service_rs::metrics::PoolSnapshot;
use serde_json::{Value, json};

use crate::support::*;

fn pool() -> PoolSnapshot {
    PoolSnapshot {
        size: 1,
        idle: 1,
        max: 3,
        min: 1,
    }
}

async fn metrics(t: &TestApp) -> String {
    t.call("GET", "/actuator/prometheus", None, None, &[])
        .await
        .text
}

#[tokio::test]
async fn the_signature_is_an_hmac_of_the_timestamp_and_the_exact_body() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "42.50");
    let created = t.pay(&client("alice"), 1, VISA, "key-signature").await;
    let result = &t.backend.results()[0];
    assert_eq!(
        result.status, 200,
        "the fake backend verified the signature"
    );
    assert_eq!(result.service_token.as_deref(), Some(SERVICE_TOKEN));
    let timestamp = start().timestamp();
    assert!(
        result
            .signature
            .as_deref()
            .unwrap()
            .starts_with(&format!("t={timestamp},v1="))
    );
    let body: Value = serde_json::from_str(&result.body).unwrap();
    let request_id = body["requestId"].as_str().unwrap();
    let expected = format!(
        r#"{{"requestId":"{request_id}","paymentId":"{}","status":"CAPTURED","amount":42.50,"currency":"USD","failureCode":null}}"#,
        created.body["id"].as_str().unwrap()
    );
    assert_eq!(result.body, expected);
}

#[tokio::test]
async fn the_duplicate_notification_card_delivers_the_same_request_id_twice() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.pay(&client("alice"), 1, TWICE, "key-twice").await;
    let results = t.backend.results();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].body, results[1].body);
    assert_eq!((results[0].status, results[1].status), (200, 200));
}

#[tokio::test]
async fn server_errors_are_retried_with_doubling_backoff_and_stop_after_ten_attempts() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.backend.fail_results(503, "down", 20);
    t.pay(&client("alice"), 1, VISA, "key-backoff").await;
    let attempts = || async {
        t.scalar_i64("SELECT attempts::bigint FROM payment_outbox")
            .await
    };
    assert_eq!(attempts().await, 1);
    assert!(metrics(&t).await.contains("\npayment_outbox_pending 1.0\n"));
    assert_eq!(t.retry().await, 0);
    assert_eq!(attempts().await, 1, "not due before the backoff");
    for (n, wait) in [30, 60, 120, 240, 480, 960, 1800, 1800, 1800]
        .into_iter()
        .enumerate()
    {
        t.advance(TimeDelta::seconds(wait));
        t.retry().await;
        assert_eq!(attempts().await, n as i64 + 2);
    }
    let last_error: String = sqlx::query_scalar("SELECT last_error FROM payment_outbox")
        .fetch_one(&t.pool)
        .await
        .unwrap();
    assert_eq!(last_error, "503 Backend unavailable");
    t.advance(TimeDelta::hours(5));
    t.retry().await;
    assert_eq!(attempts().await, 10);
    let text = metrics(&t).await;
    assert!(text.contains("\npayment_outbox_pending 0.0\n"), "{text}");
    assert!(
        text.contains("\npayment_outbox_failed_total 1.0\n"),
        "{text}"
    );
    assert_eq!(t.backend.results().len(), 10);
}

#[tokio::test]
async fn an_unauthorized_backend_is_retried_not_abandoned() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.backend.fail_results(401, "Invalid payment signature", 1);
    t.pay(&client("alice"), 1, VISA, "key-unauthorized").await;
    t.advance(TimeDelta::seconds(30));
    assert_eq!(t.retry().await, 1);
    assert_eq!(t.backend.order_state(1).status, "PAID");
    let sent: Option<chrono::NaiveDateTime> =
        sqlx::query_scalar("SELECT sent_at FROM payment_outbox")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert!(sent.is_some());
}

#[tokio::test]
async fn order_not_payable_voids_the_capture() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let challenged = t.pay(&client("alice"), 1, THREE_DS, "key-void-409").await;
    let id = challenged.body["id"].as_str().unwrap().to_owned();
    t.backend.set_order_status(1, "CANCELLED");
    t.three_ds(&client("alice"), &id, "123456").await;
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(read.body["status"], "VOIDED");
    assert_eq!(read.body["refundedAmount"], read.body["amount"]);
    assert_eq!(read.body["failureCode"], "ORDER_NOT_PAYABLE");
    assert_eq!(
        read.body["failureMessage"],
        "The order was no longer payable; the capture was voided"
    );
    assert!(
        metrics(&t)
            .await
            .contains("\npayment_outbox_failed_total 0.0\n")
    );
    assert!(metrics(&t).await.contains("\npayment_outbox_pending 0.0\n"));
}

#[tokio::test]
async fn a_final_rejection_of_a_capture_voids_it_and_is_counted() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.backend
        .fail_results(422, "Payment amount does not match the amount due", 1);
    let created = t.pay(&client("alice"), 1, VISA, "key-void-422").await;
    let id = created.body["id"].as_str().unwrap();
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(read.body["status"], "VOIDED");
    assert_eq!(
        read.body["failureMessage"],
        "The backend rejected the payment result (422 Payment amount does not match the amount due); the capture was voided"
    );
    let row: (i32, Option<String>) =
        sqlx::query_as("SELECT attempts, last_error FROM payment_outbox")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(
        row,
        (
            10,
            Some("422 Payment amount does not match the amount due".into())
        )
    );
    assert!(
        metrics(&t)
            .await
            .contains("\npayment_outbox_failed_total 1.0\n")
    );
    t.advance(TimeDelta::hours(2));
    assert_eq!(t.retry().await, 0);
}

#[tokio::test]
async fn a_conflict_on_a_failed_result_does_not_change_the_payment() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.backend.fail_results(409, "Order is not payable", 1);
    let created = t.pay(&client("alice"), 1, DECLINED, "key-409-failed").await;
    let id = created.body["id"].as_str().unwrap();
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(
        (
            read.body["status"].clone(),
            read.body["failureCode"].clone()
        ),
        (json!("FAILED"), json!("CARD_DECLINED"))
    );
    assert_eq!(t.backend.results().len(), 1);
}

#[tokio::test]
async fn an_order_paid_by_another_payment_voids_the_second_capture() {
    let t = TestApp::new().await;
    // The backend already booked another payment of this order (a race this service cannot see).
    t.backend.put_order(Order {
        id: 1,
        username: "alice".into(),
        status: "PENDING".into(),
        total_amount: "10.00".into(),
        amount_due: Some("10.00".into()),
        reservation_expires_at: None,
        paid_by: Some("someone-else".into()),
    });
    let created = t.pay(&client("alice"), 1, VISA, "key-paid-by-other").await;
    let id = created.body["id"].as_str().unwrap();
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(read.body["status"], "VOIDED");
    assert!(
        t.app
            .metrics
            .render(Some(0), pool())
            .contains("payment_outbox_failed_total 0.0")
    );
}
