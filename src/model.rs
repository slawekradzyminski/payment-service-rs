//! Payment entities and the public `PaymentDto`.

use chrono::NaiveDateTime;
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Serialize, Serializer};
use uuid::Uuid;

use crate::clock::format_local;

/// Lifecycle of a card payment; see [`state_machine`] for the allowed transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PaymentStatus {
    RequiresAction,
    Processing,
    Captured,
    Failed,
    PartiallyRefunded,
    Refunded,
    Voided,
}

impl PaymentStatus {
    pub const ALL: [Self; 7] = [
        Self::RequiresAction,
        Self::Processing,
        Self::Captured,
        Self::Failed,
        Self::PartiallyRefunded,
        Self::Refunded,
        Self::Voided,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RequiresAction => "REQUIRES_ACTION",
            Self::Processing => "PROCESSING",
            Self::Captured => "CAPTURED",
            Self::Failed => "FAILED",
            Self::PartiallyRefunded => "PARTIALLY_REFUNDED",
            Self::Refunded => "REFUNDED",
            Self::Voided => "VOIDED",
        }
    }

    /// The enum constant with exactly this name (`Enum.valueOf`).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|status| status.as_str() == name)
    }
}

impl std::fmt::Display for PaymentStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Card network derived from the number prefix; the only card detail besides the last four digits that is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CardBrand {
    Visa,
    Mastercard,
    Amex,
    Other,
}

impl CardBrand {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Visa => "VISA",
            Self::Mastercard => "MASTERCARD",
            Self::Amex => "AMEX",
            Self::Other => "OTHER",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Visa, Self::Mastercard, Self::Amex, Self::Other]
            .into_iter()
            .find(|brand| brand.as_str() == name)
    }
}

impl std::fmt::Display for CardBrand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// How the simulated provider resolves a `PROCESSING` payment once its settlement delay has passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settlement {
    /// Settles to CAPTURED.
    Capture,
    /// Fails with `PROVIDER_TIMEOUT`.
    Timeout,
}

impl Settlement {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Capture => "CAPTURE",
            Self::Timeout => "TIMEOUT",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "CAPTURE" => Some(Self::Capture),
            "TIMEOUT" => Some(Self::Timeout),
            _ => None,
        }
    }
}

pub mod state_machine;

/// A card payment for one backend order (table `payments`). The lifecycle fields (status,
/// amounts, failure, settlement deadline, version) are private: they change only through
/// [`state_machine`], and are read through the accessors.
#[derive(Debug, Clone, PartialEq)]
pub struct Payment {
    pub id: Uuid,
    pub order_id: i64,
    pub username: String,
    status: PaymentStatus,
    amount: Decimal,
    refunded_amount: Decimal,
    pub currency: String,
    pub card_brand: CardBrand,
    pub card_last4: String,
    failure_code: Option<String>,
    failure_message: Option<String>,
    settlement: Option<Settlement>,
    settle_at: Option<NaiveDateTime>,
    pub correlation_request_id: Option<String>,
    pub traceparent: Option<String>,
    version: i64,
    pub created_at: NaiveDateTime,
    updated_at: NaiveDateTime,
}

/// Every column of a stored payment, for [`Payment::restore`].
#[derive(Debug, Clone)]
pub(crate) struct PaymentRecord {
    pub id: Uuid,
    pub order_id: i64,
    pub username: String,
    pub status: PaymentStatus,
    pub amount: Decimal,
    pub refunded_amount: Decimal,
    pub currency: String,
    pub card_brand: CardBrand,
    pub card_last4: String,
    pub failure_code: Option<String>,
    pub failure_message: Option<String>,
    pub settlement: Option<Settlement>,
    pub settle_at: Option<NaiveDateTime>,
    pub correlation_request_id: Option<String>,
    pub traceparent: Option<String>,
    pub version: i64,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

impl Payment {
    /// A payment as the database stored it (the repository's row mapping).
    pub(crate) fn restore(record: PaymentRecord) -> Self {
        Self {
            id: record.id,
            order_id: record.order_id,
            username: record.username,
            status: record.status,
            amount: record.amount,
            refunded_amount: record.refunded_amount,
            currency: record.currency,
            card_brand: record.card_brand,
            card_last4: record.card_last4,
            failure_code: record.failure_code,
            failure_message: record.failure_message,
            settlement: record.settlement,
            settle_at: record.settle_at,
            correlation_request_id: record.correlation_request_id,
            traceparent: record.traceparent,
            version: record.version,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }

    /// The optimistic-lock version was bumped by a successful update.
    pub(crate) fn saved(&mut self) {
        self.version += 1;
    }

    #[must_use]
    pub fn status(&self) -> PaymentStatus {
        self.status
    }

    #[must_use]
    pub fn amount(&self) -> Decimal {
        self.amount
    }

    #[must_use]
    pub fn refunded_amount(&self) -> Decimal {
        self.refunded_amount
    }

    #[must_use]
    pub fn failure_code(&self) -> Option<&str> {
        self.failure_code.as_deref()
    }

    #[must_use]
    pub fn failure_message(&self) -> Option<&str> {
        self.failure_message.as_deref()
    }

    #[must_use]
    pub fn settlement(&self) -> Option<Settlement> {
        self.settlement
    }

    /// When a `PROCESSING` payment settles, or when an unanswered 3-D Secure challenge expires.
    #[must_use]
    pub fn settle_at(&self) -> Option<NaiveDateTime> {
        self.settle_at
    }

    /// Optimistic-lock version (Hibernate `@Version`): 0 on insert, +1 on every update.
    #[must_use]
    pub fn version(&self) -> i64 {
        self.version
    }

    #[must_use]
    pub fn updated_at(&self) -> NaiveDateTime {
        self.updated_at
    }
}

/// `BigDecimal.setScale(2, RoundingMode.HALF_UP)`.
#[must_use]
pub fn cents(amount: Decimal) -> Decimal {
    let mut rounded = amount.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
    rounded.rescale(2);
    rounded
}

/// Serializes a decimal as a JSON number with its scale (`42.50`), as Jackson writes `BigDecimal`.
///
/// # Errors
/// Never in practice; the error type is the serializer's.
pub fn serialize_decimal<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
    rust_decimal::serde::arbitrary_precision::serialize(value, serializer)
}

fn serialize_local<S: Serializer>(value: &NaiveDateTime, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format_local(value))
}

pub const THREE_DS_CHALLENGE: &str = "THREE_DS_CHALLENGE";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NextAction {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub hint: &'static str,
}

impl NextAction {
    #[must_use]
    pub const fn three_ds_challenge() -> Self {
        Self {
            kind: THREE_DS_CHALLENGE,
            hint: "Enter code 123456 to approve; any other code fails",
        }
    }
}

/// The public view of a payment; field order and null handling as Jackson writes the Java record.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PaymentDto {
    pub id: Uuid,
    pub order_id: i64,
    pub status: PaymentStatus,
    #[serde(serialize_with = "serialize_decimal")]
    pub amount: Decimal,
    pub currency: String,
    pub card_brand: CardBrand,
    pub card_last4: String,
    pub failure_code: Option<String>,
    pub failure_message: Option<String>,
    pub next_action: Option<NextAction>,
    #[serde(serialize_with = "serialize_decimal")]
    pub refunded_amount: Decimal,
    #[serde(serialize_with = "serialize_local")]
    pub created_at: NaiveDateTime,
    #[serde(serialize_with = "serialize_local")]
    pub updated_at: NaiveDateTime,
}

impl From<&Payment> for PaymentDto {
    fn from(payment: &Payment) -> Self {
        Self {
            id: payment.id,
            order_id: payment.order_id,
            status: payment.status,
            amount: payment.amount,
            currency: payment.currency.clone(),
            card_brand: payment.card_brand,
            card_last4: payment.card_last4.clone(),
            failure_code: payment.failure_code.clone(),
            failure_message: payment.failure_message.clone(),
            next_action: (payment.status == PaymentStatus::RequiresAction)
                .then(NextAction::three_ds_challenge),
            refunded_amount: payment.refunded_amount,
            created_at: payment.created_at,
            updated_at: payment.updated_at,
        }
    }
}

/// A page of the admin list (`PageDto`).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PageDto<T> {
    pub content: Vec<T>,
    pub page_number: i64,
    pub page_size: i64,
    pub total_elements: i64,
    pub total_pages: i64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn cents_round_half_up_and_keep_two_decimals() {
        let d = |s: &str| Decimal::from_str(s).unwrap();
        assert_eq!(cents(d("19.995")).to_string(), "20.00");
        assert_eq!(cents(d("10.005")).to_string(), "10.01");
        assert_eq!(cents(d("10.004")).to_string(), "10.00");
        assert_eq!(cents(d("42.5")).to_string(), "42.50");
        assert_eq!(cents(d("7")).to_string(), "7.00");
        assert_eq!(cents(d("-1.005")).to_string(), "-1.01");
    }

    #[test]
    fn amounts_are_json_numbers_with_their_scale() {
        #[derive(Serialize)]
        struct Wrapper(#[serde(serialize_with = "serialize_decimal")] Decimal);
        let json = serde_json::to_string(&Wrapper(cents(Decimal::from(126)))).unwrap();
        assert_eq!(json, "126.00");
    }

    #[test]
    fn statuses_parse_only_their_exact_names() {
        assert_eq!(
            PaymentStatus::parse("CAPTURED"),
            Some(PaymentStatus::Captured)
        );
        assert_eq!(PaymentStatus::parse("captured"), None);
        assert_eq!(CardBrand::parse("AMEX"), Some(CardBrand::Amex));
        assert_eq!(Settlement::parse("TIMEOUT"), Some(Settlement::Timeout));
    }

    use crate::state_machine::{self, NewPayment, Start};
    use chrono::NaiveDate;

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    fn at() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 11, 29)
            .unwrap()
            .and_hms_micro_opt(13, 42, 15, 403_030)
            .unwrap()
    }

    fn opened(start: Start) -> Payment {
        state_machine::open(
            NewPayment {
                id: Uuid::nil(),
                order_id: 42,
                username: "client".into(),
                amount: d("12.50"),
                currency: "USD".into(),
                card_brand: CardBrand::Mastercard,
                card_last4: "4444".into(),
                correlation_request_id: None,
                traceparent: None,
            },
            start,
            at(),
        )
    }

    #[test]
    fn every_status_round_trips_through_its_name() {
        for status in PaymentStatus::ALL {
            assert_eq!(PaymentStatus::parse(status.as_str()), Some(status));
            assert_eq!(status.to_string(), status.as_str());
            assert_eq!(
                serde_json::to_value(status).unwrap(),
                serde_json::json!(status.as_str())
            );
        }
        assert_eq!(PaymentStatus::parse(""), None);
        assert_eq!(PaymentStatus::parse("CAPTURED "), None);
    }

    #[test]
    fn every_brand_and_settlement_round_trips_through_its_name() {
        for brand in [
            CardBrand::Visa,
            CardBrand::Mastercard,
            CardBrand::Amex,
            CardBrand::Other,
        ] {
            assert_eq!(CardBrand::parse(brand.as_str()), Some(brand));
            assert_eq!(brand.to_string(), brand.as_str());
            assert_eq!(
                serde_json::to_value(brand).unwrap(),
                serde_json::json!(brand.as_str())
            );
        }
        assert_eq!(CardBrand::parse("visa"), None);
        for settlement in [Settlement::Capture, Settlement::Timeout] {
            assert_eq!(Settlement::parse(settlement.as_str()), Some(settlement));
        }
        assert_eq!(Settlement::parse("capture"), None);
    }

    #[test]
    fn cents_handle_ties_tiny_and_large_amounts() {
        assert_eq!(cents(d("2.675")).to_string(), "2.68");
        assert_eq!(cents(d("2.665")).to_string(), "2.67");
        assert_eq!(cents(d("-0.005")).to_string(), "-0.01");
        assert_eq!(cents(d("0.004")).to_string(), "0.00");
        assert_eq!(cents(d("0.1")).to_string(), "0.10");
        assert_eq!(cents(d("0")).to_string(), "0.00");
        assert_eq!(
            cents(d("99999999999999999999.999")).to_string(),
            "100000000000000000000.00"
        );
    }

    #[test]
    fn the_dto_keeps_javas_field_order_nulls_and_scale() {
        let json = serde_json::to_string(&PaymentDto::from(&opened(Start::Captured))).unwrap();
        assert_eq!(
            json,
            concat!(
                r#"{"id":"00000000-0000-0000-0000-000000000000","orderId":42,"status":"CAPTURED","#,
                r#""amount":12.50,"currency":"USD","cardBrand":"MASTERCARD","cardLast4":"4444","#,
                r#""failureCode":null,"failureMessage":null,"nextAction":null,"refundedAmount":0.00,"#,
                r#""createdAt":"2026-11-29T13:42:15.40303","updatedAt":"2026-11-29T13:42:15.40303"}"#
            )
        );
    }

    #[test]
    fn only_a_payment_awaiting_three_ds_has_a_next_action() {
        let waiting = PaymentDto::from(&opened(Start::RequiresAction { deadline: at() }));
        assert_eq!(
            serde_json::to_value(&waiting).unwrap()["nextAction"],
            serde_json::json!({
                "type": "THREE_DS_CHALLENGE",
                "hint": "Enter code 123456 to approve; any other code fails"
            })
        );
        let failed = PaymentDto::from(&opened(Start::Failed {
            code: "CARD_DECLINED".into(),
            message: "Your card was declined".into(),
        }));
        assert_eq!(failed.next_action, None);
        assert_eq!(failed.failure_code.as_deref(), Some("CARD_DECLINED"));
        let processing = PaymentDto::from(&opened(Start::Processing {
            settlement: Settlement::Capture,
            at: at(),
        }));
        assert_eq!(processing.next_action, None);
    }

    #[test]
    fn the_page_dto_uses_camel_case() {
        let page = PageDto {
            content: vec![1, 2],
            page_number: 0,
            page_size: 20,
            total_elements: 2,
            total_pages: 1,
        };
        assert_eq!(
            serde_json::to_string(&page).unwrap(),
            r#"{"content":[1,2],"pageNumber":0,"pageSize":20,"totalElements":2,"totalPages":1}"#
        );
    }

    #[test]
    fn saving_bumps_the_version() {
        let mut payment = opened(Start::Captured);
        assert_eq!(payment.version(), 0);
        payment.saved();
        payment.saved();
        assert_eq!(payment.version(), 2);
    }
}
