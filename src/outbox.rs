//! The result outbox: payment results written in the transaction of the payment change
//! ([`enqueue`]) and delivered to the backend by the [`Dispatcher`] right after the commit and
//! again on a schedule. No response, a 5xx, or a 401, 403, 408 or 429 is retried with exponential
//! backoff (30 s doubling to 30 min, at most 10 attempts). A 409 ("Order is not payable") to a
//! capture voids the payment and closes the row. Any other rejection is final: it voids a
//! capture too (the backend will never book it) and the row is given up. Each delivery runs under
//! the correlation ids stored with the row.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{NaiveDateTime, TimeDelta};
use rust_decimal::Decimal;
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use tokio::sync::{Mutex, mpsc, oneshot};
use uuid::Uuid;

use crate::backend::BackendClient;
use crate::clock::Clock;
use crate::correlation::{self, Correlation};
use crate::db::{self, OutboxRow};
use crate::error::{BackendError, StoreError};
use crate::metrics::Metrics;
use crate::model::{Payment, PaymentStatus, serialize_decimal};
use crate::signature::Signature;
use crate::state_machine::{self, VOIDED_NOT_PAYABLE};
use crate::supervise;
use crate::telemetry::{Kind, Telemetry};

pub const MAX_ATTEMPTS: i32 = 10;
const BATCH_SIZE: i64 = 20;
const FIRST_BACKOFF: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_mins(30);
const ERROR_LENGTH: usize = 500;
const FAILURE_MESSAGE_LENGTH: usize = 255;
pub const SPAN_NAME: &str = "dispatch payment-result";

/// Body of `POST /internal/v1/orders/{orderId}/payment`, nulls included; the field order is part
/// of the signed bytes.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PaymentResultRequest<'a> {
    request_id: Uuid,
    payment_id: Uuid,
    status: &'a str,
    #[serde(serialize_with = "serialize_decimal")]
    amount: Decimal,
    currency: &'a str,
    failure_code: Option<&'a str>,
}

/// Queues the final result (CAPTURED or FAILED) of `payment` `copies` times under one requestId
/// in the caller's transaction; more than one copy is the duplicate-delivery demo card. The rows
/// keep the payment's correlation ids, or the current ones for a payment without any.
///
/// # Errors
/// The insert fails.
///
/// # Panics
/// The payment is not CAPTURED or FAILED (a programming error).
pub async fn enqueue(
    conn: &mut PgConnection,
    payment: &Payment,
    copies: u32,
    now: NaiveDateTime,
) -> Result<Uuid, StoreError> {
    assert!(
        matches!(
            payment.status(),
            PaymentStatus::Captured | PaymentStatus::Failed
        ),
        "Only CAPTURED or FAILED results are sent, not {}",
        payment.status()
    );
    let request_id = Uuid::new_v4();
    let payload = serde_json::to_string(&PaymentResultRequest {
        request_id,
        payment_id: payment.id,
        status: payment.status().as_str(),
        amount: payment.amount(),
        currency: &payment.currency,
        failure_code: payment.failure_code(),
    })
    .expect("result payload serializes");
    let own_ids = payment.correlation_request_id.is_some() || payment.traceparent.is_some();
    let current = correlation::current();
    let (request, traceparent) = if own_ids {
        (
            payment.correlation_request_id.clone(),
            payment.traceparent.clone(),
        )
    } else {
        (current.request_id.clone(), current.traceparent())
    };
    for _ in 0..copies {
        db::insert_outbox(
            conn,
            request_id,
            payment.id,
            payment.order_id,
            &payload,
            request.as_deref(),
            traceparent.as_deref(),
            now,
        )
        .await?;
    }
    Ok(request_id)
}

/// 30 s after the first failure, doubling per attempt, capped at 30 min.
#[must_use]
pub fn backoff(attempts: i32) -> Duration {
    let exponent = u32::try_from((attempts - 1).clamp(0, 10)).unwrap_or(0);
    FIRST_BACKOFF.saturating_mul(1 << exponent).min(MAX_BACKOFF)
}

/// The payment's failure message for a capture voided after a final rejection; fits 255 characters.
#[must_use]
pub fn void_message(error: &str) -> String {
    let message =
        format!("The backend rejected the payment result ({error}); the capture was voided");
    if message.chars().count() <= FAILURE_MESSAGE_LENGTH {
        return message;
    }
    let mut cut: String = message.chars().take(FAILURE_MESSAGE_LENGTH - 3).collect();
    cut.push_str("...");
    cut
}

#[must_use]
pub fn truncate(value: &str) -> String {
    value.chars().take(ERROR_LENGTH).collect()
}

enum Job {
    Dispatch,
    Barrier(oneshot::Sender<()>),
}

struct Inner {
    pool: PgPool,
    backend: BackendClient,
    signature: Signature,
    clock: Arc<dyn Clock>,
    telemetry: Telemetry,
    metrics: Arc<Metrics>,
    /// One delivery run at a time per instance, so a row is never sent twice at once.
    running: Mutex<()>,
    /// True while a triggered run is queued and has not started reading the outbox yet.
    queued: AtomicBool,
    jobs: mpsc::UnboundedSender<Job>,
}

/// Delivers outbox rows. After-commit deliveries run on the dispatcher's own task, never on the
/// committing one, so a request never waits for the backend; triggers that arrive while a run is
/// queued are coalesced into it, and the scheduled retry covers a lost trigger.
#[derive(Clone)]
pub struct Dispatcher {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Dispatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Dispatcher")
    }
}

impl Dispatcher {
    /// Starts the worker task; it ends when the last `Dispatcher` clone is dropped.
    #[must_use]
    pub fn start(
        pool: PgPool,
        backend: BackendClient,
        signature: Signature,
        clock: Arc<dyn Clock>,
        telemetry: Telemetry,
        metrics: Arc<Metrics>,
    ) -> Self {
        let (jobs, mut receiver) = mpsc::unbounded_channel();
        let inner = Arc::new(Inner {
            pool,
            backend,
            signature,
            clock,
            telemetry,
            metrics,
            running: Mutex::new(()),
            queued: AtomicBool::new(false),
            jobs,
        });
        let weak = Arc::downgrade(&inner);
        tokio::spawn(async move {
            while let Some(job) = receiver.recv().await {
                match job {
                    Job::Barrier(done) => {
                        let _ = done.send(());
                    }
                    Job::Dispatch => {
                        let Some(inner) = weak.upgrade() else { break };
                        inner.queued.store(false, Ordering::SeqCst);
                        // A panic in one run must not end the worker: later triggers would
                        // then wait for the scheduled retry.
                        match supervise::catch((Self { inner }).dispatch_due()).await {
                            Ok(Ok(_)) => {}
                            Ok(Err(error)) => {
                                tracing::warn!(error = %error, "Could not dispatch payment results; the scheduled retry sends them");
                            }
                            Err(panic) => {
                                tracing::error!(error = %panic, "Payment result dispatch panicked; the scheduled retry sends the results");
                            }
                        }
                    }
                }
            }
        });
        Self { inner }
    }

    /// Queues a delivery run unless one is already queued (that run has not read the outbox yet,
    /// so it also sends what was just committed).
    pub fn trigger(&self) {
        if self.inner.queued.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.inner.jobs.send(Job::Dispatch).is_err() {
            self.inner.queued.store(false, Ordering::SeqCst);
            tracing::warn!(
                "Payment result dispatcher is shut down; the scheduled retry delivers the result"
            );
        }
    }

    /// Waits until every run triggered so far has finished; false when `timeout` passed first.
    pub async fn await_triggered(&self, timeout: Duration) -> bool {
        let (done, wait) = oneshot::channel();
        if self.inner.jobs.send(Job::Barrier(done)).is_err() {
            return false;
        }
        matches!(tokio::time::timeout(timeout, wait).await, Ok(Ok(())))
    }

    /// Sends every due row; returns how many were delivered.
    ///
    /// # Errors
    /// The due rows cannot be read.
    pub async fn dispatch_due(&self) -> Result<usize, StoreError> {
        let _running = self.inner.running.lock().await;
        let due = {
            let mut conn = self.inner.pool.acquire().await.map_err(StoreError::from)?;
            db::due_outbox(&mut conn, self.inner.clock.now(), MAX_ATTEMPTS, BATCH_SIZE).await?
        };
        let mut sent = 0;
        for row in due {
            if self.send(&row).await {
                sent += 1;
            }
        }
        Ok(sent)
    }

    async fn send(&self, row: &OutboxRow) -> bool {
        let (ids, mut span) = self.span(row);
        span.tag("payment.result.request_id", row.request_id)
            .tag("payment.id", row.payment_id)
            .tag("order.id", row.order_id)
            .tag("payment.result.attempt", row.attempts + 1);
        correlation::scope(ids, async {
            let signature = self
                .inner
                .signature
                .header(self.inner.clock.instant().timestamp(), &row.payload);
            match self
                .inner
                .backend
                .send_payment_result(row.order_id, &row.payload, &signature)
                .await
            {
                Ok(()) => {
                    let now = self.inner.clock.now();
                    if let Err(error) = self.update(row.id, |r| r.sent_at = Some(now)).await {
                        tracing::warn!(error = %error, "Delivered payment result {} but could not mark it sent", row.request_id);
                    }
                    tracing::info!("Delivered payment result {} for order {}", row.request_id, row.order_id);
                    true
                }
                Err(error) => {
                    span.error(&error);
                    if let Err(store) = self.handle_failure(row, &error).await {
                        tracing::warn!(error = %store, "Could not record the failed delivery of payment result {}", row.request_id);
                    }
                    false
                }
            }
        })
        .await
    }

    /// The row's ids; a row without any (written before 1.2.0) keeps the current trace.
    fn span(&self, row: &OutboxRow) -> (Correlation, crate::telemetry::SpanGuard) {
        let mut request_id = row.correlation_request_id.clone();
        let mut parent = correlation::parse_traceparent(row.traceparent.as_deref());
        if request_id.is_none() && row.traceparent.is_none() {
            let current = correlation::current();
            request_id.clone_from(&current.request_id);
            parent = correlation::parse_traceparent(current.traceparent().as_deref());
        }
        let (trace, span) = parent.map_or((None, None), |p| (Some(p.trace_id), Some(p.parent_id)));
        self.inner
            .telemetry
            .child(SPAN_NAME, Kind::Producer, request_id, trace, span)
    }

    async fn handle_failure(
        &self,
        row: &OutboxRow,
        error: &BackendError,
    ) -> Result<(), StoreError> {
        let text = truncate(&format!("{} {}", error.backend_status, error.message));
        if error.backend_status == 409 {
            tracing::warn!(
                "Backend refused payment result {} for order {}: {}; voiding the capture",
                row.request_id,
                row.order_id,
                error.message
            );
            return self
                .close_with_void(row, &text, VOIDED_NOT_PAYABLE, true)
                .await;
        }
        if !error.is_transient() {
            tracing::error!(
                "Backend finally rejected payment result {} for order {}: {}; giving up and voiding a capture",
                row.request_id,
                row.order_id,
                text
            );
            self.close_with_void(row, &text, &void_message(&text), false)
                .await?;
            self.inner.metrics.outbox_given_up();
            return Ok(());
        }
        tracing::warn!(
            "Could not deliver payment result {} for order {} (will retry): {}",
            row.request_id,
            row.order_id,
            text
        );
        let now = self.inner.clock.now();
        let mut given_up = false;
        self.update(row.id, |failed| {
            failed.attempts += 1;
            failed.last_error = Some(text.clone());
            failed.next_attempt_at =
                now + TimeDelta::from_std(backoff(failed.attempts)).unwrap_or_default();
            given_up = failed.attempts >= MAX_ATTEMPTS;
        })
        .await?;
        if given_up {
            tracing::error!(
                "Giving up payment result {} for order {} after {} attempts: {}",
                row.request_id,
                row.order_id,
                MAX_ATTEMPTS,
                text
            );
            self.inner.metrics.outbox_given_up();
        }
        Ok(())
    }

    /// Voids the payment's capture (when still voidable) and closes the row in one transaction:
    /// `delivered` marks it handled (409), otherwise it is marked given up.
    async fn close_with_void(
        &self,
        row: &OutboxRow,
        error: &str,
        failure_message: &str,
        delivered: bool,
    ) -> Result<(), StoreError> {
        let mut tx = self.inner.pool.begin().await?;
        let now = self.inner.clock.now();
        if let Some(mut payment) = db::find_payment(&mut tx, row.payment_id).await?
            && state_machine::void_capture(&mut payment, failure_message, now)
        {
            db::update_payment(&mut tx, &mut payment).await?;
        }
        if let Some(mut done) = db::find_outbox(&mut tx, row.id).await? {
            if delivered {
                done.sent_at = Some(now);
            } else {
                done.attempts = MAX_ATTEMPTS;
                done.next_attempt_at = now + TimeDelta::from_std(MAX_BACKOFF).unwrap_or_default();
            }
            done.last_error = Some(error.to_owned());
            db::save_outbox(&mut tx, &done).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    async fn update(&self, id: i64, change: impl FnOnce(&mut OutboxRow)) -> Result<(), StoreError> {
        let mut tx = self.inner.pool.begin().await?;
        if let Some(mut row) = db::find_outbox(&mut tx, id).await? {
            change(&mut row);
            db::save_outbox(&mut tx, &row).await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_30_seconds_up_to_30_minutes() {
        assert_eq!(backoff(0), Duration::from_secs(30));
        assert_eq!(backoff(1), Duration::from_secs(30));
        assert_eq!(backoff(2), Duration::from_secs(60));
        assert_eq!(backoff(3), Duration::from_secs(120));
        assert_eq!(backoff(6), Duration::from_mins(16));
        assert_eq!(backoff(7), Duration::from_mins(30));
        assert_eq!(backoff(50), Duration::from_mins(30));
    }

    #[test]
    fn void_messages_fit_the_failure_message_column() {
        assert_eq!(
            void_message("404 Order not found"),
            "The backend rejected the payment result (404 Order not found); the capture was voided"
        );
        let long = void_message(&"x".repeat(400));
        assert_eq!(long.chars().count(), 255);
        assert!(long.ends_with("..."));
    }

    #[test]
    fn errors_are_truncated_to_500_characters() {
        assert_eq!(truncate(&"é".repeat(600)).chars().count(), 500);
        assert_eq!(truncate("short"), "short");
    }

    #[test]
    fn negative_attempt_counts_use_the_first_backoff() {
        assert_eq!(backoff(-5), Duration::from_secs(30));
        assert_eq!(backoff(i32::MAX), Duration::from_mins(30));
        assert_eq!(backoff(MAX_ATTEMPTS), Duration::from_mins(30));
    }

    #[test]
    fn a_void_message_of_exactly_255_characters_is_kept_whole() {
        let room = 255 - void_message("").chars().count();
        let fits = void_message(&"é".repeat(room));
        assert_eq!(fits.chars().count(), 255);
        assert!(fits.ends_with("the capture was voided"));
        let cut = void_message(&"é".repeat(room + 1));
        assert_eq!(cut.chars().count(), 255);
        assert!(cut.ends_with("vo..."), "{cut}");
    }

    #[test]
    fn truncation_counts_characters_not_bytes() {
        assert_eq!(truncate(""), "");
        assert_eq!(truncate(&"😀".repeat(500)), "😀".repeat(500));
        assert_eq!(truncate(&"a".repeat(501)).len(), 500);
    }

    #[test]
    fn the_result_payload_keeps_field_order_scale_and_nulls() {
        let request = PaymentResultRequest {
            request_id: Uuid::nil(),
            payment_id: Uuid::from_u128(1),
            status: "CAPTURED",
            amount: rust_decimal::Decimal::new(12_600, 2),
            currency: "USD",
            failure_code: None,
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            concat!(
                r#"{"requestId":"00000000-0000-0000-0000-000000000000","#,
                r#""paymentId":"00000000-0000-0000-0000-000000000001","status":"CAPTURED","#,
                r#""amount":126.00,"currency":"USD","failureCode":null}"#
            )
        );
        let failed = PaymentResultRequest {
            status: "FAILED",
            failure_code: Some("CARD_DECLINED"),
            ..request
        };
        assert!(
            serde_json::to_string(&failed)
                .unwrap()
                .ends_with(r#""failureCode":"CARD_DECLINED"}"#)
        );
    }
}
