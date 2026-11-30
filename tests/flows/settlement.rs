//! Asynchronous settlement (Java `SettlementFlowTest`, `SettlementJobTest`).

use chrono::TimeDelta;

use crate::support::*;

#[tokio::test]
async fn a_processing_card_settles_to_captured_after_the_delay() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let created = t.pay(&client("alice"), 1, SETTLES, "key-settle-1").await;
    assert_eq!(created.body["status"], "PROCESSING");
    t.advance(TimeDelta::seconds(9));
    assert_eq!(t.settle().await, 0);
    t.advance(TimeDelta::seconds(1));
    assert_eq!(t.settle().await, 1);
    let id = created.body["id"].as_str().unwrap();
    assert_eq!(
        t.get(&format!("/api/v1/payments/{id}"), &client("alice"))
            .await
            .body["status"],
        "CAPTURED"
    );
    assert_eq!(t.backend.order_state(1).status, "PAID");
    let settle_at: Option<chrono::NaiveDateTime> =
        sqlx::query_scalar("SELECT settle_at FROM payments")
            .fetch_one(&t.pool)
            .await
            .unwrap();
    assert_eq!(settle_at, None);
}

#[tokio::test]
async fn a_timeout_card_fails_with_provider_timeout_after_the_delay() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let created = t.pay(&client("alice"), 1, TIMES_OUT, "key-timeout-1").await;
    t.advance(TimeDelta::seconds(10));
    t.settle().await;
    let id = created.body["id"].as_str().unwrap();
    let read = t
        .get(&format!("/api/v1/payments/{id}"), &client("alice"))
        .await;
    assert_eq!(read.body["failureCode"], "PROVIDER_TIMEOUT");
    assert_eq!(
        read.body["failureMessage"],
        "The payment provider did not respond in time"
    );
    assert_eq!(t.backend.order_state(1).status, "PENDING");
}

#[tokio::test]
async fn several_due_payments_settle_in_one_run_and_the_delay_is_configurable() {
    let t = TestApp::with_env(&[("PAYMENT_SETTLEMENT_DELAY", "PT2S")]).await;
    for order in 1..=3 {
        t.backend.order(order, "alice", "10.00");
        t.pay(
            &client("alice"),
            order,
            SETTLES,
            &format!("key-many-{order}"),
        )
        .await;
    }
    t.advance(TimeDelta::seconds(2));
    assert_eq!(t.settle().await, 3);
    assert_eq!(t.backend.results().len(), 3);
}

#[tokio::test]
async fn a_payment_failing_on_the_database_does_not_stop_the_others() {
    let t = TestApp::with_env(&[("PAYMENT_SETTLEMENT_DELAY", "PT2S")]).await;
    for order in 1..=3 {
        t.backend.order(order, "alice", "10.00");
        t.pay(
            &client("alice"),
            order,
            SETTLES,
            &format!("key-isolated-{order}"),
        )
        .await;
        // Order 1 settles first.
        t.advance(TimeDelta::milliseconds(1));
    }
    sqlx::query(
        "CREATE FUNCTION refuse_order_1() RETURNS trigger AS $$ BEGIN IF NEW.order_id = 1 THEN RAISE EXCEPTION 'disk full'; END IF; RETURN NEW; END $$ LANGUAGE plpgsql",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER refuse_order_1 BEFORE UPDATE ON payments FOR EACH ROW EXECUTE FUNCTION refuse_order_1()",
    )
    .execute(&t.pool)
    .await
    .unwrap();
    t.advance(TimeDelta::seconds(2));
    assert_eq!(t.settle().await, 2);
    assert_eq!(t.backend.results().len(), 2);
    assert_eq!(
        t.scalar_i64("SELECT count(*) FROM payments WHERE status = 'PROCESSING'")
            .await,
        1
    );
}
