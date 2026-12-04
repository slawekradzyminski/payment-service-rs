//! The connection pool and every query against the schema in `migrations/`.

use std::time::Duration;

use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgRow};
use sqlx::{PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::config::DbConfig;
use crate::error::StoreError;
use crate::model::{CardBrand, Payment, PaymentRecord, PaymentStatus, Settlement, cents};

/// Connection options; `search_path` is the configured schema (JDBC `currentSchema`).
#[must_use]
pub fn connect_options(config: &DbConfig) -> PgConnectOptions {
    PgConnectOptions::new()
        .host(&config.host)
        .port(config.port)
        .database(&config.database)
        .username(&config.username)
        .password(&config.password)
        .options([("search_path", config.schema.as_str())])
}

/// A small pool (at most 3 connections, 1 idle): the backend's Postgres is shared and
/// memory-capped.
#[must_use]
pub fn pool(config: &DbConfig) -> PgPool {
    PgPoolOptions::new()
        .max_connections(config.max_connections)
        .min_connections(config.min_connections)
        .idle_timeout(Duration::from_secs(120))
        .acquire_timeout(Duration::from_secs(30))
        .connect_lazy_with(connect_options(config))
}

macro_rules! payment_columns {
    () => {
        "id, order_id, username, status, amount, refunded_amount, currency, card_brand, card_last4, failure_code, failure_message, settlement, settle_at, correlation_request_id, traceparent, version, created_at, updated_at"
    };
}

fn payment(row: &PgRow) -> Result<Payment, sqlx::Error> {
    let decode = |column: &str, value: Option<String>| {
        sqlx::Error::Decode(format!("payments.{column} has an unknown value {value:?}").into())
    };
    let status: String = row.try_get("status")?;
    let brand: String = row.try_get("card_brand")?;
    let settlement: Option<String> = row.try_get("settlement")?;
    Ok(Payment::restore(PaymentRecord {
        id: row.try_get("id")?,
        order_id: row.try_get("order_id")?,
        username: row.try_get("username")?,
        status: PaymentStatus::parse(&status)
            .ok_or_else(|| decode("status", Some(status.clone())))?,
        // numeric(12, 2): PostgreSQL sends 0.00 as 0, so the scale is restored.
        amount: cents(row.try_get("amount")?),
        refunded_amount: cents(row.try_get("refunded_amount")?),
        currency: row.try_get("currency")?,
        card_brand: CardBrand::parse(&brand)
            .ok_or_else(|| decode("card_brand", Some(brand.clone())))?,
        card_last4: row.try_get("card_last4")?,
        failure_code: row.try_get("failure_code")?,
        failure_message: row.try_get("failure_message")?,
        settlement: match settlement {
            None => None,
            Some(name) => Some(
                Settlement::parse(&name).ok_or_else(|| decode("settlement", Some(name.clone())))?,
            ),
        },
        settle_at: row.try_get("settle_at")?,
        correlation_request_id: row.try_get("correlation_request_id")?,
        traceparent: row.try_get("traceparent")?,
        version: row.try_get("version")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    }))
}

fn statuses(list: &[PaymentStatus]) -> Vec<String> {
    list.iter().map(|s| s.as_str().to_owned()).collect()
}

pub async fn find_payment(
    conn: &mut PgConnection,
    id: Uuid,
) -> Result<Option<Payment>, StoreError> {
    let row = sqlx::query(concat!(
        "SELECT ",
        payment_columns!(),
        " FROM payments WHERE id = $1"
    ))
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(row.as_ref().map(payment).transpose()?)
}

pub async fn payments_of_order(
    conn: &mut PgConnection,
    order_id: i64,
) -> Result<Vec<Payment>, StoreError> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        payment_columns!(),
        " FROM payments WHERE order_id = $1 ORDER BY created_at DESC, id DESC"
    ))
    .bind(order_id)
    .fetch_all(conn)
    .await?;
    Ok(rows.iter().map(payment).collect::<Result<_, _>>()?)
}

pub async fn order_has_payment_in(
    conn: &mut PgConnection,
    order_id: i64,
    status: &[PaymentStatus],
) -> Result<bool, StoreError> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM payments WHERE order_id = $1 AND status = ANY($2))",
    )
    .bind(order_id)
    .bind(statuses(status))
    .fetch_one(conn)
    .await?)
}

/// The order's card payment that refunds go to (at most one exists; newest first just in case).
pub async fn captured_payment_of_order(
    conn: &mut PgConnection,
    order_id: i64,
    status: &[PaymentStatus],
) -> Result<Option<Payment>, StoreError> {
    let row = sqlx::query(concat!(
        "SELECT ",
        payment_columns!(),
        " FROM payments WHERE order_id = $1 AND status = ANY($2) ORDER BY created_at DESC LIMIT 1"
    ))
    .bind(order_id)
    .bind(statuses(status))
    .fetch_optional(conn)
    .await?;
    Ok(row.as_ref().map(payment).transpose()?)
}

/// The order's `REQUIRES_ACTION` payments whose 3-D Secure deadline has passed.
pub async fn expired_challenges_of_order(
    conn: &mut PgConnection,
    order_id: i64,
    now: NaiveDateTime,
) -> Result<Vec<Payment>, StoreError> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        payment_columns!(),
        " FROM payments WHERE order_id = $1 AND status = 'REQUIRES_ACTION' AND settle_at <= $2"
    ))
    .bind(order_id)
    .bind(now)
    .fetch_all(conn)
    .await?;
    Ok(rows.iter().map(payment).collect::<Result<_, _>>()?)
}

/// One page of payments (all, or of one status), newest first, and the total count.
pub async fn page_of_payments(
    conn: &mut PgConnection,
    status: Option<PaymentStatus>,
    page: i64,
    size: i64,
) -> Result<(Vec<Payment>, i64), StoreError> {
    let status = status.map(|s| s.as_str().to_owned());
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM payments WHERE ($1::varchar IS NULL OR status = $1)",
    )
    .bind(&status)
    .fetch_one(&mut *conn)
    .await?;
    let rows = sqlx::query(concat!("SELECT ", payment_columns!(), " FROM payments WHERE ($1::varchar IS NULL OR status = $1) ORDER BY created_at DESC, id DESC LIMIT $2 OFFSET $3"))
    .bind(&status)
    .bind(size)
    .bind(page.saturating_mul(size))
    .fetch_all(conn)
    .await?;
    Ok((rows.iter().map(payment).collect::<Result<_, _>>()?, total))
}

/// Payments whose deadline has passed, oldest first: `PROCESSING` ones settle, `REQUIRES_ACTION` expire.
pub async fn due_for_settlement(
    conn: &mut PgConnection,
    now: NaiveDateTime,
    limit: i64,
) -> Result<Vec<Payment>, StoreError> {
    let rows = sqlx::query(concat!("SELECT ", payment_columns!(), " FROM payments WHERE status IN ('PROCESSING', 'REQUIRES_ACTION') AND settle_at <= $1 ORDER BY settle_at LIMIT $2"))
    .bind(now)
    .bind(limit)
    .fetch_all(conn)
    .await?;
    Ok(rows.iter().map(payment).collect::<Result<_, _>>()?)
}

pub async fn insert_payment(conn: &mut PgConnection, p: &Payment) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO payments (id, order_id, username, status, amount, refunded_amount, currency, card_brand, card_last4, failure_code, failure_message, settlement, settle_at, correlation_request_id, traceparent, version, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)",
    )
    .bind(p.id)
    .bind(p.order_id)
    .bind(&p.username)
    .bind(p.status().as_str())
    .bind(p.amount())
    .bind(p.refunded_amount())
    .bind(&p.currency)
    .bind(p.card_brand.as_str())
    .bind(&p.card_last4)
    .bind(p.failure_code())
    .bind(p.failure_message())
    .bind(p.settlement().map(Settlement::as_str))
    .bind(p.settle_at())
    .bind(&p.correlation_request_id)
    .bind(&p.traceparent)
    .bind(p.version())
    .bind(p.created_at)
    .bind(p.updated_at())
    .execute(conn)
    .await?;
    Ok(())
}

/// Saves a changed payment with the optimistic-lock check: bumps `version` on
/// success, fails with [`StoreError::OptimisticLock`] when another update came first.
pub async fn update_payment(conn: &mut PgConnection, p: &mut Payment) -> Result<(), StoreError> {
    let updated = sqlx::query(
        "UPDATE payments SET status = $1, amount = $2, refunded_amount = $3, failure_code = $4, failure_message = $5, settlement = $6, settle_at = $7, updated_at = $8, version = version + 1 WHERE id = $9 AND version = $10",
    )
    .bind(p.status().as_str())
    .bind(p.amount())
    .bind(p.refunded_amount())
    .bind(p.failure_code())
    .bind(p.failure_message())
    .bind(p.settlement().map(Settlement::as_str))
    .bind(p.settle_at())
    .bind(p.updated_at())
    .bind(p.id)
    .bind(p.version())
    .execute(conn)
    .await?
    .rows_affected();
    if updated == 0 {
        return Err(StoreError::OptimisticLock);
    }
    p.saved();
    Ok(())
}

/// An `Idempotency-Key` a caller used, with the request fingerprint and its payment.
#[derive(Debug, Clone)]
pub struct IdempotencyKey {
    pub request_hash: String,
    pub payment_id: Uuid,
}

pub async fn find_idempotency_key(
    conn: &mut PgConnection,
    username: &str,
    key: &str,
) -> Result<Option<IdempotencyKey>, StoreError> {
    let row = sqlx::query(
        "SELECT request_hash, payment_id FROM payment_idempotency_keys WHERE username = $1 AND idempotency_key = $2",
    )
    .bind(username)
    .bind(key)
    .fetch_optional(conn)
    .await?;
    Ok(row.map(|row| IdempotencyKey {
        request_hash: row.get(0),
        payment_id: row.get(1),
    }))
}

pub async fn insert_idempotency_key(
    conn: &mut PgConnection,
    username: &str,
    key: &str,
    request_hash: &str,
    payment_id: Uuid,
    created_at: NaiveDateTime,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO payment_idempotency_keys (username, idempotency_key, request_hash, payment_id, created_at) VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(username)
    .bind(key)
    .bind(request_hash)
    .bind(payment_id)
    .bind(created_at)
    .execute(conn)
    .await?;
    Ok(())
}

/// Takes the order's payment lock for the rest of the transaction (`OrderPaymentLocks`): the row
/// is locked with `SELECT ... FOR UPDATE`, created first with `INSERT ... ON CONFLICT DO NOTHING`
/// when missing (a concurrent creator waits for the first insert to commit). All on the caller's
/// connection, so taking the lock never needs a second pooled connection.
pub async fn lock_order(conn: &mut PgConnection, order_id: i64) -> Result<(), StoreError> {
    let select = "SELECT order_id FROM order_payment_locks WHERE order_id = $1 FOR UPDATE";
    if sqlx::query(select)
        .bind(order_id)
        .fetch_optional(&mut *conn)
        .await?
        .is_some()
    {
        return Ok(());
    }
    sqlx::query("INSERT INTO order_payment_locks (order_id) VALUES ($1) ON CONFLICT DO NOTHING")
        .bind(order_id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(select)
        .bind(order_id)
        .fetch_optional(conn)
        .await?
        .map(|_| ())
        .ok_or_else(|| StoreError::Infrastructure("Order payment lock row is missing".to_owned()))
}

/// A payment result waiting to be (or already) delivered to the backend (table `payment_outbox`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxRow {
    pub id: i64,
    pub request_id: Uuid,
    pub payment_id: Uuid,
    pub order_id: i64,
    pub payload: String,
    pub correlation_request_id: Option<String>,
    pub traceparent: Option<String>,
    pub attempts: i32,
    pub next_attempt_at: NaiveDateTime,
    pub sent_at: Option<NaiveDateTime>,
    pub last_error: Option<String>,
    pub created_at: NaiveDateTime,
}

macro_rules! outbox_columns {
    () => {
        "id, request_id, payment_id, order_id, payload, correlation_request_id, traceparent, attempts, next_attempt_at, sent_at, last_error, created_at"
    };
}

fn outbox_row(row: &PgRow) -> Result<OutboxRow, sqlx::Error> {
    Ok(OutboxRow {
        id: row.try_get("id")?,
        request_id: row.try_get("request_id")?,
        payment_id: row.try_get("payment_id")?,
        order_id: row.try_get("order_id")?,
        payload: row.try_get("payload")?,
        correlation_request_id: row.try_get("correlation_request_id")?,
        traceparent: row.try_get("traceparent")?,
        attempts: row.try_get("attempts")?,
        next_attempt_at: row.try_get("next_attempt_at")?,
        sent_at: row.try_get("sent_at")?,
        last_error: row.try_get("last_error")?,
        created_at: row.try_get("created_at")?,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "one argument per column of the row"
)]
pub async fn insert_outbox(
    conn: &mut PgConnection,
    request_id: Uuid,
    payment_id: Uuid,
    order_id: i64,
    payload: &str,
    correlation_request_id: Option<&str>,
    traceparent: Option<&str>,
    now: NaiveDateTime,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO payment_outbox (request_id, payment_id, order_id, payload, correlation_request_id, traceparent, attempts, next_attempt_at, created_at) VALUES ($1, $2, $3, $4, $5, $6, 0, $7, $7)",
    )
    .bind(request_id)
    .bind(payment_id)
    .bind(order_id)
    .bind(payload)
    .bind(correlation_request_id)
    .bind(traceparent)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}

/// Undelivered results whose next attempt is due, oldest first.
///
/// No `FOR UPDATE SKIP LOCKED`: the rows are read outside any transaction that lasts through
/// the delivery, so row locks would be released before the send and claim nothing. One delivery
/// run at a time per instance is guaranteed by the dispatcher's mutex, the service runs as a
/// single instance per stack, and a result delivered twice is harmless (the backend
/// deduplicates by `requestId`, as the duplicate-notification card shows). Several instances
/// would need a claim with a lease (`UPDATE ... SET next_attempt_at = now + lease ... RETURNING`)
/// rather than a lock.
pub async fn due_outbox(
    conn: &mut PgConnection,
    now: NaiveDateTime,
    max_attempts: i32,
    limit: i64,
) -> Result<Vec<OutboxRow>, StoreError> {
    let rows = sqlx::query(concat!("SELECT ", outbox_columns!(), " FROM payment_outbox WHERE sent_at IS NULL AND attempts < $1 AND next_attempt_at <= $2 ORDER BY id LIMIT $3"))
    .bind(max_attempts)
    .bind(now)
    .bind(limit)
    .fetch_all(conn)
    .await?;
    Ok(rows.iter().map(outbox_row).collect::<Result<_, _>>()?)
}

pub async fn outbox_of_payment(
    conn: &mut PgConnection,
    payment_id: Uuid,
) -> Result<Vec<OutboxRow>, StoreError> {
    let rows = sqlx::query(concat!(
        "SELECT ",
        outbox_columns!(),
        " FROM payment_outbox WHERE payment_id = $1 ORDER BY id"
    ))
    .bind(payment_id)
    .fetch_all(conn)
    .await?;
    Ok(rows.iter().map(outbox_row).collect::<Result<_, _>>()?)
}

pub async fn find_outbox(
    conn: &mut PgConnection,
    id: i64,
) -> Result<Option<OutboxRow>, StoreError> {
    let row = sqlx::query(concat!(
        "SELECT ",
        outbox_columns!(),
        " FROM payment_outbox WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(conn)
    .await?;
    Ok(row.as_ref().map(outbox_row).transpose()?)
}

pub async fn save_outbox(conn: &mut PgConnection, row: &OutboxRow) -> Result<(), StoreError> {
    sqlx::query(
        "UPDATE payment_outbox SET attempts = $1, next_attempt_at = $2, sent_at = $3, last_error = $4 WHERE id = $5",
    )
    .bind(row.attempts)
    .bind(row.next_attempt_at)
    .bind(row.sent_at)
    .bind(&row.last_error)
    .bind(row.id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Rows still to be delivered: not sent and not given up (ADR 3 "pending"), due or backing off.
pub async fn count_pending_outbox(
    conn: &mut PgConnection,
    max_attempts: i32,
) -> Result<i64, StoreError> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM payment_outbox WHERE sent_at IS NULL AND attempts < $1",
    )
    .bind(max_attempts)
    .fetch_one(conn)
    .await?)
}

/// A card refund the backend booked (table `refunds`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refund {
    pub id: Uuid,
    pub request_id: Uuid,
    pub payment_id: Uuid,
    pub order_id: i64,
    pub amount: Decimal,
    pub reason: Option<String>,
    pub payment_status: PaymentStatus,
    pub correlation_request_id: Option<String>,
    pub trace_id: Option<String>,
    pub created_at: NaiveDateTime,
}

pub async fn find_refund_by_request(
    conn: &mut PgConnection,
    request_id: Uuid,
) -> Result<Option<Uuid>, StoreError> {
    Ok(
        sqlx::query_scalar("SELECT id FROM refunds WHERE request_id = $1")
            .bind(request_id)
            .fetch_optional(conn)
            .await?,
    )
}

pub async fn insert_refund(conn: &mut PgConnection, refund: &Refund) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO refunds (id, request_id, payment_id, order_id, amount, reason, payment_status, correlation_request_id, trace_id, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(refund.id)
    .bind(refund.request_id)
    .bind(refund.payment_id)
    .bind(refund.order_id)
    .bind(refund.amount)
    .bind(&refund.reason)
    .bind(refund.payment_status.as_str())
    .bind(&refund.correlation_request_id)
    .bind(&refund.trace_id)
    .bind(refund.created_at)
    .execute(conn)
    .await?;
    Ok(())
}

/// The consumer's cursor, locked for the rest of the transaction; created at 0 when missing.
pub async fn locked_cursor(
    conn: &mut PgConnection,
    consumer: &str,
    now: NaiveDateTime,
) -> Result<i64, StoreError> {
    let select = "SELECT last_sequence FROM event_cursors WHERE consumer = $1 FOR UPDATE";
    if let Some(sequence) = sqlx::query_scalar(select)
        .bind(consumer)
        .fetch_optional(&mut *conn)
        .await?
    {
        return Ok(sequence);
    }
    sqlx::query("INSERT INTO event_cursors (consumer, last_sequence, updated_at) VALUES ($1, 0, $2) ON CONFLICT DO NOTHING")
        .bind(consumer)
        .bind(now)
        .execute(&mut *conn)
        .await?;
    Ok(sqlx::query_scalar(select)
        .bind(consumer)
        .fetch_one(conn)
        .await?)
}

pub async fn cursor(conn: &mut PgConnection, consumer: &str) -> Result<i64, StoreError> {
    Ok(
        sqlx::query_scalar("SELECT last_sequence FROM event_cursors WHERE consumer = $1")
            .bind(consumer)
            .fetch_optional(conn)
            .await?
            .unwrap_or(0),
    )
}

pub async fn set_cursor(
    conn: &mut PgConnection,
    consumer: &str,
    sequence: i64,
    now: NaiveDateTime,
) -> Result<(), StoreError> {
    sqlx::query("UPDATE event_cursors SET last_sequence = $1, updated_at = $2 WHERE consumer = $3")
        .bind(sequence)
        .bind(now)
        .bind(consumer)
        .execute(conn)
        .await?;
    Ok(())
}

pub async fn is_processed(conn: &mut PgConnection, event_id: Uuid) -> Result<bool, StoreError> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM processed_events WHERE event_id = $1)")
            .bind(event_id)
            .fetch_one(conn)
            .await?,
    )
}

pub async fn mark_processed(
    conn: &mut PgConnection,
    event_id: Uuid,
    now: NaiveDateTime,
) -> Result<(), StoreError> {
    sqlx::query("INSERT INTO processed_events (event_id, processed_at) VALUES ($1, $2)")
        .bind(event_id)
        .bind(now)
        .execute(conn)
        .await?;
    Ok(())
}

/// Keeps a poison feed event with the reason it could not be handled.
pub async fn park(
    conn: &mut PgConnection,
    event: &crate::backend::FeedEvent,
    reason: &str,
    now: NaiveDateTime,
) -> Result<(), StoreError> {
    sqlx::query(
        "INSERT INTO parked_events (event_id, sequence, type, order_id, data, reason, parked_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(event.id)
    .bind(event.sequence)
    .bind(event.kind.as_deref().unwrap_or("null"))
    .bind(event.order_id)
    .bind(event.data.to_string())
    .bind(reason)
    .bind(now)
    .execute(conn)
    .await?;
    Ok(())
}
