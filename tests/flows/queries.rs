//! Reading payments (Java `PaymentQueryFlowTest`).

use chrono::TimeDelta;
use serde_json::json;

use crate::support::*;

#[tokio::test]
async fn the_owner_and_admins_see_a_payment_others_get_not_found() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let id = t.pay(&client("alice"), 1, VISA, "key-query-1").await.body["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let path = format!("/api/v1/payments/{id}");
    assert_eq!(t.get(&path, &client("alice")).await.status, 200);
    assert_eq!(t.get(&path, &admin()).await.status, 200);
    let other = t.get(&path, &client("bob")).await;
    assert_eq!(
        (other.status.as_u16(), other.body.clone()),
        (404, json!({"message": "Payment not found"}))
    );
    let missing = t
        .get(
            "/api/v1/payments/00000000-0000-0000-0000-000000000009",
            &client("alice"),
        )
        .await;
    assert_eq!(missing.status, 404);
}

#[tokio::test]
async fn order_payments_are_listed_newest_first() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let first = t.pay(&client("alice"), 1, DECLINED, "key-list-1").await;
    t.advance(TimeDelta::seconds(1));
    let second = t.pay(&client("alice"), 1, VISA, "key-list-2").await;
    let listed = t.get("/api/v1/orders/1/payments", &client("alice")).await;
    assert_eq!(listed.status, 200);
    let ids: Vec<_> = listed
        .body
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].clone())
        .collect();
    assert_eq!(
        ids,
        vec![second.body["id"].clone(), first.body["id"].clone()]
    );
    assert_eq!(
        t.get("/api/v1/orders/1/payments", &admin())
            .await
            .body
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn order_payments_need_an_existing_own_order() {
    let t = TestApp::new().await;
    t.backend.order(1, "alice", "10.00");
    let other = t.get("/api/v1/orders/1/payments", &client("bob")).await;
    assert_eq!(
        (other.status.as_u16(), other.body.clone()),
        (404, json!({"message": "Order not found"}))
    );
    assert_eq!(
        t.get("/api/v1/orders/77/payments", &client("alice"))
            .await
            .status,
        404
    );
    assert_eq!(
        t.get("/api/v1/orders/1/payments", &client("alice"))
            .await
            .body,
        json!([])
    );
    let bad = t.get("/api/v1/orders/x/payments", &client("alice")).await;
    assert_eq!(bad.body, json!({"message": "Invalid value for orderId"}));
    t.backend.set_order_lookups_down(true);
    assert_eq!(
        t.get("/api/v1/orders/1/payments", &client("alice"))
            .await
            .status,
        503
    );
}

#[tokio::test]
async fn admins_list_all_payments_newest_first_with_status_filter_and_paging() {
    let t = TestApp::new().await;
    for order in 1..=5 {
        t.backend.order(order, "alice", "10.00");
        let card = if order % 2 == 0 { DECLINED } else { VISA };
        t.pay(&client("alice"), order, card, &format!("key-admin-{order}"))
            .await;
        t.advance(TimeDelta::seconds(1));
    }
    let page = t
        .get("/api/v1/admin/payments?size=2&page=1", &admin())
        .await;
    assert_eq!(page.status, 200);
    assert_eq!(page.body["pageNumber"], 1);
    assert_eq!(page.body["pageSize"], 2);
    assert_eq!(page.body["totalElements"], 5);
    assert_eq!(page.body["totalPages"], 3);
    let orders: Vec<_> = page.body["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["orderId"].as_i64().unwrap())
        .collect();
    assert_eq!(orders, vec![3, 2]);
    let failed = t
        .get("/api/v1/admin/payments?status=FAILED", &admin())
        .await;
    assert_eq!(failed.body["totalElements"], 2);
    let clamped = t
        .get("/api/v1/admin/payments?page=-1&size=0", &admin())
        .await;
    assert_eq!(
        (
            clamped.body["pageNumber"].clone(),
            clamped.body["pageSize"].clone()
        ),
        (json!(0), json!(1))
    );
    let empty = t
        .get("/api/v1/admin/payments?status=REFUNDED", &admin())
        .await;
    assert_eq!(
        empty.body,
        json!({"content": [], "pageNumber": 0, "pageSize": 20, "totalElements": 0, "totalPages": 0})
    );
}

#[tokio::test]
async fn the_admin_list_is_admin_only_and_rejects_an_unknown_status() {
    let t = TestApp::new().await;
    let forbidden = t.get("/api/v1/admin/payments", &client("alice")).await;
    assert_eq!(
        (forbidden.status.as_u16(), forbidden.body.clone()),
        (403, json!({"message": "Access denied"}))
    );
    let unknown = t.get("/api/v1/admin/payments?status=LOST", &admin()).await;
    assert_eq!(
        (unknown.status.as_u16(), unknown.body.clone()),
        (400, json!({"message": "Invalid value for status"}))
    );
}
