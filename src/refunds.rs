//! Card refunds the backend requested (`card-refund.requested`). Idempotent per requestId: a
//! repeated request books nothing. An order without a captured card payment, or an amount above
//! the refundable rest, books nothing either. None of these outcomes is an error, so the event's
//! transaction always commits. A booked refund keeps the request id and trace id of the backend
//! request behind the event (the current correlation ids).

use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::bugs::Bug;
use crate::clock::Clock;
use crate::correlation;
use crate::db::{self, Refund};
use crate::error::StoreError;
use crate::model::cents;
use crate::state_machine::{self, CAPTURED_STATES};

/// A refund the backend asks for; `request_id` is the backend's idempotency key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardRefundRequest {
    pub request_id: Uuid,
    pub order_id: i64,
    pub amount: Decimal,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Booked,
    AlreadyBooked,
    NoCapturedPayment,
    ExceedsRefundable,
}

/// Books the refund in the caller's transaction.
///
/// # Errors
/// A database failure (an integrity violation among them).
pub async fn refund(
    conn: &mut PgConnection,
    clock: &dyn Clock,
    request: &CardRefundRequest,
) -> Result<Outcome, StoreError> {
    if let Some(earlier) = db::find_refund_by_request(conn, request.request_id).await? {
        tracing::info!(
            "Refund request {} was already booked as refund {earlier}",
            request.request_id
        );
        return Ok(Outcome::AlreadyBooked);
    }
    let Some(mut payment) =
        db::captured_payment_of_order(conn, request.order_id, &CAPTURED_STATES).await?
    else {
        tracing::info!(
            "Refund request {}: order {} has no captured card payment, nothing to refund",
            request.request_id,
            request.order_id
        );
        return Ok(Outcome::NoCapturedPayment);
    };
    let amount = cents(request.amount);
    let refundable = state_machine::refundable(&payment);
    // Bug mode B40.
    let amount = if crate::bugs::on(Bug::B40) {
        planted_amount(amount, refundable)
    } else {
        amount
    };
    if amount <= Decimal::ZERO || amount > refundable {
        tracing::warn!(
            "Refund request {}: {amount} exceeds the refundable {refundable} of payment {} (order {}); not refunded",
            request.request_id,
            payment.id,
            request.order_id
        );
        return Ok(Outcome::ExceedsRefundable);
    }
    let now = clock.now();
    let status = state_machine::refund(&mut payment, amount, now)
        .map_err(|_| StoreError::Integrity("refund exceeds the refundable amount".to_owned()))?;
    db::update_payment(conn, &mut payment).await?;
    let ids = correlation::current();
    db::insert_refund(
        conn,
        &Refund {
            id: Uuid::new_v4(),
            request_id: request.request_id,
            payment_id: payment.id,
            order_id: request.order_id,
            amount,
            reason: request.reason.clone(),
            payment_status: status,
            correlation_request_id: ids.request_id,
            trace_id: ids.trace_id,
            created_at: now,
        },
    )
    .await?;
    tracing::info!(
        "Refunded {amount} of payment {} for order {}: {status}",
        payment.id,
        payment.order_id
    );
    Ok(Outcome::Booked)
}

/// Bug mode B40.
fn planted_amount(amount: Decimal, refundable: Decimal) -> Decimal {
    if amount < refundable {
        cents(amount.floor())
    } else {
        amount
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn d(text: &str) -> Decimal {
        Decimal::from_str(text).unwrap()
    }

    #[test]
    fn bug_mode_b40() {
        assert_eq!(planted_amount(d("12.99"), d("25.98")).to_string(), "12.00");
        assert_eq!(planted_amount(d("25.98"), d("25.98")).to_string(), "25.98");
    }
}
