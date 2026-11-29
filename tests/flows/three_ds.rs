//! 3-D Secure answers and expiry (Java `ThreeDsFlowTest`, `ThreeDsExpiryFlowTest`).

use chrono::TimeDelta;
use serde_json::json;

use crate::support::*;

async fn challenge(t: &TestApp, order: i64, key: &str) -> String {
    t.backend.order(order, "alice", "10.00");
    let response = t.pay(&client("alice"), order, THREE_DS, key).await;
    assert_eq!(response.body["status"], "REQUIRES_ACTION");
    response.body["id"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn the_correct_code_captures_and_notifies_the_backend() {
    let t = TestApp::new().await;
    let id = challenge(&t, 1, "key-3ds-ok").await;
    let answered = t.three_ds(&client("alice"), &id, "123456").await;
    assert_eq!(answered.status, 200);
    assert_eq!(answered.body["status"], "CAPTURED");
    assert_eq!(answered.body["nextAction"], serde_json::Value::Null);
    assert_eq!(t.backend.order_state(1).status, "PAID");
}

#[tokio::test]
async fn a_wrong_code_fails_the_payment_and_the_order_can_be_paid_again() {
    let t = TestApp::new().await;
    let id = challenge(&t, 1, "key-3ds-wrong").await;
    let answered = t.three_ds(&client("alice"), &id, "000000").await;
    assert_eq!(answered.body["status"], "FAILED");
    assert_eq!(answered.body["failureCode"], "THREE_DS_FAILED");
    assert_eq!(
        answered.body["failureMessage"],
        "3-D Secure authentication failed"
    );
    assert_eq!(
        t.pay(&client("alice"), 1, VISA, "key-3ds-again")
            .await
            .status,
        201
    );
}

#[tokio::test]
async fn answering_twice_is_409() {
    let t = TestApp::new().await;
    let id = challenge(&t, 1, "key-3ds-twice").await;
    t.three_ds(&client("alice"), &id, "123456").await;
    let again = t.three_ds(&client("alice"), &id, "123456").await;
    assert_eq!(again.status, 409);
    assert_eq!(
        again.body,
        json!({"message": "Payment does not require action"})
    );
}

#[tokio::test]
async fn an_unknown_payment_is_404_and_a_bad_id_is_400() {
    let t = TestApp::new().await;
    let unknown = t
        .three_ds(
            &client("alice"),
            "00000000-0000-0000-0000-000000000001",
            "123456",
        )
        .await;
    assert_eq!(
        (unknown.status.as_u16(), unknown.body.clone()),
        (404, json!({"message": "Payment not found"}))
    );
    let bad = t.three_ds(&client("alice"), "not-a-uuid", "123456").await;
    assert_eq!(
        (bad.status.as_u16(), bad.body.clone()),
        (400, json!({"message": "Invalid value for id"}))
    );
}

#[tokio::test]
async fn another_users_payment_is_not_found_but_an_admin_may_answer() {
    let t = TestApp::new().await;
    let id = challenge(&t, 1, "key-3ds-other").await;
    assert_eq!(t.three_ds(&client("bob"), &id, "123456").await.status, 404);
    assert_eq!(
        t.three_ds(&admin(), &id, "123456").await.body["status"],
        "CAPTURED"
    );
}

#[tokio::test]
async fn the_code_is_required() {
    let t = TestApp::new().await;
    let id = challenge(&t, 1, "key-3ds-code").await;
    let response = t
        .call(
            "POST",
            &format!("/api/v1/payments/{id}/3ds"),
            Some(&client("alice")),
            Some(&json!({})),
            &[],
        )
        .await;
    assert_eq!(
        (response.status.as_u16(), response.body.clone()),
        (400, json!({"code": "Code is required"}))
    );
}

#[tokio::test]
async fn the_settlement_job_expires_an_unanswered_challenge_and_notifies_the_backend() {
    let t = TestApp::new().await;
    let id = challenge(&t, 1, "key-3ds-expire").await;
    t.advance(TimeDelta::minutes(15));
    assert_eq!(t.settle().await, 1);
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(read.body["status"], "FAILED");
    assert_eq!(read.body["failureCode"], "THREE_DS_EXPIRED");
    assert_eq!(
        read.body["failureMessage"],
        "3-D Secure was not completed in time"
    );
    let sent: serde_json::Value = serde_json::from_str(&t.backend.results()[0].body).unwrap();
    assert_eq!(
        (sent["status"].clone(), sent["failureCode"].clone()),
        (json!("FAILED"), json!("THREE_DS_EXPIRED"))
    );
}

#[tokio::test]
async fn an_expired_challenge_does_not_block_a_new_payment_even_before_the_job_runs() {
    let t = TestApp::new().await;
    let id = challenge(&t, 1, "key-3ds-block").await;
    t.advance(TimeDelta::minutes(16));
    assert_eq!(
        t.pay(&client("alice"), 1, VISA, "key-3ds-new").await.status,
        201
    );
    let old = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(old.body["failureCode"], "THREE_DS_EXPIRED");
    assert_eq!(t.backend.results().len(), 2);
}

#[tokio::test]
async fn a_late_answer_expires_the_challenge_and_is_409() {
    let t = TestApp::new().await;
    let id = challenge(&t, 1, "key-3ds-late").await;
    t.advance(TimeDelta::minutes(15));
    let late = t.three_ds(&client("alice"), &id, "123456").await;
    assert_eq!(late.status, 409);
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(read.body["failureCode"], "THREE_DS_EXPIRED");
    assert_eq!(t.backend.results().len(), 1);
}

#[tokio::test]
async fn an_answer_just_before_the_deadline_still_counts() {
    let t = TestApp::new().await;
    let id = challenge(&t, 1, "key-3ds-just").await;
    t.advance(TimeDelta::minutes(15) - TimeDelta::microseconds(1));
    assert_eq!(
        t.three_ds(&client("alice"), &id, "123456").await.body["status"],
        "CAPTURED"
    );
}
