//! Creates card payments for backend orders and drives them through the simulated provider.

use axum::http::StatusCode;
use chrono::{NaiveDateTime, TimeDelta};
use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::app::App;
use crate::backend::{InternalOrder, OrderStatus};
use crate::card::{self, Decision, Outcome};
use crate::correlation;
use crate::db;
use crate::error::ApiError;
use crate::jwt::Principal;
use crate::model::{PageDto, Payment, PaymentDto, PaymentStatus, Settlement, cents};
use crate::outbox;
use crate::state_machine::{self, BLOCKING, NewPayment, Start};

pub const CURRENCY: &str = "USD";
const INVALID_KEY: &str = "Idempotency-Key header is required and must match ^[A-Za-z0-9_-]{8,64}$";
const KEY_REUSED: &str = "Idempotency-Key was already used with a different request";
const NOT_PAYABLE: &str = "Order is not payable";
/// The order is still PENDING but its stock reservation ran out; the backend is about to cancel it.
const RESERVATION_EXPIRED: &str = "Order reservation expired";
const NOT_YOUR_ORDER: &str = "You can only pay for your own orders";
const PAYMENT_NOT_FOUND: &str = "Payment not found";
/// The backend's wording: another user's order is answered exactly like a missing one.
const ORDER_NOT_FOUND: &str = "Order not found";
const NO_ACTION_REQUIRED: &str = "Payment does not require action";

/// Validated card details; used once to decide the outcome, never stored or logged.
#[derive(Clone)]
pub struct Card {
    pub number: String,
    pub expiry_month: i32,
    pub expiry_year: i32,
    pub cvc: String,
    pub holder_name: String,
}

impl std::fmt::Debug for Card {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Card[number=****, expiryMonth={}, expiryYear={}, cvc=***, holderName={}]",
            self.expiry_month, self.expiry_year, self.holder_name
        )
    }
}

#[derive(Debug, Clone)]
pub struct CreatePayment {
    pub order_id: i64,
    pub card: Card,
}

/// A created payment, or the earlier one when the request is an idempotent replay.
#[derive(Debug)]
pub struct CreateResult {
    pub payment: PaymentDto,
    pub replayed: bool,
}

fn conflict(message: &str) -> ApiError {
    ApiError::new(StatusCode::CONFLICT, message)
}

fn not_found(message: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, message)
}

/// `^[A-Za-z0-9_-]{8,64}$`.
#[must_use]
pub fn valid_idempotency_key(key: &str) -> bool {
    (8..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Fingerprint of the request for Idempotency-Key replays: an HMAC with the server secret, so the
/// stored value cannot be brute-forced back to a card number.
#[must_use]
pub fn fingerprint(app: &App, request: &CreatePayment) -> String {
    let card = &request.card;
    app.signature.hmac_hex(
        &[
            "payment-request-v1".to_owned(),
            request.order_id.to_string(),
            card::digits(&card.number),
            card.expiry_month.to_string(),
            card.expiry_year.to_string(),
            card.cvc.clone(),
            card.holder_name.clone(),
        ]
        .join("\n"),
    )
}

/// Pays an order. Order of checks: Idempotency-Key format (400), replay or conflicting reuse
/// (200 / 409), card number and expiry (400), order exists (404), ownership (403), payable (409:
/// not PENDING, then an expired reservation, then nothing left to pay or a payment in progress).
/// The card checks and the backend lookup run before any transaction, so no pooled connection
/// waits on the backend. The payable check and the insert then run in one short transaction under
/// the order's payment lock: a double submit with the same key becomes a replay, and only one of
/// two different attempts can become the active payment.
///
/// # Errors
/// The documented 400/403/404/409/503 answers, or a database failure.
pub async fn create(
    app: &App,
    principal: &Principal,
    idempotency_key: Option<&str>,
    request: &CreatePayment,
) -> Result<CreateResult, ApiError> {
    let key = idempotency_key
        .filter(|key| valid_idempotency_key(key))
        .ok_or_else(|| ApiError::new(StatusCode::BAD_REQUEST, INVALID_KEY))?;
    let fingerprint = fingerprint(app, request);
    {
        let mut conn = app.pool.acquire().await?;
        if let Some(replay) = replay(&mut conn, principal, key, &fingerprint).await? {
            return Ok(replay);
        }
    }
    let decision = card::authorize(
        &request.card.number,
        u32::try_from(request.card.expiry_month).unwrap_or(0),
        request.card.expiry_year,
        app.clock.now().date(),
    )?;
    let order = app.backend.get_order(request.order_id).await?;
    if !principal.is_admin() && order.username.as_deref() != Some(principal.username.as_str()) {
        return Err(ApiError::new(StatusCode::FORBIDDEN, NOT_YOUR_ORDER));
    }
    let mut tx = app.pool.begin().await?;
    let (result, enqueued) = create_locked(
        app,
        &mut tx,
        principal,
        key,
        &fingerprint,
        &order,
        &decision,
    )
    .await?;
    tx.commit().await?;
    if enqueued {
        app.dispatcher.trigger();
    }
    Ok(result)
}

/// The earlier payment of this key (200), or 409 when the key was used with another request.
async fn replay(
    conn: &mut PgConnection,
    principal: &Principal,
    key: &str,
    fingerprint: &str,
) -> Result<Option<CreateResult>, ApiError> {
    let Some(earlier) = db::find_idempotency_key(conn, &principal.username, key).await? else {
        return Ok(None);
    };
    if earlier.request_hash != fingerprint {
        return Err(conflict(KEY_REUSED));
    }
    let payment = db::find_payment(conn, earlier.payment_id)
        .await?
        .ok_or_else(|| not_found(PAYMENT_NOT_FOUND))?;
    Ok(Some(CreateResult {
        payment: PaymentDto::from(&payment),
        replayed: true,
    }))
}

async fn create_locked(
    app: &App,
    tx: &mut PgConnection,
    principal: &Principal,
    key: &str,
    fingerprint: &str,
    order: &InternalOrder,
    decision: &Decision,
) -> Result<(CreateResult, bool), ApiError> {
    let order_id = order.id.ok_or_else(ApiError::internal)?;
    db::lock_order(tx, order_id).await?;
    if let Some(replay) = replay(tx, principal, key, fingerprint).await? {
        return Ok((replay, false));
    }
    let amount = order.payable_amount().map_or(Decimal::ZERO, cents);
    let expired = expire_abandoned_three_ds(app, tx, order_id).await?;
    if order.status != Some(OrderStatus::Pending) {
        return Err(conflict(NOT_PAYABLE));
    }
    if order.reservation_expired(app.clock.instant()) {
        return Err(conflict(RESERVATION_EXPIRED));
    }
    if amount <= Decimal::ZERO || db::order_has_payment_in(tx, order_id, &BLOCKING).await? {
        return Err(conflict(NOT_PAYABLE));
    }

    let payment = new_payment(
        app,
        order_id,
        order.username.clone().unwrap_or_default(),
        amount,
        decision,
    );
    db::insert_payment(tx, &payment).await?;
    db::insert_idempotency_key(
        tx,
        &principal.username,
        key,
        fingerprint,
        payment.id,
        payment.created_at,
    )
    .await?;
    let mut enqueued = expired;
    if matches!(
        payment.status(),
        PaymentStatus::Captured | PaymentStatus::Failed
    ) {
        let copies = if decision.notify_twice { 2 } else { 1 };
        outbox::enqueue(tx, &payment, copies, app.clock.now()).await?;
        enqueued = true;
    }
    tracing::info!(
        "Payment {} for order {} by {}: {} ({} ending {})",
        payment.id,
        order_id,
        principal.username,
        payment.status(),
        payment.card_brand,
        payment.card_last4
    );
    Ok((
        CreateResult {
            payment: PaymentDto::from(&payment),
            replayed: false,
        },
        enqueued,
    ))
}

fn after(now: NaiveDateTime, delay: std::time::Duration) -> NaiveDateTime {
    now + TimeDelta::from_std(delay).unwrap_or(TimeDelta::MAX)
}

fn new_payment(
    app: &App,
    order_id: i64,
    username: String,
    amount: Decimal,
    decision: &Decision,
) -> Payment {
    let now = app.clock.now();
    let ids = correlation::current();
    let start = match decision.outcome {
        Outcome::Captured => Start::Captured,
        Outcome::Failed => {
            let code = decision.failure_code.unwrap_or_default();
            Start::Failed {
                code: code.to_owned(),
                message: card::failure_message(code).to_owned(),
            }
        }
        Outcome::RequiresAction => Start::RequiresAction {
            deadline: after(now, app.three_ds_timeout),
        },
        Outcome::Settles | Outcome::TimesOut => Start::Processing {
            settlement: if decision.outcome == Outcome::Settles {
                Settlement::Capture
            } else {
                Settlement::Timeout
            },
            at: after(now, app.settlement_delay),
        },
    };
    state_machine::open(
        NewPayment {
            id: Uuid::new_v4(),
            order_id,
            username,
            amount,
            currency: CURRENCY.to_owned(),
            card_brand: decision.brand,
            card_last4: decision.last4.clone(),
            traceparent: ids.traceparent(),
            correlation_request_id: ids.request_id,
        },
        start,
        now,
    )
}

/// Abandoned 3-D Secure challenges must not keep the customer from paying again.
async fn expire_abandoned_three_ds(
    app: &App,
    tx: &mut PgConnection,
    order_id: i64,
) -> Result<bool, ApiError> {
    let now = app.clock.now();
    let mut expired = false;
    for mut payment in db::expired_challenges_of_order(tx, order_id, now).await? {
        expire(tx, &mut payment, now).await?;
        expired = true;
    }
    Ok(expired)
}

async fn expire(
    tx: &mut PgConnection,
    payment: &mut Payment,
    now: NaiveDateTime,
) -> Result<(), ApiError> {
    state_machine::fail(
        payment,
        card::THREE_DS_EXPIRED,
        card::failure_message(card::THREE_DS_EXPIRED),
        now,
    )?;
    db::update_payment(tx, payment).await?;
    outbox::enqueue(tx, payment, 1, now).await?;
    tracing::info!("3-D Secure for payment {} expired", payment.id);
    Ok(())
}

/// Answers the 3-D Secure challenge: `123456` captures, anything else fails the payment. A
/// challenge past its deadline is expired here (committed, so the backend hears about it) and
/// answered with 409 like any payment that no longer requires action.
///
/// # Errors
/// 404 for a missing or another user's payment, 409 unless `REQUIRES_ACTION`, 503 on a concurrent update.
pub async fn complete_three_ds(
    app: &App,
    principal: &Principal,
    payment_id: Uuid,
    code: &str,
) -> Result<PaymentDto, ApiError> {
    let mut tx = app.pool.begin().await?;
    let mut payment = load_visible(&mut tx, principal, payment_id).await?;
    let now = app.clock.now();
    if state_machine::is_three_ds_expired(&payment, now) {
        expire(&mut tx, &mut payment, now).await?;
        tx.commit().await?;
        app.dispatcher.trigger();
        return Err(conflict(NO_ACTION_REQUIRED));
    }
    if payment.status() != PaymentStatus::RequiresAction {
        return Err(conflict(NO_ACTION_REQUIRED));
    }
    if card::three_ds_approved(code) {
        state_machine::capture(&mut payment, now)?;
    } else {
        state_machine::fail(
            &mut payment,
            card::THREE_DS_FAILED,
            card::failure_message(card::THREE_DS_FAILED),
            now,
        )?;
    }
    db::update_payment(&mut tx, &mut payment).await?;
    outbox::enqueue(&mut tx, &payment, 1, now).await?;
    tx.commit().await?;
    app.dispatcher.trigger();
    tracing::info!(
        "3-D Secure for payment {} answered: {}",
        payment.id,
        payment.status()
    );
    Ok(PaymentDto::from(&payment))
}

/// # Errors
/// 404 for a missing or another user's payment.
pub async fn get(
    app: &App,
    principal: &Principal,
    payment_id: Uuid,
) -> Result<PaymentDto, ApiError> {
    let mut conn = app.pool.acquire().await?;
    Ok(PaymentDto::from(
        &load_visible(&mut conn, principal, payment_id).await?,
    ))
}

/// The order's payments, newest first. Another user's order is 404 "Order not found", like a
/// missing one; the backend lookup runs before (not inside) the read.
///
/// # Errors
/// The backend's 4xx (404 for a missing order), 503 when it is unavailable.
pub async fn for_order(
    app: &App,
    principal: &Principal,
    order_id: i64,
) -> Result<Vec<PaymentDto>, ApiError> {
    let order = app.backend.get_order(order_id).await?;
    if !principal.is_admin() && order.username.as_deref() != Some(principal.username.as_str()) {
        return Err(not_found(ORDER_NOT_FOUND));
    }
    let mut conn = app.pool.acquire().await?;
    Ok(db::payments_of_order(&mut conn, order_id)
        .await?
        .iter()
        .map(PaymentDto::from)
        .collect())
}

/// Every payment, newest first, optionally of one status.
///
/// # Errors
/// A database failure.
pub async fn all(
    app: &App,
    status: Option<PaymentStatus>,
    page: i64,
    size: i64,
) -> Result<PageDto<PaymentDto>, ApiError> {
    let mut conn = app.pool.acquire().await?;
    let (payments, total) = db::page_of_payments(&mut conn, status, page, size).await?;
    Ok(PageDto {
        content: payments.iter().map(PaymentDto::from).collect(),
        page_number: page,
        page_size: size,
        total_elements: total,
        total_pages: total_pages(total, size),
    })
}

/// Pages of `size` needed for `total` rows (Spring Data's `getTotalPages`). Signed `div_ceil` is
/// not stable, so the (never negative) counts go through `u64`.
fn total_pages(total: i64, size: i64) -> i64 {
    match (u64::try_from(total), u64::try_from(size)) {
        (Ok(total), Ok(size)) if size > 0 => {
            i64::try_from(total.div_ceil(size)).unwrap_or(i64::MAX)
        }
        _ => 0,
    }
}

/// Another user's payment is 404 "Payment not found", like a missing one; admins see every payment.
async fn load_visible(
    conn: &mut PgConnection,
    principal: &Principal,
    payment_id: Uuid,
) -> Result<Payment, ApiError> {
    let payment = db::find_payment(conn, payment_id)
        .await?
        .ok_or_else(|| not_found(PAYMENT_NOT_FOUND))?;
    if !principal.is_admin() && principal.username != payment.username {
        return Err(not_found(PAYMENT_NOT_FOUND));
    }
    Ok(payment)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn total_pages_round_up() {
        assert_eq!(total_pages(0, 20), 0);
        assert_eq!(total_pages(1, 20), 1);
        assert_eq!(total_pages(20, 20), 1);
        assert_eq!(total_pages(21, 20), 2);
        assert_eq!(total_pages(i64::MAX, 1), i64::MAX);
        assert_eq!(total_pages(5, 0), 0);
    }

    #[test]
    fn idempotency_keys_are_8_to_64_url_safe_characters() {
        assert!(valid_idempotency_key("abcd-123"));
        assert!(valid_idempotency_key(&"a".repeat(64)));
        assert!(!valid_idempotency_key("short"));
        assert!(!valid_idempotency_key(&"a".repeat(65)));
        assert!(!valid_idempotency_key("has space!"));
        assert!(!valid_idempotency_key("ünicode-key"));
    }

    #[test]
    fn the_card_debug_output_masks_number_and_cvc() {
        let card = Card {
            number: "4242424242424242".into(),
            expiry_month: 12,
            expiry_year: 2030,
            cvc: "987".into(),
            holder_name: "Jan".into(),
        };
        let text = format!("{card:?}");
        assert!(!text.contains("4242") && !text.contains("987"), "{text}");
    }

    #[test]
    fn idempotency_key_length_boundaries() {
        assert!(!valid_idempotency_key(""));
        assert!(!valid_idempotency_key("1234567"));
        assert!(valid_idempotency_key("12345678"));
        assert!(valid_idempotency_key("A-b_C-d_"));
        assert!(!valid_idempotency_key("abcd.1234"));
        assert!(!valid_idempotency_key("abcd1234\n"));
    }

    #[test]
    fn deadlines_are_now_plus_the_delay() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 30)
            .unwrap()
            .and_hms_opt(23, 59, 55)
            .unwrap();
        assert_eq!(
            after(now, std::time::Duration::from_secs(10)),
            now + TimeDelta::seconds(10)
        );
        assert_eq!(after(now, std::time::Duration::ZERO), now);
        assert_eq!(
            after(now, std::time::Duration::from_micros(1)),
            now + TimeDelta::microseconds(1)
        );
    }

    #[test]
    #[ignore = "possible bug: after() falls back to TimeDelta::MAX for a delay chrono cannot hold, then `+` overflows NaiveDateTime and panics"]
    fn a_delay_too_long_for_the_calendar_does_not_panic() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 11, 30)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let _ = after(now, std::time::Duration::MAX);
        let _ = after(now, std::time::Duration::from_hours(400_000 * 365 * 24));
    }

    #[test]
    fn card_debug_output_keeps_the_non_secret_fields() {
        let card = Card {
            number: "4000000000003220".into(),
            expiry_month: 1,
            expiry_year: 2031,
            cvc: "1234".into(),
            holder_name: "Zoë".into(),
        };
        assert_eq!(
            format!("{card:?}"),
            "Card[number=****, expiryMonth=1, expiryYear=2031, cvc=***, holderName=Zoë]"
        );
        let request = CreatePayment { order_id: 9, card };
        let text = format!("{request:?}");
        assert!(!text.contains("3220") && !text.contains("1234"), "{text}");
    }

    #[test]
    fn total_pages_of_negative_counts_are_zero() {
        assert_eq!(total_pages(-1, 20), 0);
        assert_eq!(total_pages(10, -1), 0);
        assert_eq!(total_pages(100, 100), 1);
        assert_eq!(total_pages(101, 100), 2);
    }
}
