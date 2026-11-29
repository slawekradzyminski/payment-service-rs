//! `POST /api/v1/payments` (Java `CreatePaymentFlowTest`).

use serde_json::json;

use crate::support::*;

#[tokio::test]
async fn visa_is_captured_and_the_backend_marks_the_order_paid() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "126.00");
    let response = t.pay(&client("alice"), 1, VISA, "key-visa-1").await;
    assert_eq!(response.status, 201, "{}", response.text);
    let body = &response.body;
    assert_eq!(body["status"], "CAPTURED");
    assert_eq!(body["orderId"], 1);
    assert_eq!(
        response.text.contains("\"amount\":126.00"),
        true,
        "{}",
        response.text
    );
    assert_eq!(body["currency"], "USD");
    assert_eq!(body["cardBrand"], "VISA");
    assert_eq!(body["cardLast4"], "4242");
    assert_eq!(body["failureCode"], serde_json::Value::Null);
    assert_eq!(body["nextAction"], serde_json::Value::Null);
    assert!(response.text.contains("\"refundedAmount\":0.00"));
    assert_eq!(body["createdAt"], local_now(&t.clock));
    assert_eq!(t.backend.order_state(1).status, "PAID");
    let results = t.backend.results();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].status, 200);
}

#[tokio::test]
async fn mastercard_and_any_other_luhn_valid_number_are_captured_with_their_brand() {
    let t = TestApp::new().await;
    for (order, number, brand, last4) in [
        (1, MASTERCARD, "MASTERCARD", "4444"),
        (2, "3782 822463 10005", "AMEX", "0005"),
        (3, "6011111111111117", "OTHER", "1117"),
        (4, "2221000000000009", "MASTERCARD", "0009"),
    ] {
        t.backend.order(order, "alice", "10.00");
        let response = t
            .pay(
                &client("alice"),
                order,
                number,
                &format!("key-brand-{order}"),
            )
            .await;
        assert_eq!(response.status, 201, "{number}: {}", response.text);
        assert_eq!(response.body["status"], "CAPTURED");
        assert_eq!(response.body["cardBrand"], brand);
        assert_eq!(response.body["cardLast4"], last4);
    }
}

#[tokio::test]
async fn a_failed_payment_does_not_block_the_next_attempt() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let declined = t.pay(&client("alice"), 1, DECLINED, "key-declined").await;
    assert_eq!(declined.status, 201);
    assert_eq!(declined.body["status"], "FAILED");
    assert_eq!(declined.body["failureCode"], "CARD_DECLINED");
    assert_eq!(declined.body["failureMessage"], "Your card was declined");
    let funds = t.pay(&client("alice"), 1, INSUFFICIENT, "key-funds").await;
    assert_eq!(funds.body["failureCode"], "INSUFFICIENT_FUNDS");
    assert_eq!(
        funds.body["failureMessage"],
        "Your card has insufficient funds"
    );
    assert_eq!(t.backend.order_state(1).status, "PENDING");
    let paid = t.pay(&client("alice"), 1, VISA, "key-after-fail").await;
    assert_eq!(paid.body["status"], "CAPTURED");
    let statuses: Vec<String> = t
        .backend
        .results()
        .iter()
        .map(|r| {
            serde_json::from_str::<serde_json::Value>(&r.body).unwrap()["status"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(statuses, ["FAILED", "FAILED", "CAPTURED"]);
}

#[tokio::test]
async fn the_three_ds_card_waits_for_the_challenge() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let response = t.pay(&client("alice"), 1, THREE_DS, "key-3ds-wait").await;
    assert_eq!(response.status, 201);
    assert_eq!(response.body["status"], "REQUIRES_ACTION");
    assert_eq!(
        response.body["nextAction"],
        json!({"type": "THREE_DS_CHALLENGE", "hint": "Enter code 123456 to approve; any other code fails"})
    );
    assert!(t.backend.results().is_empty());
}

#[tokio::test]
async fn the_amount_due_is_charged_rounded_half_up_and_the_total_without_it() {
    let t = TestApp::new().await;
    t.backend.put_order(Order {
        id: 1,
        username: "alice".into(),
        status: "PENDING".into(),
        total_amount: "130.00".into(),
        amount_due: Some("100.005".into()),
        reservation_expires_at: None,
        paid_by: None,
    });
    t.backend.put_order(Order {
        id: 2,
        username: "alice".into(),
        status: "PENDING".into(),
        total_amount: "19.5".into(),
        amount_due: None,
        reservation_expires_at: None,
        paid_by: None,
    });
    let due = t.pay(&client("alice"), 1, DECLINED, "key-due-1").await;
    assert!(due.text.contains("\"amount\":100.01"), "{}", due.text);
    let total = t.pay(&client("alice"), 2, VISA, "key-total-1").await;
    assert!(total.text.contains("\"amount\":19.50"), "{}", total.text);
    let sent: serde_json::Value = serde_json::from_str(&t.backend.results()[1].body).unwrap();
    assert_eq!(sent["amount"].to_string(), "19.50");
}

#[tokio::test]
async fn an_admin_may_pay_any_order_and_the_payment_belongs_to_the_owner() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let response = t.pay(&admin(), 1, VISA, "key-admin-pays").await;
    assert_eq!(response.status, 201);
    let id = response.body["id"].as_str().unwrap();
    assert_eq!(
        t.get(&format!("/api/v1/payments/{id}"), &client("alice"))
            .await
            .status,
        200
    );
}

#[tokio::test]
async fn another_users_order_is_forbidden_and_an_unknown_order_is_404() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let forbidden = t.pay(&client("bob"), 1, VISA, "key-forbidden").await;
    assert_eq!(forbidden.status, 403);
    assert_eq!(
        forbidden.body,
        json!({"message": "You can only pay for your own orders"})
    );
    let missing = t.pay(&client("bob"), 99, VISA, "key-missing").await;
    assert_eq!(missing.status, 404);
    assert_eq!(missing.body, json!({"message": "Order not found"}));
}

#[tokio::test]
async fn orders_that_are_not_pending_or_have_nothing_to_pay_are_not_payable() {
    let t = TestApp::new().await;
    for (id, status) in [(1, "PAID"), (2, "CANCELLED"), (3, "SHIPPED")] {
        t.backend.order(id, "alice", "10.00");
        t.backend.set_order_status(id, status);
        let response = t
            .pay(&client("alice"), id, VISA, &format!("key-status-{id}"))
            .await;
        assert_eq!(response.status, 409, "{status}");
        assert_eq!(response.body, json!({"message": "Order is not payable"}));
    }
    t.backend.order(4, "alice", "0.00");
    assert_eq!(
        t.pay(&client("alice"), 4, VISA, "key-zero-amount")
            .await
            .status,
        409
    );
    t.backend.put_order(Order {
        id: 5,
        username: "alice".into(),
        status: "PENDING".into(),
        total_amount: "10".into(),
        amount_due: Some("0.004".into()),
        reservation_expires_at: None,
        paid_by: None,
    });
    assert_eq!(
        t.pay(&client("alice"), 5, VISA, "key-rounds-to-zero")
            .await
            .status,
        409
    );
    assert_eq!(t.scalar_i64("SELECT count(*) FROM payments").await, 0);
}

#[tokio::test]
async fn a_payment_in_progress_or_captured_blocks_a_new_one() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    assert_eq!(
        t.pay(&client("alice"), 1, SETTLES, "key-processing")
            .await
            .body["status"],
        "PROCESSING"
    );
    assert_eq!(
        t.pay(&client("alice"), 1, VISA, "key-blocked-1")
            .await
            .status,
        409
    );
    t.backend.order(2, "alice", "10.00");
    assert_eq!(
        t.pay(&client("alice"), 2, THREE_DS, "key-challenge")
            .await
            .status,
        201
    );
    assert_eq!(
        t.pay(&client("alice"), 2, VISA, "key-blocked-2")
            .await
            .status,
        409
    );
}

#[tokio::test]
async fn a_captured_payment_blocks_a_second_one_even_if_the_backend_still_says_pending() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    assert_eq!(
        t.pay(&client("alice"), 1, VISA, "key-first-capture")
            .await
            .status,
        201
    );
    t.backend.set_order_status(1, "PENDING");
    let second = t.pay(&client("alice"), 1, VISA, "key-second-capture").await;
    assert_eq!(second.status, 409);
    assert_eq!(t.scalar_i64("SELECT count(*) FROM payments").await, 1);
}

#[tokio::test]
async fn a_luhn_invalid_number_or_an_expired_card_is_400_but_the_current_month_is_valid() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let luhn = t
        .pay(&client("alice"), 1, "4242 4242 4242 4241", "key-luhn")
        .await;
    assert_eq!(
        (luhn.status.as_u16(), luhn.body.clone()),
        (400, json!({"message": "Card number is invalid"}))
    );
    let mut body = card_body(1, VISA);
    body["card"]["expiryMonth"] = json!(10);
    body["card"]["expiryYear"] = json!(2026);
    let expired = t
        .call(
            "POST",
            "/api/v1/payments",
            Some(&client("alice")),
            Some(&body),
            &[("idempotency-key", "key-expired")],
        )
        .await;
    assert_eq!(
        (expired.status.as_u16(), expired.body.clone()),
        (400, json!({"message": "Card has expired"}))
    );
    body["card"]["expiryMonth"] = json!(11);
    let current = t
        .call(
            "POST",
            "/api/v1/payments",
            Some(&client("alice")),
            Some(&body),
            &[("idempotency-key", "key-current-month")],
        )
        .await;
    assert_eq!(current.status, 201, "{}", current.text);
}

#[tokio::test]
async fn body_validation_errors_are_reported_per_field() {
    let t = TestApp::new().await;
    let body = json!({"orderId": -1, "card": {"number": "12", "expiryMonth": 0, "expiryYear": 1999, "cvc": "1", "holderName": ""}});
    let response = t
        .call(
            "POST",
            "/api/v1/payments",
            Some(&client("alice")),
            Some(&body),
            &[("idempotency-key", "key-validation")],
        )
        .await;
    assert_eq!(response.status, 400);
    assert_eq!(
        response.body,
        json!({
            "orderId": "Order id must be positive",
            "card.number": "Card number must contain 12-19 digits",
            "card.expiryMonth": "Expiry month must be between 1 and 12",
            "card.expiryYear": "Expiry year must be a four-digit year",
            "card.cvc": "CVC must be 3 or 4 digits",
            "card.holderName": "Holder name is required",
        })
    );
    let empty = t
        .call(
            "POST",
            "/api/v1/payments",
            Some(&client("alice")),
            Some(&json!({})),
            &[],
        )
        .await;
    assert_eq!(
        empty.body,
        json!({"orderId": "Order id is required", "card": "Card is required"})
    );
}

#[tokio::test]
async fn malformed_json_is_400_without_echoing_the_body() {
    let t = TestApp::new().await;
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/api/v1/payments")
        .header("authorization", format!("Bearer {}", client("alice")))
        .header("content-type", "application/json")
        .header("idempotency-key", "key-malformed")
        .body(axum::body::Body::from(
            r#"{"orderId": 1, "card": {"number": "4242424242424242", "#,
        ))
        .unwrap();
    let response = t.send(request).await;
    assert_eq!(response.status, 400);
    assert_eq!(response.body, json!({"message": "Malformed JSON request"}));
    assert!(!response.text.contains("4242"));
}

#[tokio::test]
async fn the_idempotency_key_is_required_and_validated() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let message = json!({"message": "Idempotency-Key header is required and must match ^[A-Za-z0-9_-]{8,64}$"});
    let missing = t
        .call(
            "POST",
            "/api/v1/payments",
            Some(&client("alice")),
            Some(&card_body(1, VISA)),
            &[],
        )
        .await;
    assert_eq!(
        (missing.status.as_u16(), missing.body.clone()),
        (400, message.clone())
    );
    for key in ["short", "has space!", &"k".repeat(65)] {
        let response = t.pay(&client("alice"), 1, VISA, key).await;
        assert_eq!(
            (response.status.as_u16(), response.body.clone()),
            (400, message.clone()),
            "{key}"
        );
    }
}

#[tokio::test]
async fn roles_other_than_client_or_admin_are_forbidden() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let response = t
        .pay(&token("alice", &["ROLE_DOCTOR"]), 1, VISA, "key-doctor")
        .await;
    assert_eq!(response.status, 403);
    assert_eq!(response.body, json!({"message": "Access denied"}));
}

#[tokio::test]
async fn an_unreachable_backend_is_503_and_nothing_is_stored() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    t.backend.set_order_lookups_down(true);
    let response = t.pay(&client("alice"), 1, VISA, "key-backend-down").await;
    assert_eq!(response.status, 503);
    assert_eq!(response.body, json!({"message": "Backend unavailable"}));
    assert_eq!(t.scalar_i64("SELECT count(*) FROM payments").await, 0);
    assert_eq!(
        t.scalar_i64("SELECT count(*) FROM payment_idempotency_keys")
            .await,
        0
    );
}

#[tokio::test]
async fn neither_tables_nor_answers_contain_the_card_number_or_cvc() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let mut body = card_body(1, "4242424242424242");
    body["card"]["cvc"] = json!("987");
    let response = t
        .call(
            "POST",
            "/api/v1/payments",
            Some(&client("alice")),
            Some(&body),
            &[("idempotency-key", "key-card-leak")],
        )
        .await;
    assert_eq!(response.status, 201);
    t.delivered().await;
    assert!(!response.text.contains("4242424242424242") && !response.text.contains("987"));
    let dump: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(t)::text FROM (SELECT * FROM payments) t UNION ALL SELECT row_to_json(t)::text FROM (SELECT * FROM payment_idempotency_keys) t UNION ALL SELECT row_to_json(t)::text FROM (SELECT * FROM payment_outbox) t",
    )
    .fetch_all(&t.pool)
    .await
    .unwrap();
    assert_eq!(dump.len(), 3);
    for row in dump {
        assert!(
            !row.contains("4242424242424242") && !row.contains("\"987\""),
            "{row}"
        );
    }
}
