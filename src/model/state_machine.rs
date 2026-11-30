//! Allowed payment transitions:
//!
//! ```text
//! `REQUIRES_ACTION` ─┬─► CAPTURED ─┬─► PARTIALLY_REFUNDED ─┬─► REFUNDED
//! `PROCESSING` ──────┤             │                       │
//!                  └─► FAILED    └─► VOIDED ◄────────────┘ (backend: order not payable)
//! ```
//!
//! A payment starts in one of the states of [`Start`] ([`open`]); every later change goes through
//! this module, which rejects anything else. The payment's lifecycle fields are private to
//! [`crate::model`], so no other code can bypass it.

use chrono::NaiveDateTime;
use rust_decimal::Decimal;

use uuid::Uuid;

use crate::model::{CardBrand, Payment, PaymentStatus, Settlement, cents};

pub const ORDER_NOT_PAYABLE: &str = "ORDER_NOT_PAYABLE";
pub const VOIDED_NOT_PAYABLE: &str = "The order was no longer payable; the capture was voided";

/// Statuses that keep a second payment for the same order from starting.
pub const BLOCKING: [PaymentStatus; 5] = [
    PaymentStatus::RequiresAction,
    PaymentStatus::Processing,
    PaymentStatus::Captured,
    PaymentStatus::PartiallyRefunded,
    PaymentStatus::Refunded,
];

/// Statuses of a payment whose captured money is (or was) on the card.
pub const CAPTURED_STATES: [PaymentStatus; 3] = [
    PaymentStatus::Captured,
    PaymentStatus::PartiallyRefunded,
    PaymentStatus::Refunded,
];

/// A transition the state machine refuses. HTTP handlers answer it with 409 (see
/// `From<TransitionError> for ApiError` in [`crate::error`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TransitionError {
    /// The payment is not in a status the transition starts from.
    #[error("Payment is {0}")]
    NotAllowedFrom(PaymentStatus),
    /// The refund is not positive or more than [`refundable`].
    #[error("Refund exceeds the refundable amount")]
    RefundExceedsRefundable,
}

const PENDING: [PaymentStatus; 2] = [PaymentStatus::RequiresAction, PaymentStatus::Processing];
const VOIDABLE: [PaymentStatus; 2] = [PaymentStatus::Captured, PaymentStatus::PartiallyRefunded];

/// What a new payment is, before the provider has decided.
#[derive(Debug, Clone, PartialEq)]
pub struct NewPayment {
    pub id: Uuid,
    pub order_id: i64,
    pub username: String,
    pub amount: Decimal,
    pub currency: String,
    pub card_brand: CardBrand,
    pub card_last4: String,
    pub correlation_request_id: Option<String>,
    pub traceparent: Option<String>,
}

/// The state a new payment starts in, from the provider's decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Start {
    Captured,
    Failed {
        code: String,
        message: String,
    },
    /// A 3-D Secure challenge that expires at `deadline`.
    RequiresAction {
        deadline: NaiveDateTime,
    },
    /// Settles (or times out, as `settlement` says) at `at`.
    Processing {
        settlement: Settlement,
        at: NaiveDateTime,
    },
}

/// A new payment (version 0, nothing refunded) in its starting state.
#[must_use]
pub fn open(new: NewPayment, start: Start, now: NaiveDateTime) -> Payment {
    let (status, failure, settlement, settle_at) = match start {
        Start::Captured => (PaymentStatus::Captured, None, None, None),
        Start::Failed { code, message } => {
            (PaymentStatus::Failed, Some((code, message)), None, None)
        }
        Start::RequiresAction { deadline } => {
            (PaymentStatus::RequiresAction, None, None, Some(deadline))
        }
        Start::Processing { settlement, at } => {
            (PaymentStatus::Processing, None, Some(settlement), Some(at))
        }
    };
    let (failure_code, failure_message) = failure.unzip();
    Payment {
        id: new.id,
        order_id: new.order_id,
        username: new.username,
        status,
        amount: new.amount,
        refunded_amount: cents(Decimal::ZERO),
        currency: new.currency,
        card_brand: new.card_brand,
        card_last4: new.card_last4,
        failure_code,
        failure_message,
        settlement,
        settle_at,
        correlation_request_id: new.correlation_request_id,
        traceparent: new.traceparent,
        version: 0,
        created_at: now,
        updated_at: now,
    }
}

/// # Errors
/// [`TransitionError::NotAllowedFrom`] unless the payment is `REQUIRES_ACTION` or `PROCESSING`.
pub fn capture(payment: &mut Payment, now: NaiveDateTime) -> Result<(), TransitionError> {
    require(payment, &PENDING)?;
    payment.status = PaymentStatus::Captured;
    finish_pending(payment, now);
    Ok(())
}

/// # Errors
/// [`TransitionError::NotAllowedFrom`] unless the payment is `REQUIRES_ACTION` or `PROCESSING`.
pub fn fail(
    payment: &mut Payment,
    failure_code: &str,
    failure_message: &str,
    now: NaiveDateTime,
) -> Result<(), TransitionError> {
    require(payment, &PENDING)?;
    payment.status = PaymentStatus::Failed;
    payment.failure_code = Some(failure_code.to_owned());
    payment.failure_message = Some(failure_message.to_owned());
    finish_pending(payment, now);
    Ok(())
}

/// A `REQUIRES_ACTION` payment whose 3-D Secure deadline has passed.
#[must_use]
pub fn is_three_ds_expired(payment: &Payment, now: NaiveDateTime) -> bool {
    payment.status == PaymentStatus::RequiresAction && payment.settle_at.is_some_and(|at| at <= now)
}

/// The backend refused (409) or finally rejected a capture: the money goes back to the card, so
/// the whole amount counts as returned. Returns false when the payment is not voidable.
pub fn void_capture(payment: &mut Payment, failure_message: &str, now: NaiveDateTime) -> bool {
    if !VOIDABLE.contains(&payment.status) {
        return false;
    }
    payment.status = PaymentStatus::Voided;
    payment.refunded_amount = payment.amount;
    payment.failure_code = Some(ORDER_NOT_PAYABLE.to_owned());
    payment.failure_message = Some(failure_message.to_owned());
    payment.updated_at = now;
    true
}

/// What can still be refunded to the card.
#[must_use]
pub fn refundable(payment: &Payment) -> Decimal {
    if !CAPTURED_STATES.contains(&payment.status) {
        return cents(Decimal::ZERO);
    }
    cents(payment.amount - payment.refunded_amount)
}

/// Books a card refund and returns the new status.
///
/// # Errors
/// [`TransitionError::RefundExceedsRefundable`] when the amount is not positive or exceeds
/// [`refundable`].
pub fn refund(
    payment: &mut Payment,
    amount: Decimal,
    now: NaiveDateTime,
) -> Result<PaymentStatus, TransitionError> {
    let scaled = cents(amount);
    if scaled <= Decimal::ZERO || scaled > refundable(payment) {
        return Err(TransitionError::RefundExceedsRefundable);
    }
    let mut refunded = payment.refunded_amount + scaled;
    refunded.rescale(2);
    payment.refunded_amount = refunded;
    payment.status = if refunded == payment.amount {
        PaymentStatus::Refunded
    } else {
        PaymentStatus::PartiallyRefunded
    };
    payment.updated_at = now;
    Ok(payment.status)
}

fn finish_pending(payment: &mut Payment, now: NaiveDateTime) {
    payment.settlement = None;
    payment.settle_at = None;
    payment.updated_at = now;
}

fn require(payment: &Payment, allowed: &[PaymentStatus]) -> Result<(), TransitionError> {
    if allowed.contains(&payment.status) {
        Ok(())
    } else {
        Err(TransitionError::NotAllowedFrom(payment.status))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use chrono::NaiveDate;
    use std::str::FromStr;

    pub(crate) fn payment(status: PaymentStatus, amount: &str) -> Payment {
        let at = NaiveDate::from_ymd_opt(2026, 11, 1)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        Payment {
            id: Uuid::new_v4(),
            order_id: 1,
            username: "client".into(),
            status,
            amount: Decimal::from_str(amount).unwrap(),
            refunded_amount: cents(Decimal::ZERO),
            currency: "USD".into(),
            card_brand: CardBrand::Visa,
            card_last4: "4242".into(),
            failure_code: None,
            failure_message: None,
            settlement: Some(Settlement::Capture),
            settle_at: Some(at),
            correlation_request_id: None,
            traceparent: None,
            version: 0,
            created_at: at,
            updated_at: at,
        }
    }

    fn now() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 2)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
    }

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn partial_then_full_refund() {
        let mut p = payment(PaymentStatus::Captured, "100.00");
        assert_eq!(
            refund(&mut p, d("40"), now()).unwrap(),
            PaymentStatus::PartiallyRefunded
        );
        assert_eq!(p.refunded_amount.to_string(), "40.00");
        assert_eq!(
            refund(&mut p, d("60.00"), now()).unwrap(),
            PaymentStatus::Refunded
        );
        assert_eq!(refundable(&p).to_string(), "0.00");
        assert!(refund(&mut p, d("0.01"), now()).is_err());
    }

    #[test]
    fn refunding_exactly_the_rest_is_allowed_but_one_cent_more_is_not() {
        let mut p = payment(PaymentStatus::Captured, "10.00");
        assert!(refund(&mut p, d("10.01"), now()).is_err());
        assert_eq!(
            refund(&mut p, d("10.004"), now()).unwrap(),
            PaymentStatus::Refunded
        );
    }

    #[test]
    fn zero_or_negative_refunds_are_rejected() {
        let mut p = payment(PaymentStatus::Captured, "10.00");
        assert!(refund(&mut p, d("0"), now()).is_err());
        assert!(refund(&mut p, d("0.004"), now()).is_err());
        assert!(refund(&mut p, d("-1"), now()).is_err());
        assert_eq!(p.status, PaymentStatus::Captured);
    }

    #[test]
    fn only_captured_payments_are_refundable_or_voidable() {
        for status in [
            PaymentStatus::Failed,
            PaymentStatus::Voided,
            PaymentStatus::Processing,
        ] {
            assert_eq!(refundable(&payment(status, "5.00")).to_string(), "0.00");
        }
        let mut failed = payment(PaymentStatus::Failed, "5.00");
        assert!(!void_capture(&mut failed, VOIDED_NOT_PAYABLE, now()));
        let mut captured = payment(PaymentStatus::PartiallyRefunded, "5.00");
        assert!(void_capture(&mut captured, VOIDED_NOT_PAYABLE, now()));
        assert_eq!(captured.status, PaymentStatus::Voided);
        assert_eq!(captured.refunded_amount, captured.amount);
        assert_eq!(captured.failure_code.as_deref(), Some(ORDER_NOT_PAYABLE));
    }

    #[test]
    fn capture_and_fail_need_a_pending_payment_and_clear_the_deadline() {
        let mut p = payment(PaymentStatus::Processing, "5.00");
        capture(&mut p, now()).unwrap();
        assert_eq!(
            (p.status, p.settle_at, p.settlement),
            (PaymentStatus::Captured, None, None)
        );
        let error = fail(&mut p, "X", "x", now()).unwrap_err();
        assert_eq!(
            error,
            TransitionError::NotAllowedFrom(PaymentStatus::Captured)
        );
        assert_eq!(
            crate::error::ApiError::from(error),
            crate::error::ApiError::new(axum::http::StatusCode::CONFLICT, "Payment is CAPTURED")
        );
    }

    #[test]
    fn a_new_payment_starts_in_the_decided_state() {
        let new = NewPayment {
            id: Uuid::nil(),
            order_id: 3,
            username: "alice".into(),
            amount: d("12.50"),
            currency: "USD".into(),
            card_brand: CardBrand::Visa,
            card_last4: "4242".into(),
            correlation_request_id: None,
            traceparent: None,
        };
        let failed = open(
            new.clone(),
            Start::Failed {
                code: "CARD_DECLINED".into(),
                message: "declined".into(),
            },
            now(),
        );
        assert_eq!(
            (failed.status(), failed.failure_code(), failed.version()),
            (PaymentStatus::Failed, Some("CARD_DECLINED"), 0)
        );
        assert_eq!(failed.refunded_amount().to_string(), "0.00");
        let processing = open(
            new,
            Start::Processing {
                settlement: Settlement::Timeout,
                at: now(),
            },
            now(),
        );
        assert_eq!(
            (
                processing.status(),
                processing.settlement(),
                processing.settle_at()
            ),
            (
                PaymentStatus::Processing,
                Some(Settlement::Timeout),
                Some(now())
            )
        );
        assert_eq!(processing.created_at, processing.updated_at());
    }

    #[test]
    fn three_ds_expires_at_its_deadline() {
        let p = payment(PaymentStatus::RequiresAction, "5.00");
        let deadline = p.settle_at.unwrap();
        assert!(is_three_ds_expired(&p, deadline));
        assert!(!is_three_ds_expired(
            &p,
            deadline - chrono::TimeDelta::microseconds(1)
        ));
        assert!(!is_three_ds_expired(
            &payment(PaymentStatus::Processing, "5.00"),
            deadline
        ));
    }
}
