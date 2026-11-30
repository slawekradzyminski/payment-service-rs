//! The simulated provider's asynchronous side: `PROCESSING` payments whose settlement delay has
//! passed are captured or fail with `PROVIDER_TIMEOUT`; `REQUIRES_ACTION` payments past the 3-D
//! Secure timeout fail with `THREE_DS_EXPIRED`. Each result is queued for the backend. Each payment
//! is settled under the correlation ids of the request that created it; with tracing on, in the
//! root span `settle payment` of a new trace linked to that request's span.

use std::sync::Arc;

use tokio::sync::Mutex;
use uuid::Uuid;

use crate::app::App;
use crate::card;
use crate::correlation;
use crate::db;
use crate::error::StoreError;
use crate::model::{PaymentStatus, Settlement};
use crate::outbox;
use crate::state_machine;

const BATCH_SIZE: i64 = 50;
pub const SPAN_NAME: &str = "settle payment";

pub struct SettlementJob {
    app: Arc<App>,
    running: Mutex<()>,
}

#[derive(Debug, thiserror::Error)]
enum SettleError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    State(#[from] state_machine::TransitionError),
}

impl SettlementJob {
    #[must_use]
    pub fn new(app: Arc<App>) -> Self {
        Self {
            app,
            running: Mutex::new(()),
        }
    }

    /// Settles every due payment, each in its own transaction; returns how many were settled. A
    /// payment that fails on the database is logged, counted and left for the next run; the
    /// others are still settled.
    ///
    /// # Errors
    /// The due payments cannot be read.
    pub async fn settle_due(&self) -> Result<usize, StoreError> {
        let _running = self.running.lock().await;
        let due = {
            let mut conn = self.app.pool.acquire().await?;
            db::due_for_settlement(&mut conn, self.app.clock.now(), BATCH_SIZE).await?
        };
        let mut settled = 0;
        let mut failed = 0;
        for payment in due {
            let (ids, mut span) = self.app.telemetry.root(
                SPAN_NAME,
                payment.correlation_request_id.clone(),
                payment.traceparent.as_deref(),
            );
            span.tag("payment.id", payment.id)
                .tag("order.id", payment.order_id);
            match correlation::scope(ids, self.settle(payment.id)).await {
                Ok(true) => settled += 1,
                Ok(false) => {}
                Err(SettleError::Store(StoreError::OptimisticLock) | SettleError::State(_)) => {
                    tracing::info!(
                        "Payment {} changed while settling; left for the next run",
                        payment.id
                    );
                }
                Err(SettleError::Store(error)) => {
                    failed += 1;
                    tracing::error!(
                        error = %error,
                        "Payment {} could not be settled; left for the next run",
                        payment.id
                    );
                }
            }
        }
        if failed > 0 {
            tracing::warn!(
                "Settlement run: {settled} settled, {failed} failed and left for the next run"
            );
        }
        Ok(settled)
    }

    async fn settle(&self, id: Uuid) -> Result<bool, SettleError> {
        let mut tx = self.app.pool.begin().await.map_err(StoreError::from)?;
        let now = self.app.clock.now();
        let Some(mut payment) = db::find_payment(&mut tx, id).await? else {
            return Ok(false);
        };
        if payment.settle_at().is_none_or(|at| at > now) {
            return Ok(false);
        }
        if payment.status() == PaymentStatus::RequiresAction {
            state_machine::fail(
                &mut payment,
                card::THREE_DS_EXPIRED,
                card::failure_message(card::THREE_DS_EXPIRED),
                now,
            )?;
        } else if payment.settlement() == Some(Settlement::Timeout) {
            state_machine::fail(
                &mut payment,
                card::PROVIDER_TIMEOUT,
                card::failure_message(card::PROVIDER_TIMEOUT),
                now,
            )?;
        } else {
            state_machine::capture(&mut payment, now)?;
        }
        db::update_payment(&mut tx, &mut payment).await?;
        outbox::enqueue(&mut tx, &payment, 1, now).await?;
        tx.commit().await.map_err(StoreError::from)?;
        self.app.dispatcher.trigger();
        tracing::info!(
            "Payment {} for order {} settled: {}",
            payment.id,
            payment.order_id,
            payment.status()
        );
        Ok(true)
    }
}
