//! Card refunds from the event feed and broker deliveries (Java `EventFeedRefundFlowTest`,
//! `EventFeedPollerTest`, `EventBrokerFlowTest`'s handler half).

use payment_service_rs::backend::FeedEvent;
use serde_json::{Value, json};

use crate::support::*;

fn refund_event(id: &str, request: &str, order: i64, amount: &str) -> Value {
    json!({
        "id": id, "type": "card-refund.requested", "occurredAt": "2026-11-15T10:00:00Z", "orderId": order,
        "username": "alice",
        "data": {"requestId": request, "orderId": order, "amount": serde_json::from_str::<Value>(amount).unwrap(), "reason": "Customer refund"}
    })
}

fn uuid(n: u32) -> String {
    format!("00000000-0000-0000-0000-{n:012}")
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

async fn payment(t: &TestApp, id: &str) -> Value {
    t.get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await
        .body
}

#[tokio::test]
async fn partial_refunds_then_a_full_refund_then_nothing_is_left() {
    let t = TestApp::new().await;
    let id = captured(&t, 1, "100.00").await;
    t.backend
        .publish(refund_event(&uuid(1), &uuid(101), 1, "40"));
    assert_eq!(t.poll().await, 1);
    let read = payment(&t, &id).await;
    assert_eq!(read["status"], "PARTIALLY_REFUNDED");
    assert_eq!(read["refundedAmount"].to_string(), "40.00");
    t.backend
        .publish(refund_event(&uuid(2), &uuid(102), 1, "60.00"));
    t.poll().await;
    assert_eq!(payment(&t, &id).await["status"], "REFUNDED");
    t.backend
        .publish(refund_event(&uuid(3), &uuid(103), 1, "0.01"));
    t.poll().await;
    assert_eq!(t.scalar_i64("SELECT count(*) FROM refunds").await, 2);
    assert_eq!(t.processor().cursor().await.unwrap(), 3);
}

#[tokio::test]
async fn the_refund_records_request_id_order_amount_reason_and_the_event_ids() {
    let t = TestApp::new().await;
    let id = captured(&t, 1, "100.00").await;
    let mut event = refund_event(&uuid(1), &uuid(101), 1, "12.345");
    event["requestId"] = json!("cancel-req-1");
    event["traceId"] = json!("0af7651916cd43dd8448eb211c80319c");
    t.backend.publish(event);
    t.poll().await;
    let row: (uuid::Uuid, uuid::Uuid, i64, rust_decimal::Decimal, Option<String>, String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT request_id, payment_id, order_id, amount, reason, payment_status, correlation_request_id, trace_id FROM refunds",
    )
    .fetch_one(&t.pool)
    .await
    .unwrap();
    assert_eq!(row.0.to_string(), uuid(101));
    assert_eq!(row.1.to_string(), id);
    assert_eq!((row.2, row.3.to_string()), (1, "12.35".into()));
    assert_eq!(row.4.as_deref(), Some("Customer refund"));
    assert_eq!(row.5, "PARTIALLY_REFUNDED");
    assert_eq!(row.6.as_deref(), Some("cancel-req-1"));
    assert_eq!(row.7.as_deref(), Some("0af7651916cd43dd8448eb211c80319c"));
}

#[tokio::test]
async fn the_same_event_twice_and_the_same_request_id_in_two_events_refund_once() {
    let t = TestApp::new().await;
    let id = captured(&t, 1, "100.00").await;
    t.backend
        .publish(refund_event(&uuid(1), &uuid(101), 1, "10"));
    t.backend.publish(json!({"sequence": 2, "id": uuid(1), "type": "card-refund.requested", "orderId": 1, "data": {"requestId": uuid(101), "orderId": 1, "amount": 10}}));
    t.backend
        .publish(refund_event(&uuid(3), &uuid(101), 1, "10"));
    assert_eq!(t.poll().await, 3);
    assert_eq!(
        payment(&t, &id).await["refundedAmount"].to_string(),
        "10.00"
    );
    assert_eq!(
        t.scalar_i64("SELECT count(*) FROM processed_events").await,
        2
    );
}

#[tokio::test]
async fn orders_without_a_captured_payment_or_with_a_voided_one_book_nothing() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.pay(&client("alice"), 1, DECLINED, "key-declined-refund")
        .await;
    t.backend.order(2, "alice", "10.00");
    t.backend.fail_results(409, "Order is not payable", 1);
    t.pay(&client("alice"), 2, VISA, "key-voided-refund").await;
    t.backend
        .publish(refund_event(&uuid(1), &uuid(101), 1, "5"));
    t.backend
        .publish(refund_event(&uuid(2), &uuid(102), 2, "5"));
    t.backend
        .publish(refund_event(&uuid(3), &uuid(103), 3, "5"));
    assert_eq!(t.poll().await, 3);
    assert_eq!(t.scalar_i64("SELECT count(*) FROM refunds").await, 0);
    assert_eq!(t.processor().cursor().await.unwrap(), 3);
}

#[tokio::test]
async fn more_than_the_refundable_rest_books_nothing_but_the_feed_moves_on() {
    let t = TestApp::new().await;
    let id = captured(&t, 1, "10.00").await;
    t.backend
        .publish(refund_event(&uuid(1), &uuid(101), 1, "10.01"));
    t.backend
        .publish(refund_event(&uuid(2), &uuid(102), 1, "10"));
    assert_eq!(t.poll().await, 2);
    assert_eq!(payment(&t, &id).await["status"], "REFUNDED");
}

#[tokio::test]
async fn the_backend_being_down_leaves_the_cursor_where_it_was() {
    let t = TestApp::new().await;
    captured(&t, 1, "10.00").await;
    t.backend
        .publish(refund_event(&uuid(1), &uuid(101), 1, "5"));
    t.backend.set_feed_down(true);
    assert_eq!(t.poll().await, 0);
    assert_eq!(t.processor().cursor().await.unwrap(), 0);
    t.backend.set_feed_down(false);
    assert_eq!(t.poll().await, 1);
}

#[tokio::test]
async fn a_malformed_event_is_skipped_and_does_not_block_the_feed() {
    let t = TestApp::new().await;
    let id = captured(&t, 1, "10.00").await;
    t.backend.publish(json!({"id": uuid(1), "type": "card-refund.requested", "orderId": 1, "data": {"orderId": 1, "amount": 5}}));
    t.backend.publish(
        json!({"id": uuid(2), "type": "card-refund.requested", "orderId": 1, "data": "garbage"}),
    );
    t.backend
        .publish(refund_event(&uuid(3), &uuid(103), 1, "5"));
    assert_eq!(t.poll().await, 3);
    assert_eq!(payment(&t, &id).await["refundedAmount"].to_string(), "5.00");
    assert_eq!(
        t.scalar_i64("SELECT count(*) FROM processed_events").await,
        3
    );
}

#[tokio::test]
async fn an_event_without_an_id_is_skipped_and_does_not_block_the_feed() {
    let t = TestApp::new().await;
    let id = captured(&t, 1, "10.00").await;
    let mut anonymous = refund_event(&uuid(1), &uuid(101), 1, "3");
    anonymous.as_object_mut().unwrap().remove("id");
    let skipped = t.backend.publish(anonymous);
    t.backend
        .publish(refund_event(&uuid(2), &uuid(102), 1, "5"));
    assert_eq!(t.poll().await, 2);
    assert_eq!(payment(&t, &id).await["refundedAmount"].to_string(), "5.00");
    assert!(t.processor().cursor().await.unwrap() > skipped);
    assert_eq!(
        t.scalar_i64("SELECT count(*) FROM processed_events").await,
        1
    );
}

#[tokio::test]
async fn only_card_refund_events_are_requested_and_the_cursor_skips_other_types() {
    let t = TestApp::new().await;
    t.backend
        .publish(json!({"id": uuid(1), "type": "order.cancelled", "orderId": 1, "data": {}}));
    t.backend
        .publish(json!({"id": uuid(2), "type": "order.paid", "orderId": 1, "data": {}}));
    t.poll().await;
    let feed: Vec<_> = t
        .backend
        .calls()
        .into_iter()
        .filter(|c| c.path.starts_with("/internal/v1/events"))
        .collect();
    assert_eq!(
        feed[0].path,
        "/internal/v1/events?after=0&limit=100&types=card-refund.requested"
    );
    assert_eq!(feed[0].service_token.as_deref(), Some(SERVICE_TOKEN));
    assert_eq!(t.processor().cursor().await.unwrap(), 2);
    assert_eq!(
        t.scalar_i64("SELECT count(*) FROM processed_events").await,
        0
    );
}

#[tokio::test]
async fn a_backlog_is_read_page_by_page_and_the_cursor_is_persisted() {
    let t = TestApp::new().await;
    captured(&t, 1, "1000.00").await;
    for n in 1..=250 {
        t.backend
            .publish(refund_event(&uuid(n), &uuid(10_000 + n), 1, "1"));
    }
    assert_eq!(t.poll().await, 250);
    assert_eq!(t.processor().cursor().await.unwrap(), 250);
    assert_eq!(t.scalar_i64("SELECT count(*) FROM refunds").await, 250);
    let pages = t
        .backend
        .calls()
        .iter()
        .filter(|c| c.path.starts_with("/internal/v1/events"))
        .count();
    assert_eq!(pages, 3);
}

#[tokio::test]
async fn a_poll_stops_after_the_maximum_number_of_pages() {
    let t = TestApp::new().await;
    for n in 1..=2_100 {
        t.backend.publish(json!({"id": uuid(n), "type": "card-refund.requested", "orderId": 99, "data": {"requestId": uuid(50_000 + n), "orderId": 99, "amount": 1}}));
    }
    assert_eq!(t.poll().await, 2_000);
    assert_eq!(t.processor().cursor().await.unwrap(), 2_000);
}

fn delivered(id: &str, request: &str, amount: i64) -> FeedEvent {
    FeedEvent::from_json(&json!({"sequence": 7, "id": id, "type": "card-refund.requested", "orderId": 1, "data": {"requestId": request, "orderId": 1, "amount": amount}})).unwrap()
}

#[tokio::test]
async fn a_refund_delivered_by_the_broker_is_applied_once_even_when_delivered_twice() {
    let t = TestApp::new().await;
    let id = captured(&t, 1, "10.00").await;
    let processor = t.processor();
    let event = delivered(&uuid(1), &uuid(101), 4);
    assert!(processor.process_delivered(&event).await.unwrap());
    assert!(!processor.process_delivered(&event).await.unwrap());
    assert_eq!(payment(&t, &id).await["refundedAmount"].to_string(), "4.00");
    assert_eq!(
        processor.cursor().await.unwrap(),
        0,
        "the broker leaves the feed cursor alone"
    );
}

#[tokio::test]
async fn a_poison_broker_delivery_fails_so_the_broker_redelivers_it() {
    let t = TestApp::new().await;
    let processor = t.processor();
    let poison = FeedEvent::from_json(
        &json!({"sequence": 1, "id": uuid(1), "type": "card-refund.requested", "data": {}}),
    )
    .unwrap();
    assert!(processor.process_delivered(&poison).await.is_err());
    assert_eq!(
        t.scalar_i64("SELECT count(*) FROM processed_events").await,
        0
    );
    let other = FeedEvent::from_json(
        &json!({"sequence": 2, "id": uuid(2), "type": "order.paid", "data": {}}),
    )
    .unwrap();
    assert!(!processor.process_delivered(&other).await.unwrap());
}
