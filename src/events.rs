//! Card refunds from the backend's commerce events, delivered by the event feed
//! (`GET /internal/v1/events`, [`EventProcessor::poll`]) or by the broker
//! ([`EventProcessor::process_delivered`], see [`crate::broker`]).
//!
//! Feed: each event is handled in one transaction that books the refund, records the event id in
//! `processed_events` and advances the `event_cursors` row, so a crash never loses or repeats an
//! event. Only a poison event (a malformed payload, an event without an id, or data the database
//! refuses as an integrity violation) is logged at ERROR and skipped; every other failure stops the poll without moving
//! the cursor, and the next poll retries it.
//!
//! Broker: the same handler in one transaction, deduplicated by event id only; the cursor is not
//! used, and every failure is returned so the message is redelivered and finally dead-lettered.

use std::str::FromStr;
use std::sync::Arc;

use rust_decimal::Decimal;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::app::App;
use crate::backend::FeedEvent;
use crate::correlation;
use crate::db;
use crate::error::StoreError;
use crate::lenient;
use crate::model::cents;
use crate::refunds::{self, CardRefundRequest};
use crate::telemetry::Kind;

pub const CONSUMER: &str = "payment-service";
pub const CARD_REFUND_REQUESTED: &str = "card-refund.requested";
const TYPES: [&str; 1] = [CARD_REFUND_REQUESTED];
const PAGE_SIZE: u32 = 100;
/// Upper bound of pages read in one poll, so a long backlog does not monopolise the scheduler.
pub const MAX_PAGES_PER_POLL: usize = 20;
const MAX_REASON_LENGTH: usize = 255;

#[derive(Debug, thiserror::Error)]
pub enum EventError {
    /// The event's content, which no retry can fix (Java's `IllegalArgumentException`).
    #[error("{0}")]
    Malformed(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl EventError {
    /// A malformed payload or an integrity violation: skipped by the feed poller.
    #[must_use]
    pub fn is_poison(&self) -> bool {
        matches!(
            self,
            Self::Malformed(_) | Self::Store(StoreError::Integrity(_))
        )
    }
}

/// `card-refund.requested`, data `{requestId, orderId, amount, reason}`, as a refund request.
///
/// # Errors
/// [`EventError::Malformed`] for a payload without the required fields.
pub fn refund_request(event: &FeedEvent) -> Result<CardRefundRequest, EventError> {
    let malformed =
        |what: &str| EventError::Malformed(format!("card-refund.requested event has no {what}"));
    let Value::Object(data) = &event.data else {
        return Err(EventError::Malformed(
            "card-refund.requested event has no data".to_owned(),
        ));
    };
    let text = |field: &str| -> Result<String, EventError> {
        match data.get(field) {
            Some(Value::String(text)) => Ok(text.clone()),
            Some(Value::Number(number)) => Ok(number.to_string()),
            _ => Err(malformed(field)),
        }
    };
    let request_id = lenient::java_uuid(&text("requestId")?)
        .ok_or_else(|| EventError::Malformed("Invalid UUID string".to_owned()))?;
    let order_id = match data.get("orderId") {
        None | Some(Value::Null) => event.order_id.ok_or_else(|| malformed("orderId"))?,
        Some(_) => {
            let text = text("orderId")?;
            text.parse::<i64>()
                .map_err(|_| EventError::Malformed(format!("For input string: \"{text}\"")))?
        }
    };
    let amount_text = text("amount")?;
    let amount = Decimal::from_str(&amount_text)
        .or_else(|_| Decimal::from_scientific(&amount_text))
        .map(cents)
        .map_err(|_| {
            EventError::Malformed(format!(
                "Character array is missing \"exponent\" mark 'e' or 'E': {amount_text}"
            ))
        })?;
    if amount <= Decimal::ZERO {
        return Err(EventError::Malformed(format!(
            "card-refund.requested amount must be positive: {amount}"
        )));
    }
    let reason = match data.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::Bool(flag)) => Some(flag.to_string()),
        Some(_) => Some(String::new()),
    }
    .map(|reason| truncate_utf16(&reason, MAX_REASON_LENGTH));
    Ok(CardRefundRequest {
        request_id,
        order_id,
        amount,
        reason,
    })
}

/// The first `max` UTF-16 code units, as Java's `substring` cuts.
fn truncate_utf16(text: &str, max: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in text.chars() {
        units += c.len_utf16();
        if units > max {
            break;
        }
        out.push(c);
    }
    out
}

/// Handles events of both transports.
pub struct EventProcessor {
    app: Arc<App>,
    /// One poll at a time per instance (the cursor row also serialises instances).
    polling: Mutex<()>,
}

impl EventProcessor {
    #[must_use]
    pub fn new(app: Arc<App>) -> Self {
        Self {
            app,
            polling: Mutex::new(()),
        }
    }

    /// Reads and handles everything available (up to [`MAX_PAGES_PER_POLL`] pages); returns how
    /// many events were handled.
    pub async fn poll(&self) -> usize {
        let _polling = self.polling.lock().await;
        let mut handled = 0;
        for _ in 0..MAX_PAGES_PER_POLL {
            let after = match self.cursor().await {
                Ok(after) => after,
                Err(error) => {
                    tracing::warn!(
                        "Event feed cursor unavailable ({error}); retrying on the next poll"
                    );
                    return handled;
                }
            };
            let feed = match self.app.backend.events(after, PAGE_SIZE, &TYPES).await {
                Ok(feed) => feed,
                Err(error) => {
                    tracing::warn!(
                        "Event feed unavailable after sequence {after} ({}); retrying on the next poll",
                        error.message
                    );
                    return handled;
                }
            };
            for event in &feed.events {
                if !self.process(event).await {
                    return handled;
                }
                handled += 1;
            }
            if let Err(error) = self.advance_to(feed.next_cursor).await {
                tracing::warn!(
                    "Could not move the event feed cursor ({error}); retrying on the next poll"
                );
                return handled;
            }
            if !feed.has_more {
                break;
            }
        }
        handled
    }

    /// The last handled sequence (0 before the first event).
    ///
    /// # Errors
    /// A database failure.
    pub async fn cursor(&self) -> Result<i64, StoreError> {
        let mut conn = self.app.pool.acquire().await?;
        db::cursor(&mut conn, CONSUMER).await
    }

    fn span(&self, event: &FeedEvent) -> (correlation::Correlation, crate::telemetry::SpanGuard) {
        let trace_id = correlation::valid_trace_id(event.trace_id.as_deref());
        let span_id = trace_id
            .as_ref()
            .and_then(|_| correlation::valid_span_id(event.span_id.as_deref()));
        let (ids, mut span) = self.app.telemetry.child(
            &format!("process {}", event.kind.as_deref().unwrap_or("null")),
            Kind::Consumer,
            correlation::valid_request_id(event.request_id.as_deref()),
            trace_id,
            span_id,
        );
        span.tag("event.type", event.kind.clone().unwrap_or_default())
            .tag("event.sequence", event.sequence);
        if let Some(id) = event.id {
            span.tag("event.id", id);
        }
        (ids, span)
    }

    /// Handles one feed event; false when it must be retried later.
    async fn process(&self, event: &FeedEvent) -> bool {
        let (ids, mut span) = self.span(event);
        correlation::scope(ids, async {
            match self.handle(event).await {
                Ok(()) => true,
                Err(error) if error.is_poison() => {
                    span.error(&error);
                    self.skip(event, &error).await
                }
                Err(EventError::Store(error)) => {
                    tracing::warn!(
                        "Event {} (sequence {}) hit a database failure; retrying on the next poll: {error}",
                        display_id(event),
                        event.sequence
                    );
                    false
                }
                Err(error) => {
                    span.error(&error);
                    tracing::error!(
                        error = %error,
                        "Event {} (sequence {}, type {}) failed unexpectedly; the cursor stays and the next poll retries it",
                        display_id(event),
                        event.sequence,
                        event.kind.as_deref().unwrap_or("null")
                    );
                    false
                }
            }
        })
        .await
    }

    async fn handle(&self, event: &FeedEvent) -> Result<(), EventError> {
        // No retry can give the event an id: poison, so the feed moves past it.
        let id = event
            .id
            .ok_or_else(|| EventError::Malformed("Feed event has no id".to_owned()))?;
        let mut tx = self.app.pool.begin().await.map_err(StoreError::from)?;
        let now = self.app.clock.now();
        let cursor = db::locked_cursor(&mut tx, CONSUMER, now).await?;
        if event.sequence <= cursor || db::is_processed(&mut tx, id).await? {
            tracing::debug!(
                "Event {id} (sequence {}) was already processed",
                event.sequence
            );
        } else {
            match event.kind.as_deref() {
                Some(CARD_REFUND_REQUESTED) => {
                    let request = refund_request(event)?;
                    refunds::refund(&mut tx, self.app.clock.as_ref(), &request).await?;
                }
                other => tracing::warn!(
                    "Event {id} has unrequested type {}; ignored",
                    other.unwrap_or("null")
                ),
            }
            db::mark_processed(&mut tx, id, now).await?;
        }
        if event.sequence > cursor {
            db::set_cursor(&mut tx, CONSUMER, event.sequence, now).await?;
        }
        tx.commit().await.map_err(StoreError::from)?;
        Ok(())
    }

    /// Records a failed event as processed (when it has an id to record) and moves past it; the
    /// failure is only logged.
    async fn skip(&self, event: &FeedEvent, failure: &EventError) -> bool {
        tracing::error!(
            error = %failure,
            "Event {} (sequence {}, type {}) failed and is skipped",
            display_id(event),
            event.sequence,
            event.kind.as_deref().unwrap_or("null")
        );
        let result: Result<(), StoreError> = async {
            let mut tx = self.app.pool.begin().await?;
            let now = self.app.clock.now();
            let cursor = db::locked_cursor(&mut tx, CONSUMER, now).await?;
            if let Some(id) = event.id
                && !db::is_processed(&mut tx, id).await?
            {
                db::mark_processed(&mut tx, id, now).await?;
            }
            if event.sequence > cursor {
                db::set_cursor(&mut tx, CONSUMER, event.sequence, now).await?;
            }
            tx.commit().await?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => true,
            Err(error) => {
                tracing::error!(error = %error, "Could not record skipped event {}", display_id(event));
                false
            }
        }
    }

    /// Moves the cursor past events the backend filtered out of the page.
    async fn advance_to(&self, next_cursor: i64) -> Result<(), StoreError> {
        let mut tx = self.app.pool.begin().await?;
        let now = self.app.clock.now();
        let cursor = db::locked_cursor(&mut tx, CONSUMER, now).await?;
        if next_cursor > cursor {
            db::set_cursor(&mut tx, CONSUMER, next_cursor, now).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Handles one event delivered by the broker in its own transaction: an id already in
    /// `processed_events` is skipped, anything else goes to its handler and is recorded. Returns
    /// false for a duplicate (or an unhandled type). Every failure is returned, so the broker
    /// redelivers the message and finally dead-letters it.
    ///
    /// # Errors
    /// Any handler or database failure.
    pub async fn process_delivered(&self, event: &FeedEvent) -> Result<bool, EventError> {
        let (ids, mut span) = self.span(event);
        correlation::scope(ids, async {
            let result = self.handle_delivered(event).await;
            match &result {
                Ok(true) => tracing::info!(
                    "Handled event {} ({} #{}) from the broker",
                    display_id(event),
                    event.kind.as_deref().unwrap_or("null"),
                    event.sequence
                ),
                Ok(false) => {}
                Err(error) => {
                    span.error(error);
                    tracing::warn!(
                        "Event {} ({} #{}) failed; the broker will redeliver it: {error}",
                        display_id(event),
                        event.kind.as_deref().unwrap_or("null"),
                        event.sequence
                    );
                }
            }
            result
        })
        .await
    }

    async fn handle_delivered(&self, event: &FeedEvent) -> Result<bool, EventError> {
        let id = event
            .id
            .ok_or_else(|| EventError::Malformed("Event message has no id or type".to_owned()))?;
        let mut tx = self.app.pool.begin().await.map_err(StoreError::from)?;
        if db::is_processed(&mut tx, id).await? {
            tracing::info!(
                "Event {id} ({} #{}) was already processed; duplicate delivery acknowledged",
                event.kind.as_deref().unwrap_or("null"),
                event.sequence
            );
            return Ok(false);
        }
        if event.kind.as_deref() != Some(CARD_REFUND_REQUESTED) {
            tracing::warn!(
                "Event {id} has unhandled type {}; acknowledged without effect",
                event.kind.as_deref().unwrap_or("null")
            );
            return Ok(false);
        }
        let request = refund_request(event)?;
        refunds::refund(&mut tx, self.app.clock.as_ref(), &request).await?;
        db::mark_processed(&mut tx, id, self.app.clock.now()).await?;
        tx.commit().await.map_err(StoreError::from)?;
        Ok(true)
    }
}

fn display_id(event: &FeedEvent) -> String {
    event
        .id
        .map_or_else(|| "null".to_owned(), |id| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(data: Value, order_id: Option<i64>) -> FeedEvent {
        FeedEvent {
            sequence: 1,
            id: Some(uuid::Uuid::nil()),
            kind: Some(CARD_REFUND_REQUESTED.into()),
            order_id,
            data,
            request_id: None,
            trace_id: None,
            span_id: None,
        }
    }

    #[test]
    fn the_contract_payload_becomes_a_refund_request() {
        let request = refund_request(&event(
            json!({"requestId": "00000000-0000-0000-0000-00000000a001", "orderId": 7, "amount": 12.5, "reason": "Order cancelled"}),
            None,
        ))
        .unwrap();
        assert_eq!(request.order_id, 7);
        assert_eq!(request.amount.to_string(), "12.50");
        assert_eq!(request.reason.as_deref(), Some("Order cancelled"));
    }

    #[test]
    fn string_numbers_and_a_missing_reason_are_accepted() {
        let request = refund_request(&event(
            json!({"requestId": "00000000-0000-0000-0000-00000000a001", "orderId": "8", "amount": "3.005"}),
            None,
        ))
        .unwrap();
        assert_eq!(
            (request.order_id, request.amount.to_string(), request.reason),
            (8, "3.01".into(), None)
        );
    }

    #[test]
    fn the_order_id_falls_back_to_the_envelope() {
        let data = json!({"requestId": "00000000-0000-0000-0000-00000000a001", "amount": 1});
        assert_eq!(
            refund_request(&event(data.clone(), Some(9)))
                .unwrap()
                .order_id,
            9
        );
        assert!(refund_request(&event(data, None)).unwrap_err().is_poison());
    }

    #[test]
    fn long_reasons_are_truncated_to_the_column() {
        let request = refund_request(&event(
            json!({"requestId": "00000000-0000-0000-0000-00000000a001", "orderId": 1, "amount": 1, "reason": "r".repeat(300)}),
            None,
        ))
        .unwrap();
        assert_eq!(request.reason.unwrap().len(), 255);
    }

    #[test]
    fn malformed_payloads_are_poison() {
        for data in [
            json!(null),
            json!({"orderId": 1, "amount": 1}),
            json!({"requestId": "nope", "orderId": 1, "amount": 1}),
            json!({"requestId": "00000000-0000-0000-0000-00000000a001", "orderId": 1, "amount": 0}),
            json!({"requestId": "00000000-0000-0000-0000-00000000a001", "orderId": 1, "amount": "x"}),
            json!({"requestId": "00000000-0000-0000-0000-00000000a001", "orderId": 1.5, "amount": 1}),
        ] {
            assert!(
                refund_request(&event(data.clone(), None))
                    .unwrap_err()
                    .is_poison(),
                "{data}"
            );
        }
    }
}
