//! An in-memory stand-in for the backend's internal API (the Java tests' `FakeBackend`): JWKS,
//! order snapshots, the payment-result rules of the contract (signature check, idempotency per
//! requestId, the amount-due check, 409 "Order is not payable") and an event feed. It runs as
//! a real HTTP server, so the service's own `BackendClient` is exercised too, and records every
//! call with its correlation headers.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

pub const SERVICE_TOKEN: &str = "test-service-token";
pub const WEBHOOK_SECRET: &str = "test-webhook-secret";

#[derive(Debug, Clone)]
pub struct Order {
    pub id: i64,
    pub username: String,
    pub status: String,
    pub total_amount: String,
    pub amount_due: Option<String>,
    pub reservation_expires_at: Option<String>,
    /// The payment that paid it, once a CAPTURED result was applied.
    pub paid_by: Option<String>,
}

/// One call the backend received.
#[derive(Debug, Clone)]
pub struct Call {
    pub method: String,
    pub path: String,
    pub request_id: Option<String>,
    pub traceparent: Option<String>,
    pub service_token: Option<String>,
    pub signature: Option<String>,
    pub body: String,
    /// The answer's status.
    pub status: u16,
}

#[derive(Debug, Default)]
struct Inner {
    orders: HashMap<i64, Order>,
    /// requestId -> the answer given the first time.
    results: HashMap<String, (u16, Value)>,
    /// Statuses to answer result notifications with before applying the rules.
    forced_results: VecDeque<(u16, Value)>,
    events: Vec<Value>,
    feed_down: bool,
    order_lookups_down: bool,
    jwks_down: bool,
    calls: Vec<Call>,
    jwks: Value,
}

#[derive(Clone)]
pub struct FakeBackend {
    inner: Arc<Mutex<Inner>>,
    pub url: String,
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned)
}

impl FakeBackend {
    pub async fn start(jwks: Value) -> Self {
        let inner = Arc::new(Mutex::new(Inner {
            jwks,
            ..Inner::default()
        }));
        let router = Router::new()
            .route("/internal/v1/jwks.json", get(jwks_handler))
            .route("/internal/v1/orders/{id}", get(order_handler))
            .route("/internal/v1/orders/{id}/payment", post(result_handler))
            .route("/internal/v1/events", get(events_handler))
            .with_state(inner.clone());
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { inner, url }
    }

    fn with<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        f(&mut self.inner.lock().unwrap())
    }

    /// A PENDING order of `username` with `amount` as total and amount due.
    pub fn order(&self, id: i64, username: &str, amount: &str) {
        self.put_order(Order {
            id,
            username: username.into(),
            status: "PENDING".into(),
            total_amount: amount.into(),
            amount_due: Some(amount.into()),
            reservation_expires_at: None,
            paid_by: None,
        });
    }

    pub fn put_order(&self, order: Order) {
        self.with(|inner| inner.orders.insert(order.id, order));
    }

    pub fn order_state(&self, id: i64) -> Order {
        self.with(|inner| inner.orders[&id].clone())
    }

    pub fn set_order_status(&self, id: i64, status: &str) {
        self.with(|inner| inner.orders.get_mut(&id).unwrap().status = status.into());
    }

    pub fn set_jwks(&self, jwks: Value) {
        self.with(|inner| inner.jwks = jwks);
    }

    /// The next `count` result notifications are answered with `status` (and `message`).
    pub fn fail_results(&self, status: u16, message: &str, count: usize) {
        self.with(|inner| {
            for _ in 0..count {
                inner
                    .forced_results
                    .push_back((status, json!({"message": message})));
            }
        });
    }

    pub fn set_feed_down(&self, down: bool) {
        self.with(|inner| inner.feed_down = down);
    }

    pub fn set_jwks_down(&self, down: bool) {
        self.with(|inner| inner.jwks_down = down);
    }

    pub fn set_order_lookups_down(&self, down: bool) {
        self.with(|inner| inner.order_lookups_down = down);
    }

    /// Appends an event to the feed with the next sequence; returns the sequence.
    pub fn publish(&self, mut event: Value) -> i64 {
        self.with(|inner| {
            let sequence = inner.events.len() as i64 + 1;
            if event.get("sequence").is_none() {
                event["sequence"] = json!(sequence);
            }
            inner.events.push(event);
            sequence
        })
    }

    pub fn calls(&self) -> Vec<Call> {
        self.with(|inner| inner.calls.clone())
    }

    /// Result notifications received, in order.
    pub fn results(&self) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|c| c.method == "POST" && c.path.ends_with("/payment"))
            .collect()
    }

    pub fn clear_calls(&self) {
        self.with(|inner| inner.calls.clear());
    }
}

type Shared = Arc<Mutex<Inner>>;

fn record(
    inner: &mut Inner,
    method: &str,
    path: String,
    headers: &HeaderMap,
    body: &str,
    status: u16,
) {
    inner.calls.push(Call {
        method: method.into(),
        path,
        request_id: header(headers, "x-request-id"),
        traceparent: header(headers, "traceparent"),
        service_token: header(headers, "x-service-token"),
        signature: header(headers, "x-payment-signature"),
        body: body.into(),
        status,
    });
}

fn answer(status: u16, body: &Value) -> Response {
    (
        StatusCode::from_u16(status).unwrap(),
        axum::Json(body.clone()),
    )
        .into_response()
}

async fn jwks_handler(State(inner): State<Shared>, headers: HeaderMap) -> Response {
    let mut inner = inner.lock().unwrap();
    let down = inner.jwks_down;
    record(
        &mut inner,
        "GET",
        "/internal/v1/jwks.json".into(),
        &headers,
        "",
        if down { 503 } else { 200 },
    );
    if down {
        return answer(503, &json!({"message": "down"}));
    }
    answer(200, &inner.jwks.clone())
}

async fn order_handler(
    State(inner): State<Shared>,
    Path(id): Path<i64>,
    headers: HeaderMap,
) -> Response {
    let mut inner = inner.lock().unwrap();
    let path = format!("/internal/v1/orders/{id}");
    if inner.order_lookups_down {
        record(&mut inner, "GET", path, &headers, "", 503);
        return answer(503, &json!({"message": "down"}));
    }
    let Some(order) = inner.orders.get(&id).cloned() else {
        record(&mut inner, "GET", path, &headers, "", 404);
        return answer(404, &json!({"message": "Order not found"}));
    };
    record(&mut inner, "GET", path, &headers, "", 200);
    let mut body: Value = json!({
        "id": order.id,
        "username": order.username,
        "status": order.status,
        "totalAmount": serde_json::from_str::<Value>(&order.total_amount).unwrap(),
        "items": [{"productId": 1, "quantity": 1}],
    });
    if let Some(due) = &order.amount_due {
        body["amountDue"] = serde_json::from_str(due).unwrap();
    }
    if let Some(at) = &order.reservation_expires_at {
        body["reservationExpiresAt"] = json!(at);
    }
    answer(200, &body)
}

fn valid_signature(header: Option<&str>, body: &str) -> bool {
    let Some(header) = header else { return false };
    let Some((t, v1)) = header
        .strip_prefix("t=")
        .and_then(|rest| rest.split_once(",v1="))
    else {
        return false;
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(WEBHOOK_SECRET.as_bytes()).unwrap();
    mac.update(format!("{t}.{body}").as_bytes());
    hex::encode(mac.finalize().into_bytes()) == v1
}

async fn result_handler(
    State(inner): State<Shared>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let mut inner = inner.lock().unwrap();
    let text = String::from_utf8(body.to_vec()).unwrap();
    let path = format!("/internal/v1/orders/{id}/payment");
    let (status, response) = apply_result(&mut inner, id, &headers, &text);
    record(&mut inner, "POST", path, &headers, &text, status);
    answer(status, &response)
}

fn apply_result(inner: &mut Inner, id: i64, headers: &HeaderMap, text: &str) -> (u16, Value) {
    if let Some(forced) = inner.forced_results.pop_front() {
        return forced;
    }
    if header(headers, "x-service-token").as_deref() != Some(SERVICE_TOKEN)
        || !valid_signature(header(headers, "x-payment-signature").as_deref(), text)
    {
        return (401, json!({"message": "Invalid payment signature"}));
    }
    let result: Value = serde_json::from_str(text).unwrap();
    let request_id = result["requestId"].as_str().unwrap().to_owned();
    if let Some(earlier) = inner.results.get(&request_id) {
        return earlier.clone();
    }
    let Some(order) = inner.orders.get_mut(&id) else {
        return (404, json!({"message": "Order not found"}));
    };
    let answer = if result["status"] == "CAPTURED" {
        let payment = result["paymentId"].as_str().unwrap().to_owned();
        let due: rust_decimal::Decimal = order
            .amount_due
            .as_deref()
            .unwrap_or(&order.total_amount)
            .parse()
            .unwrap();
        let amount: rust_decimal::Decimal = result["amount"].to_string().parse().unwrap();
        if order.paid_by.as_deref() == Some(payment.as_str()) {
            (200, json!({"orderId": id, "orderStatus": order.status}))
        } else if order.status != "PENDING" || order.paid_by.is_some() {
            (409, json!({"message": "Order is not payable"}))
        } else if amount != due {
            (
                422,
                json!({"message": "Payment amount does not match the amount due"}),
            )
        } else {
            order.status = "PAID".into();
            order.paid_by = Some(payment);
            (200, json!({"orderId": id, "orderStatus": "PAID"}))
        }
    } else {
        (200, json!({"orderId": id, "orderStatus": order.status}))
    };
    inner.results.insert(request_id, answer.clone());
    answer
}

async fn events_handler(
    State(inner): State<Shared>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let mut inner = inner.lock().unwrap();
    let path = format!(
        "/internal/v1/events?after={}&limit={}&types={}",
        query.get("after").cloned().unwrap_or_default(),
        query.get("limit").cloned().unwrap_or_default(),
        query.get("types").cloned().unwrap_or_default()
    );
    if inner.feed_down {
        record(&mut inner, "GET", path, &headers, "", 503);
        return answer(503, &json!({"message": "down"}));
    }
    let after: i64 = query.get("after").and_then(|a| a.parse().ok()).unwrap_or(0);
    let limit: usize = query
        .get("limit")
        .and_then(|l| l.parse().ok())
        .unwrap_or(100);
    let types: Vec<String> = query
        .get("types")
        .map(|t| t.split(',').map(ToOwned::to_owned).collect())
        .unwrap_or_default();
    let mut matched = Vec::new();
    let mut next_cursor = after;
    let mut has_more = false;
    for event in inner
        .events
        .iter()
        .filter(|e| e["sequence"].as_i64().unwrap() > after)
    {
        let wanted = types.is_empty() || types.iter().any(|t| event["type"] == t.as_str());
        if matched.len() == limit {
            has_more |= wanted;
            if has_more {
                break;
            }
            continue;
        }
        next_cursor = event["sequence"].as_i64().unwrap();
        if wanted {
            matched.push(event.clone());
        }
    }
    record(&mut inner, "GET", path, &headers, "", 200);
    answer(
        200,
        &json!({"events": matched, "nextCursor": next_cursor, "hasMore": has_more}),
    )
}
