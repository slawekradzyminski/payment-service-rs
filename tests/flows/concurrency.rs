//! Concurrent submissions (Java `ConcurrentPaymentFlowTest`): the per-order lock row and the pool
//! of three connections.

use std::sync::Arc;

use futures_util::future::join_all;

use crate::support::*;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_first_payments_at_once_do_not_starve_the_connection_pool() {
    let t = Arc::new(TestApp::new().await);
    for order in 1..=12 {
        t.backend.order(order, "alice", "10.00");
    }
    let started = std::time::Instant::now();
    let responses = join_all((1..=12).map(|order| {
        let t = t.clone();
        async move {
            t.pay(
                &client("alice"),
                order,
                VISA,
                &format!("key-concurrent-{order}"),
            )
            .await
            .status
        }
    }))
    .await;
    assert!(responses.iter().all(|s| *s == 201), "{responses:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(t.scalar_i64("SELECT count(*) FROM payments").await, 12);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_double_submit_with_the_same_key_creates_one_payment_and_replays_it() {
    let t = Arc::new(TestApp::new().await);
    t.backend.order(1, "alice", "10.00");
    let responses = join_all((0..6).map(|_| {
        let t = t.clone();
        async move { t.pay(&client("alice"), 1, VISA, "key-double-submit").await }
    }))
    .await;
    let mut statuses: Vec<u16> = responses.iter().map(|r| r.status.as_u16()).collect();
    statuses.sort_unstable();
    assert_eq!(statuses, vec![200, 200, 200, 200, 200, 201]);
    let ids: std::collections::HashSet<_> =
        responses.iter().map(|r| r.body["id"].to_string()).collect();
    assert_eq!(ids.len(), 1);
    assert_eq!(t.scalar_i64("SELECT count(*) FROM payments").await, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_different_attempts_cannot_both_become_active() {
    let t = Arc::new(TestApp::new().await);
    t.backend.order(1, "alice", "10.00");
    let responses = join_all((0..5).map(|n| {
        let t = t.clone();
        async move {
            t.pay(&client("alice"), 1, SETTLES, &format!("key-attempt-{n}"))
                .await
                .status
                .as_u16()
        }
    }))
    .await;
    assert_eq!(
        responses.iter().filter(|s| **s == 201).count(),
        1,
        "{responses:?}"
    );
    assert_eq!(
        responses.iter().filter(|s| **s == 409).count(),
        4,
        "{responses:?}"
    );
    assert_eq!(t.scalar_i64("SELECT count(*) FROM payments").await, 1);
}
