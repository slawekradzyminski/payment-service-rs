//! The reservation guard (Java `ReservationGuardFlowTest`).

use chrono::{SecondsFormat, TimeDelta};
use serde_json::json;

use crate::support::*;

fn reserved_until(t: &TestApp, id: i64, owner: &str, offset: TimeDelta) {
    let at = (start() + offset).to_rfc3339_opts(SecondsFormat::Millis, true);
    let _ = t;
    t.backend.put_order(Order {
        id,
        username: owner.into(),
        status: "PENDING".into(),
        total_amount: "10.00".into(),
        amount_due: Some("10.00".into()),
        reservation_expires_at: Some(at),
        paid_by: None,
    });
}

#[tokio::test]
async fn an_order_whose_reservation_expired_is_not_paid_and_expires_at_its_instant() {
    let t = TestApp::new().await;
    reserved_until(&t, 1, "alice", TimeDelta::seconds(-1));
    let expired = t.pay(&client("alice"), 1, VISA, "key-expired-1").await;
    assert_eq!(
        (expired.status.as_u16(), expired.body.clone()),
        (409, json!({"message": "Order reservation expired"}))
    );
    reserved_until(&t, 2, "alice", TimeDelta::zero());
    assert_eq!(
        t.pay(&client("alice"), 2, VISA, "key-expired-2")
            .await
            .status,
        409
    );
    reserved_until(&t, 3, "alice", TimeDelta::milliseconds(1));
    assert_eq!(
        t.pay(&client("alice"), 3, VISA, "key-reserved-3")
            .await
            .status,
        201
    );
    assert_eq!(t.scalar_i64("SELECT count(*) FROM payments").await, 1);
}

#[tokio::test]
async fn an_order_without_a_limit_never_expires_and_not_pending_wins() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.advance(TimeDelta::days(400));
    assert_eq!(
        t.pay(&client("alice"), 1, VISA, "key-no-limit")
            .await
            .status,
        201
    );
    reserved_until(&t, 2, "alice", TimeDelta::days(-1));
    t.backend.set_order_status(2, "CANCELLED");
    assert_eq!(
        t.pay(&client("alice"), 2, VISA, "key-cancelled").await.body,
        json!({"message": "Order is not payable"})
    );
}

#[tokio::test]
async fn another_users_expired_order_is_still_forbidden() {
    let t = TestApp::new().await;
    reserved_until(&t, 1, "alice", TimeDelta::seconds(-5));
    assert_eq!(
        t.pay(&client("bob"), 1, VISA, "key-expired-other")
            .await
            .status,
        403
    );
}

#[tokio::test]
async fn a_replay_of_a_payment_made_before_the_expiry_returns_that_payment() {
    let t = TestApp::new().await;
    reserved_until(&t, 1, "alice", TimeDelta::minutes(30));
    let created = t.pay(&client("alice"), 1, VISA, "key-before-expiry").await;
    t.advance(TimeDelta::hours(1));
    let replay = t.pay(&client("alice"), 1, VISA, "key-before-expiry").await;
    assert_eq!(
        (replay.status.as_u16(), replay.body["id"].clone()),
        (200, created.body["id"].clone())
    );
}

#[tokio::test]
async fn a_capture_the_backend_rejects_after_the_reservation_expired_is_voided() {
    let t = TestApp::new().await;
    reserved_until(&t, 1, "alice", TimeDelta::seconds(5));
    let created = t
        .pay(&client("alice"), 1, SETTLES, "key-late-capture")
        .await;
    // The backend's expiry job cancels the order before the card settles.
    t.backend.set_order_status(1, "CANCELLED");
    t.advance(TimeDelta::seconds(10));
    t.settle().await;
    let id = created.body["id"].as_str().unwrap();
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(
        (
            read.body["status"].clone(),
            read.body["failureCode"].clone()
        ),
        (json!("VOIDED"), json!("ORDER_NOT_PAYABLE"))
    );
}
