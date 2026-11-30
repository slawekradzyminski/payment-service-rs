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
}
