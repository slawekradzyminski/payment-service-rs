//! The backend's internal API (`/internal/v1`), with the service token and the correlation
//! headers on every call: the same `X-Request-Id` and a child `traceparent` (hand-built with
//! tracing off, the CLIENT span's with it on). A 4xx keeps its status and the backend's
//! `message`; anything else (no response, 5xx, a rejected service token, an unreadable body) is
//! 503 "Backend unavailable", with the backend's status kept for the outbox's retry decision.
//! Every call is capped at the connect plus the read timeout (2 s + 10 s) overall.

use std::sync::Arc;
use std::time::Instant;

use axum::http::StatusCode;
use chrono::{DateTime, TimeZone, Utc};
use reqwest::Method;
use rust_decimal::Decimal;
use serde_json::Value;
use uuid::Uuid;

use crate::correlation::{self, Correlation};
use crate::error::BackendError;
use crate::lenient;
use crate::metrics::Metrics;
use crate::telemetry::Telemetry;

pub const SERVICE_TOKEN_HEADER: &str = "X-Service-Token";
pub const SIGNATURE_HEADER: &str = "X-Payment-Signature";

/// Backend order status; only PENDING orders are payable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderStatus {
    Pending,
    Paid,
    Shipped,
    Delivered,
    Cancelled,
}

impl OrderStatus {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "PENDING" => Some(Self::Pending),
            "PAID" => Some(Self::Paid),
            "SHIPPED" => Some(Self::Shipped),
            "DELIVERED" => Some(Self::Delivered),
            "CANCELLED" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

/// The fields read from `GET /internal/v1/orders/{id}`; the backend sends more, which are ignored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalOrder {
    pub id: Option<i64>,
    pub username: Option<String>,
    pub status: Option<OrderStatus>,
    pub total_amount: Option<Decimal>,
    /// What is still to pay by card; older backends omit it and `total_amount` applies.
    pub amount_due: Option<Decimal>,
    /// When the stock reservation runs out (backend 3.21.0+); `None` never expires.
    pub reservation_expires_at: Option<DateTime<Utc>>,
}

impl InternalOrder {
    /// `amount_due` when present, else `total_amount`.
    #[must_use]
    pub fn payable_amount(&self) -> Option<Decimal> {
        self.amount_due.or(self.total_amount)
    }

    /// True when the reservation has a limit that is not after `now` (the backend expires at `<=`).
    #[must_use]
    pub fn reservation_expired(&self, now: DateTime<Utc>) -> bool {
        self.reservation_expires_at.is_some_and(|at| at <= now)
    }

    fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let status = match object.get("status") {
            None | Some(Value::Null) => None,
            Some(Value::String(name)) => Some(OrderStatus::parse(name)?),
            Some(_) => return None,
        };
        Some(Self {
            id: lenient::long(object.get("id")).ok()?,
            username: lenient::string(object.get("username")).ok()?,
            status,
            total_amount: lenient::decimal(object.get("totalAmount")).ok()?,
            amount_due: lenient::decimal(object.get("amountDue")).ok()?,
            reservation_expires_at: instant(object.get("reservationExpiresAt")).ok()?,
        })
    }
}

/// Jackson's `Instant`: an ISO-8601 instant or offset date-time, or epoch seconds.
fn instant(value: Option<&Value>) -> Result<Option<DateTime<Utc>>, lenient::TypeError> {
    let error = |_| lenient::TypeError;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => DateTime::parse_from_rfc3339(text.trim())
            .map(|at| Some(at.to_utc()))
            .map_err(error),
        Some(Value::Number(number)) => {
            let seconds = lenient::parse_decimal(&number.to_string())?;
            let whole = i64::try_from(seconds.trunc()).map_err(|_| lenient::TypeError)?;
            let nanos =
                u32::try_from(((seconds - seconds.trunc()) * Decimal::from(1_000_000_000)).trunc())
                    .map_err(|_| lenient::TypeError)?;
            Utc.timestamp_opt(whole, nanos)
                .single()
                .map(Some)
                .ok_or(lenient::TypeError)
        }
        Some(_) => Err(lenient::TypeError),
    }
}

/// A verification key from `GET /internal/v1/jwks.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Jwk {
    pub kty: Option<String>,
    pub kid: Option<String>,
    pub alg: Option<String>,
    pub n: Option<String>,
    pub e: Option<String>,
}

/// One domain event of the feed (or one broker message body).
#[derive(Debug, Clone, PartialEq)]
pub struct FeedEvent {
    pub sequence: i64,
    pub id: Option<Uuid>,
    pub kind: Option<String>,
    pub order_id: Option<i64>,
    pub data: Value,
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    pub span_id: Option<String>,
}

impl FeedEvent {
    /// Binds one event object as Jackson binds the Java record.
    ///
    /// # Errors
    /// The value is not an object or a field has the wrong type.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let object = value.as_object().ok_or("event is not a JSON object")?;
        let field = |name: &str| object.get(name);
        let bad = |name: &str| format!("field {name} has the wrong type");
        let id = match lenient::string(field("id")).map_err(|_| bad("id"))? {
            None => None,
            Some(text) => Some(parse_uuid(&text).ok_or_else(|| bad("id"))?),
        };
        Ok(Self {
            sequence: lenient::long(field("sequence"))
                .map_err(|_| bad("sequence"))?
                .unwrap_or(0),
            id,
            kind: lenient::string(field("type")).map_err(|_| bad("type"))?,
            order_id: lenient::long(field("orderId")).map_err(|_| bad("orderId"))?,
            data: field("data").cloned().unwrap_or(Value::Null),
            request_id: lenient::string(field("requestId")).map_err(|_| bad("requestId"))?,
            trace_id: lenient::string(field("traceId")).map_err(|_| bad("traceId"))?,
            span_id: lenient::string(field("spanId")).map_err(|_| bad("spanId"))?,
        })
    }
}

/// A UUID in its canonical 36-character form, any case (Jackson's `UUIDDeserializer`).
#[must_use]
pub fn parse_uuid(text: &str) -> Option<Uuid> {
    (text.len() == 36)
        .then(|| Uuid::parse_str(text).ok())
        .flatten()
}

/// Body of `GET /internal/v1/events`.
#[derive(Debug, Clone, PartialEq)]
pub struct FeedPage {
    pub events: Vec<FeedEvent>,
    /// The `after` value of the next request; may lie beyond the last event returned.
    pub next_cursor: i64,
    pub has_more: bool,
}

#[derive(Clone)]
pub struct BackendClient {
    http: reqwest::Client,
    base_url: String,
    service_token: Option<String>,
    telemetry: Telemetry,
    metrics: Arc<Metrics>,
}

impl std::fmt::Debug for BackendClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BackendClient")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

struct Call<'a> {
    method: Method,
    path: String,
    uri_template: &'a str,
    body: Option<(&'a str, &'a str)>,
}

impl BackendClient {
    /// # Panics
    /// The HTTP client cannot be built (no TLS is configured, so this does not happen).
    #[must_use]
    pub fn new(
        base_url: &str,
        service_token: &str,
        connect_timeout: std::time::Duration,
        read_timeout: std::time::Duration,
        telemetry: Telemetry,
        metrics: Arc<Metrics>,
    ) -> Self {
        // The read timeout restarts with every chunk, so a backend that trickles its answer
        // could hold a call (and the request or job behind it) open indefinitely; the overall
        // timeout caps a whole call at connect + read.
        let http = reqwest::Client::builder()
            .connect_timeout(connect_timeout)
            .read_timeout(read_timeout)
            .timeout(connect_timeout + read_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .build()
            .expect("HTTP client");
        let service_token = if service_token.trim().is_empty() {
            tracing::warn!(
                "payment.service-token is blank: backend calls are sent without X-Service-Token"
            );
            None
        } else {
            Some(service_token.to_owned())
        };
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_owned(),
            service_token,
            telemetry,
            metrics,
        }
    }

    /// Order snapshot (`GET /internal/v1/orders/{id}`).
    ///
    /// # Errors
    /// A backend 4xx (status and message kept) or unavailability (503).
    pub async fn get_order(&self, order_id: i64) -> Result<InternalOrder, BackendError> {
        let body = self
            .call(Call {
                method: Method::GET,
                path: format!("/internal/v1/orders/{order_id}"),
                uri_template: "/internal/v1/orders/{id}",
                body: None,
            })
            .await?;
        required(&body).and_then(|value| InternalOrder::from_json(&value).ok_or_else(unreadable))
    }

    /// Delivers a payment result (`POST /internal/v1/orders/{id}/payment`); `raw_body` goes on the
    /// wire byte for byte, because `signature` covers exactly those bytes.
    ///
    /// # Errors
    /// A backend 4xx or unavailability.
    pub async fn send_payment_result(
        &self,
        order_id: i64,
        raw_body: &str,
        signature: &str,
    ) -> Result<(), BackendError> {
        let body = self
            .call(Call {
                method: Method::POST,
                path: format!("/internal/v1/orders/{order_id}/payment"),
                uri_template: "/internal/v1/orders/{id}/payment",
                body: Some((raw_body, signature)),
            })
            .await?;
        // An empty answer still counts as delivered; a body must at least be JSON.
        if !body.is_empty() && serde_json::from_slice::<Value>(&body).is_err() {
            return Err(unreadable());
        }
        Ok(())
    }

    /// The backend's access-token verification keys.
    ///
    /// # Errors
    /// A backend 4xx or unavailability.
    pub async fn jwks(&self) -> Result<Vec<Jwk>, BackendError> {
        let body = self
            .call(Call {
                method: Method::GET,
                path: "/internal/v1/jwks.json".to_owned(),
                uri_template: "/internal/v1/jwks.json",
                body: None,
            })
            .await?;
        let value = required(&body)?;
        let keys = match value.get("keys") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(keys)) => keys.clone(),
            Some(_) => return Err(unreadable()),
        };
        keys.iter()
            .map(|key| {
                let text = |name: &str| lenient::string(key.get(name)).map_err(|_| unreadable());
                Ok(Jwk {
                    kty: text("kty")?,
                    kid: text("kid")?,
                    alg: text("alg")?,
                    n: text("n")?,
                    e: text("e")?,
                })
            })
            .collect()
    }

    /// One page of the domain event feed: events after `after`, at most `limit`, of `types`.
    ///
    /// # Errors
    /// A backend 4xx or unavailability.
    pub async fn events(
        &self,
        after: i64,
        limit: u32,
        types: &[&str],
    ) -> Result<FeedPage, BackendError> {
        let body = self
            .call(Call {
                method: Method::GET,
                path: format!(
                    "/internal/v1/events?after={after}&limit={limit}&types={}",
                    types.join(",")
                ),
                uri_template: "none",
                body: None,
            })
            .await?;
        let value = required(&body)?;
        let events = match value.get("events") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(events)) => events
                .iter()
                .map(FeedEvent::from_json)
                .collect::<Result<_, _>>()
                .map_err(|_| unreadable())?,
            Some(_) => return Err(unreadable()),
        };
        Ok(FeedPage {
            events,
            next_cursor: lenient::long(value.get("nextCursor"))
                .map_err(|_| unreadable())?
                .unwrap_or(0),
            has_more: value
                .get("hasMore")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }

    async fn call(&self, call: Call<'_>) -> Result<Vec<u8>, BackendError> {
        let current = correlation::current();
        let request_id = current
            .request_id
            .clone()
            .unwrap_or_else(correlation::new_request_id);
        let name = format!("http {}", call.method.as_str().to_lowercase());
        let (mut span, traceparent) = match self.telemetry.client(&name, &current) {
            Some((span, header)) => (Some(span), header),
            None => (None, hand_built_child(&current)),
        };
        let mut request = self
            .http
            .request(
                call.method.clone(),
                format!("{}{}", self.base_url, call.path),
            )
            .header("Accept", "application/json")
            .header("X-Request-Id", request_id)
            .header("traceparent", traceparent);
        if let Some(token) = &self.service_token {
            request = request.header(SERVICE_TOKEN_HEADER, token);
        }
        if let Some((raw, signature)) = call.body {
            request = request
                .header("Content-Type", "application/json")
                .header(SIGNATURE_HEADER, signature)
                .body(raw.to_owned());
        }
        let started = Instant::now();
        let outcome = async {
            let response = request.send().await?;
            let status = response.status().as_u16();
            let body = response.bytes().await?;
            Ok::<_, reqwest::Error>((status, body.to_vec()))
        }
        .await;
        let method = call.method.as_str();
        match outcome {
            Err(error) => {
                self.metrics
                    .record_client(method, call.uri_template, 0, started.elapsed());
                if let Some(span) = &mut span {
                    span.error(&error);
                }
                tracing::error!(
                    "Backend internal API is unreachable: {}",
                    root_cause(&error)
                );
                Err(BackendError::unavailable(0))
            }
            Ok((status, body)) => {
                self.metrics
                    .record_client(method, call.uri_template, status, started.elapsed());
                if let Some(span) = &mut span {
                    span.tag("http.response.status_code", status);
                    if status >= 400 {
                        span.error(&format!("HTTP {status}"));
                    }
                }
                if status >= 400 {
                    Err(map_error(status, &body))
                } else {
                    Ok(body)
                }
            }
        }
    }
}

/// With tracing off: the same trace id (or a new one) under a new parent id for this call.
fn hand_built_child(current: &Correlation) -> String {
    let trace_id = current
        .trace_id
        .clone()
        .unwrap_or_else(correlation::new_trace_id);
    correlation::traceparent(&trace_id, &correlation::new_span_id())
}

fn root_cause(error: &reqwest::Error) -> String {
    let mut source: &dyn std::error::Error = error;
    while let Some(next) = source.source() {
        source = next;
    }
    format!("{error} ({source})")
}

fn unreadable() -> BackendError {
    tracing::error!("Backend internal API is unreachable: Backend returned an unreadable body");
    BackendError::unavailable(0)
}

fn required(body: &[u8]) -> Result<Value, BackendError> {
    if body.is_empty() {
        tracing::error!("Backend internal API is unreachable: Backend returned an empty body");
        return Err(BackendError::unavailable(0));
    }
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Null) => {
            tracing::error!("Backend internal API is unreachable: Backend returned an empty body");
            Err(BackendError::unavailable(0))
        }
        Ok(value) => Ok(value),
        Err(_) => Err(unreadable()),
    }
}

/// `BackendErrorMapper.fromResponse`.
#[must_use]
pub fn map_error(status: u16, body: &[u8]) -> BackendError {
    if status == 401 {
        // The caller's JWT is not forwarded, so a 401 means our service token or signature was rejected.
        tracing::error!(
            "Backend rejected the payment service token or signature; check PAYMENT_SERVICE_TOKEN and PAYMENT_WEBHOOK_SECRET"
        );
        return BackendError::unavailable(401);
    }
    if !(400..500).contains(&status) {
        tracing::error!("Backend internal API failed with status {status}");
        return BackendError::unavailable(status);
    }
    let http_status = StatusCode::from_u16(status)
        .ok()
        .filter(|s| s.canonical_reason().is_some())
        .unwrap_or(StatusCode::BAD_REQUEST);
    BackendError {
        status: http_status,
        message: message(body, http_status),
        backend_status: status,
    }
}

fn message(body: &[u8], status: StatusCode) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        })
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| {
            status
                .canonical_reason()
                .unwrap_or("Bad Request")
                .to_owned()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn client_errors_keep_status_and_message() {
        let error = map_error(409, br#"{"message":"Order is not payable"}"#);
        assert_eq!(error.status, StatusCode::CONFLICT);
        assert_eq!(error.message, "Order is not payable");
        assert_eq!(error.backend_status, 409);
        assert!(!error.is_transient());
    }

    #[test]
    fn unusable_bodies_fall_back_to_the_reason_phrase() {
        assert_eq!(map_error(404, b"").message, "Not Found");
        assert_eq!(map_error(404, b"<html>").message, "Not Found");
        assert_eq!(map_error(404, br#"{"message":" "}"#).message, "Not Found");
        assert_eq!(map_error(404, br#"{"message":5}"#).message, "Not Found");
    }

    #[test]
    fn a_non_standard_client_status_is_kept_as_bad_request() {
        let error = map_error(499, b"");
        assert_eq!(
            (error.status, error.backend_status),
            (StatusCode::BAD_REQUEST, 499)
        );
        assert_eq!(error.message, "Bad Request");
    }

    #[tokio::test]
    async fn a_trickling_answer_is_cut_off_by_the_overall_timeout() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n")
                .await;
            // One byte every 50 ms never trips the 300 ms read timeout.
            for _ in 0..100 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                if socket.write_all(b" ").await.is_err() {
                    return;
                }
            }
        });
        let client = BackendClient::new(
            &format!("http://{address}"),
            "token",
            std::time::Duration::from_millis(200),
            std::time::Duration::from_millis(300),
            Telemetry::disabled(),
            Arc::new(Metrics::new()),
        );
        let started = Instant::now();
        let error = client.get_order(1).await.unwrap_err();
        assert_eq!(error, BackendError::unavailable(0));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn server_errors_and_a_rejected_token_are_unavailable() {
        for status in [401, 500, 502] {
            let error = map_error(status, br#"{"message":"x"}"#);
            assert_eq!(error, BackendError::unavailable(status));
        }
    }

    #[test]
    fn order_snapshots_are_read_like_jackson_reads_them() {
        let order = InternalOrder::from_json(&json!({
            "id": 42, "username": "client", "status": "PENDING", "totalAmount": 126,
            "amountDue": "100.10", "reservationExpiresAt": "2026-11-29T10:00:00.123Z", "items": []
        }))
        .unwrap();
        assert_eq!(order.payable_amount().unwrap().to_string(), "100.10");
        let at = DateTime::parse_from_rfc3339("2026-11-29T10:00:00.123Z")
            .unwrap()
            .to_utc();
        assert!(order.reservation_expired(at));
        assert!(!order.reservation_expired(at - chrono::TimeDelta::milliseconds(1)));
        let legacy =
            InternalOrder::from_json(&json!({"id": 1, "status": "PAID", "totalAmount": 5}))
                .unwrap();
        assert_eq!(legacy.payable_amount().unwrap().to_string(), "5");
        assert!(!legacy.reservation_expired(Utc::now()));
        assert!(InternalOrder::from_json(&json!({"id": 1, "status": "LOST"})).is_none());
    }

    #[test]
    fn feed_events_bind_with_optional_correlation_ids() {
        let event = FeedEvent::from_json(&json!({
            "sequence": 3, "id": "00000000-0000-0000-0000-0000000000e1", "type": "card-refund.requested",
            "occurredAt": "2026-11-10T12:00:00Z", "orderId": 101, "data": {"amount": 1}
        }))
        .unwrap();
        assert_eq!(event.sequence, 3);
        assert_eq!(event.kind.as_deref(), Some("card-refund.requested"));
        assert_eq!(event.request_id, None);
        assert!(FeedEvent::from_json(&json!({"id": "not-a-uuid"})).is_err());
        assert_eq!(parse_uuid("00000000000000000000000000000000"), None);
    }

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::sync::mpsc;

    /// A local backend that answers every request with `status` and `body` and hands over
    /// each raw request it read.
    async fn stub(status: u16, body: &'static str) -> (String, mpsc::UnboundedReceiver<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut raw = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let read = socket.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    raw.extend_from_slice(&chunk[..read]);
                    let text = String::from_utf8_lossy(&raw).to_string();
                    if let Some((head, rest)) = text.split_once("\r\n\r\n") {
                        let length = head
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|n| n.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if rest.len() >= length {
                            break;
                        }
                    }
                }
                let _ = sender.send(String::from_utf8_lossy(&raw).to_string());
                let response = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (format!("http://{address}/"), receiver)
    }

    fn client(base_url: &str, token: &str) -> BackendClient {
        BackendClient::new(
            base_url,
            token,
            std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(5),
            Telemetry::disabled(),
            Arc::new(Metrics::new()),
        )
    }

    fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    #[tokio::test]
    async fn order_lookups_carry_the_token_and_the_current_correlation_ids() {
        let (url, mut requests) = stub(
            200,
            r#"{"id":5,"username":"u","status":"PENDING","totalAmount":"9.90"}"#,
        )
        .await;
        let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
        let ids = Correlation::open(Some("req-1".into()), Some(trace.into()));
        let order = correlation::scope(ids, client(&url, "svc-token").get_order(5))
            .await
            .unwrap();
        assert_eq!(order.status, Some(OrderStatus::Pending));
        assert_eq!(order.payable_amount().unwrap().to_string(), "9.90");
        let request = requests.recv().await.unwrap();
        assert!(
            request.starts_with("GET /internal/v1/orders/5 HTTP/1.1"),
            "{request}"
        );
        assert_eq!(header(&request, "x-service-token"), Some("svc-token"));
        assert_eq!(header(&request, "x-request-id"), Some("req-1"));
        assert_eq!(header(&request, "accept"), Some("application/json"));
        let parent = correlation::parse_traceparent(header(&request, "traceparent")).unwrap();
        assert_eq!(parent.trace_id, trace);
    }

    #[tokio::test]
    async fn outside_a_scope_new_ids_are_made_and_a_blank_token_is_not_sent() {
        let (url, mut requests) = stub(200, r#"{"id":5}"#).await;
        client(&url, "  ").get_order(5).await.unwrap();
        let request = requests.recv().await.unwrap();
        assert_eq!(header(&request, "x-service-token"), None);
        assert!(correlation::valid_request_id(header(&request, "x-request-id")).is_some());
        assert!(correlation::parse_traceparent(header(&request, "traceparent")).is_some());
    }

    #[tokio::test]
    async fn a_payment_result_is_posted_byte_for_byte_with_its_signature() {
        let (url, mut requests) = stub(200, "").await;
        let body = r#"{"amount":126.00,"note":"zażółć"}"#;
        client(&url, "t")
            .send_payment_result(12, body, "t=1,v1=ab")
            .await
            .unwrap();
        let request = requests.recv().await.unwrap();
        assert!(request.starts_with("POST /internal/v1/orders/12/payment HTTP/1.1"));
        assert_eq!(header(&request, "x-payment-signature"), Some("t=1,v1=ab"));
        assert_eq!(header(&request, "content-type"), Some("application/json"));
        assert!(request.ends_with(&format!("\r\n\r\n{body}")), "{request}");
    }

    #[tokio::test]
    async fn a_payment_result_answer_must_be_empty_or_json() {
        let (url, _requests) = stub(200, r#"{"ok":true}"#).await;
        assert!(
            client(&url, "t")
                .send_payment_result(1, "{}", "s")
                .await
                .is_ok()
        );
        let (url, _requests) = stub(200, "<html>").await;
        assert_eq!(
            client(&url, "t").send_payment_result(1, "{}", "s").await,
            Err(BackendError::unavailable(0))
        );
    }

    #[tokio::test]
    async fn backend_errors_keep_the_status_for_the_retry_decision() {
        let (url, _requests) = stub(404, r#"{"message":"Order not found"}"#).await;
        let error = client(&url, "t").get_order(1).await.unwrap_err();
        assert_eq!(
            (error.status, error.message.as_str(), error.backend_status),
            (StatusCode::NOT_FOUND, "Order not found", 404)
        );
        let (url, _requests) = stub(503, "").await;
        assert_eq!(
            client(&url, "t").send_payment_result(1, "{}", "s").await,
            Err(BackendError::unavailable(503))
        );
    }

    #[tokio::test]
    async fn empty_null_or_unreadable_order_bodies_are_unavailable() {
        for body in ["", "null", "{", "[]", r#"{"id":"x"}"#] {
            let (url, _requests) = stub(200, body).await;
            assert_eq!(
                client(&url, "t").get_order(1).await,
                Err(BackendError::unavailable(0)),
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn an_unreachable_backend_is_unavailable_and_counted() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let metrics = Arc::new(Metrics::new());
        let client = BackendClient::new(
            &format!("http://{address}"),
            "t",
            std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(2),
            Telemetry::disabled(),
            Arc::clone(&metrics),
        );
        assert_eq!(client.jwks().await, Err(BackendError::unavailable(0)));
        let pool = crate::metrics::PoolSnapshot {
            size: 0,
            idle: 0,
            max: 0,
            min: 0,
        };
        assert!(
            metrics
                .render(None, pool)
                .contains("status=\"CLIENT_ERROR\",uri=\"/internal/v1/jwks.json\"")
        );
    }

    #[tokio::test]
    async fn jwks_keys_are_read_leniently() {
        let (url, mut requests) = stub(
            200,
            r#"{"keys":[{"kty":"RSA","kid":"k1","alg":"RS256","n":"abc","e":"AQAB","use":"sig"},{"kid":7}]}"#,
        )
        .await;
        let keys = client(&url, "t").jwks().await.unwrap();
        assert_eq!(
            keys,
            vec![
                Jwk {
                    kty: Some("RSA".into()),
                    kid: Some("k1".into()),
                    alg: Some("RS256".into()),
                    n: Some("abc".into()),
                    e: Some("AQAB".into()),
                },
                Jwk {
                    kty: None,
                    kid: Some("7".into()),
                    alg: None,
                    n: None,
                    e: None,
                }
            ]
        );
        assert!(
            requests
                .recv()
                .await
                .unwrap()
                .starts_with("GET /internal/v1/jwks.json ")
        );
        for (body, expected) in [
            (r#"{"keys":null}"#, Ok(0)),
            ("{}", Ok(0)),
            (r#"{"keys":{}}"#, Err(BackendError::unavailable(0))),
            (
                r#"{"keys":[{"kid":[]}]}"#,
                Err(BackendError::unavailable(0)),
            ),
        ] {
            let (url, _requests) = stub(200, body).await;
            assert_eq!(
                client(&url, "t").jwks().await.map(|keys| keys.len()),
                expected,
                "{body}"
            );
        }
    }

    #[tokio::test]
    async fn an_event_page_is_requested_by_cursor_and_type() {
        let (url, mut requests) = stub(
            200,
            r#"{"events":[{"sequence":4,"id":"00000000-0000-0000-0000-0000000000e1","type":"card-refund.requested","data":{}}],"nextCursor":9,"hasMore":true}"#,
        )
        .await;
        let page = client(&url, "t")
            .events(3, 100, &["a.b", "c.d"])
            .await
            .unwrap();
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].sequence, 4);
        assert_eq!((page.next_cursor, page.has_more), (9, true));
        let request = requests.recv().await.unwrap();
        assert!(
            request.starts_with("GET /internal/v1/events?after=3&limit=100&types=a.b,c.d HTTP/1.1"),
            "{request}"
        );
    }

    #[tokio::test]
    async fn an_event_page_defaults_missing_fields_and_refuses_bad_events() {
        let (url, _requests) = stub(200, "{}").await;
        assert_eq!(
            client(&url, "t").events(0, 1, &[]).await.unwrap(),
            FeedPage {
                events: Vec::new(),
                next_cursor: 0,
                has_more: false
            }
        );
        for body in [
            r#"{"events":{}}"#,
            r#"{"events":[{"id":"nope"}]}"#,
            r#"{"events":[],"nextCursor":"x"}"#,
        ] {
            let (url, _requests) = stub(200, body).await;
            assert_eq!(
                client(&url, "t").events(0, 1, &[]).await,
                Err(BackendError::unavailable(0)),
                "{body}"
            );
        }
    }

    #[test]
    fn client_error_reason_phrases_and_statuses_beyond_4xx() {
        assert_eq!(map_error(418, b"").message, "I'm a teapot");
        assert_eq!(map_error(400, b"").message, "Bad Request");
        let throttled = map_error(429, br#"{"message":"Slow down"}"#);
        assert_eq!(
            (throttled.status, throttled.message.as_str()),
            (StatusCode::TOO_MANY_REQUESTS, "Slow down")
        );
        assert!(throttled.is_transient());
        assert_eq!(map_error(600, b""), BackendError::unavailable(600));
        assert_eq!(
            map_error(403, br#"{"message":"Forbidden"}"#).status,
            StatusCode::FORBIDDEN
        );
    }

    #[test]
    fn order_instants_accept_offsets_epoch_seconds_and_blanks() {
        let expires = |value: Value| {
            InternalOrder::from_json(&json!({"reservationExpiresAt": value}))
                .map(|order| order.reservation_expires_at)
        };
        let at = |text: &str| Some(Some(DateTime::parse_from_rfc3339(text).unwrap().to_utc()));
        assert_eq!(
            expires(json!("2026-11-29T12:00:00+02:00")),
            at("2026-11-29T10:00:00Z")
        );
        assert_eq!(
            expires(serde_json::from_str("1700000000.25").unwrap()),
            at("2023-11-14T22:13:20.25Z")
        );
        assert_eq!(expires(json!(0)), at("1970-01-01T00:00:00Z"));
        assert_eq!(expires(json!(" ")), Some(None));
        assert_eq!(expires(Value::Null), Some(None));
        assert_eq!(expires(json!("2026-11-29")), None);
        assert_eq!(expires(json!(true)), None);
        assert_eq!(expires(json!(1e300)), None);
    }

    #[test]
    fn order_snapshots_refuse_wrong_types() {
        assert_eq!(InternalOrder::from_json(&json!([])), None);
        assert_eq!(InternalOrder::from_json(&json!({"status": 1})), None);
        assert_eq!(
            InternalOrder::from_json(&json!({"status": "pending"})),
            None
        );
        assert_eq!(InternalOrder::from_json(&json!({"id": "x"})), None);
        assert_eq!(InternalOrder::from_json(&json!({"totalAmount": {}})), None);
        let empty = InternalOrder::from_json(&json!({})).unwrap();
        assert_eq!(empty.payable_amount(), None);
        assert_eq!(empty.status, None);
        for (name, status) in [
            ("PAID", OrderStatus::Paid),
            ("SHIPPED", OrderStatus::Shipped),
            ("DELIVERED", OrderStatus::Delivered),
            ("CANCELLED", OrderStatus::Cancelled),
        ] {
            assert_eq!(
                InternalOrder::from_json(&json!({"status": name}))
                    .unwrap()
                    .status,
                Some(status)
            );
        }
    }

    #[test]
    fn an_amount_due_of_zero_still_wins_over_the_total() {
        let order =
            InternalOrder::from_json(&json!({"totalAmount": "10.00", "amountDue": 0})).unwrap();
        assert_eq!(order.payable_amount().unwrap().to_string(), "0");
    }

    #[test]
    fn feed_events_bind_leniently_and_refuse_wrong_types() {
        let event = FeedEvent::from_json(&json!({
            "sequence": "5", "id": "00000000-0000-0000-0000-0000000000E1", "type": 1,
            "requestId": "r", "traceId": "t", "spanId": "s"
        }))
        .unwrap();
        assert_eq!(event.sequence, 5);
        assert_eq!(event.id, Some(Uuid::from_u128(0xe1)));
        assert_eq!(event.kind.as_deref(), Some("1"));
        assert_eq!(event.data, Value::Null);
        assert_eq!(
            (
                event.request_id.as_deref(),
                event.trace_id.as_deref(),
                event.span_id.as_deref()
            ),
            (Some("r"), Some("t"), Some("s"))
        );
        let empty = FeedEvent::from_json(&json!({})).unwrap();
        assert_eq!((empty.sequence, empty.id, empty.kind), (0, None, None));
        assert_eq!(
            FeedEvent::from_json(&json!([])),
            Err("event is not a JSON object".to_owned())
        );
        assert_eq!(
            FeedEvent::from_json(&json!({"sequence": "x"})),
            Err("field sequence has the wrong type".to_owned())
        );
        assert_eq!(
            FeedEvent::from_json(&json!({"id": "1-2-3-4-5"})),
            Err("field id has the wrong type".to_owned())
        );
        assert_eq!(
            FeedEvent::from_json(&json!({"requestId": {}})),
            Err("field requestId has the wrong type".to_owned())
        );
    }

    #[test]
    fn feed_uuids_must_be_canonical() {
        assert!(parse_uuid("4447CD2C-CDA1-4ED9-AA56-D1949A686CD5").is_some());
        assert_eq!(parse_uuid("{4447cd2c-cda1-4ed9-aa56-d1949a686cd5}"), None);
        assert_eq!(
            parse_uuid("urn:uuid:4447cd2c-cda1-4ed9-aa56-d1949a686cd5"),
            None
        );
        assert_eq!(parse_uuid("4447cd2c-cda1-4ed9-aa56-d1949a686cdz"), None);
        assert_eq!(parse_uuid(""), None);
    }

    #[test]
    fn the_hand_built_traceparent_continues_the_current_trace() {
        let trace = "4bf92f3577b34da6a3ce929d0e0e4736";
        let header = hand_built_child(&Correlation::open(None, Some(trace.into())));
        assert_eq!(
            correlation::parse_traceparent(Some(&header))
                .unwrap()
                .trace_id,
            trace
        );
        let fresh = hand_built_child(&Correlation::default());
        assert!(correlation::parse_traceparent(Some(&fresh)).is_some());
    }
}
