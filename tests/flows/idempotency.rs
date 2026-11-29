//! Idempotency-Key replays (Java `IdempotencyFlowTest`).

use serde_json::json;

use crate::support::*;

#[tokio::test]
async fn the_same_key_and_body_replay_the_original_payment_with_200() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let created = t.pay(&client("alice"), 1, VISA, "key-replay-1").await;
    assert_eq!(created.status, 201);
    assert_eq!(created.header("idempotent-replayed"), None);
    let replay = t.pay(&client("alice"), 1, VISA, "key-replay-1").await;
    assert_eq!(replay.status, 200);
    assert_eq!(replay.header("idempotent-replayed"), Some("true"));
    assert_eq!(replay.body, created.body);
    assert_eq!(t.scalar_i64("SELECT count(*) FROM payments").await, 1);
    assert_eq!(t.backend.results().len(), 1);
}

#[tokio::test]
async fn the_created_and_three_ds_answers_carry_the_stored_timestamps() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let created = t.pay(&client("alice"), 1, THREE_DS, "key-stamps-1").await;
    let id = created.body["id"].as_str().unwrap().to_owned();
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(read.body["createdAt"], created.body["createdAt"]);
    t.advance(chrono::TimeDelta::microseconds(1_234_567));
    let answered = t.three_ds(&client("alice"), &id, "123456").await;
    let again = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(answered.body["updatedAt"], again.body["updatedAt"]);
    assert_eq!(answered.body["updatedAt"], local_now(&t.clock));
}

#[tokio::test]
async fn a_replay_is_recognised_with_a_differently_formatted_card_number() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let created = t
        .pay(&client("alice"), 1, "4242424242424242", "key-format-1")
        .await;
    let replay = t
        .pay(&client("alice"), 1, "4242-4242-4242-4242", "key-format-1")
        .await;
    assert_eq!(replay.status, 200);
    assert_eq!(replay.body["id"], created.body["id"]);
}

#[tokio::test]
async fn a_replay_shows_the_current_state_of_the_payment() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let created = t.pay(&client("alice"), 1, SETTLES, "key-state-1").await;
    assert_eq!(created.body["status"], "PROCESSING");
    t.advance(chrono::TimeDelta::seconds(11));
    assert_eq!(t.settle().await, 1);
    let replay = t.pay(&client("alice"), 1, SETTLES, "key-state-1").await;
    assert_eq!(
        (replay.status.as_u16(), replay.body["status"].clone()),
        (200, json!("CAPTURED"))
    );
}

#[tokio::test]
async fn the_same_key_with_a_different_body_is_409() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.pay(&client("alice"), 1, VISA, "key-conflict-1").await;
    let other = t
        .pay(&client("alice"), 1, MASTERCARD, "key-conflict-1")
        .await;
    assert_eq!(other.status, 409);
    assert_eq!(
        other.body,
        json!({"message": "Idempotency-Key was already used with a different request"})
    );
}

#[tokio::test]
async fn keys_are_scoped_per_caller() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.backend.order(2, "bob", "10.00");
    assert_eq!(
        t.pay(&client("alice"), 1, VISA, "key-shared-1")
            .await
            .status,
        201
    );
    assert_eq!(
        t.pay(&client("bob"), 2, VISA, "key-shared-1").await.status,
        201
    );
}

#[tokio::test]
async fn rejected_requests_do_not_consume_the_key() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    assert_eq!(
        t.pay(&client("alice"), 1, "4242 4242 4242 4241", "key-retry-1")
            .await
            .status,
        400
    );
    assert_eq!(
        t.pay(&client("bob"), 1, VISA, "key-retry-1").await.status,
        403
    );
    t.backend.set_order_status(1, "CANCELLED");
    assert_eq!(
        t.pay(&client("alice"), 1, VISA, "key-retry-1").await.status,
        409
    );
    t.backend.set_order_status(1, "PENDING");
    assert_eq!(
        t.pay(&client("alice"), 1, VISA, "key-retry-1").await.status,
        201
    );
}
