//! The Flyway-compatible migrator.

use payment_service_rs::{db, migrate};
use sqlx::Row;

use crate::support::*;

async fn pool_for_fresh_database() -> (sqlx::PgPool, payment_service_rs::config::Config) {
    let mut env = fresh_database().await;
    env.insert("PAYMENT_WEBHOOK_SECRET".into(), "s".into());
    let config = payment_service_rs::config::Config::from_map(&env).unwrap();
    (db::pool(&config.db), config)
}

#[tokio::test]
async fn a_fresh_database_gets_the_schema_and_flyways_history() {
    let (pool, config) = pool_for_fresh_database().await;
    let mut connection = pool.acquire().await.unwrap();
    assert_eq!(
        migrate::run(&mut connection, &config.db.schema)
            .await
            .unwrap(),
        5
    );
    let rows = sqlx::query("SELECT installed_rank, version, description, type, script, checksum, success FROM payment.flyway_schema_history ORDER BY installed_rank")
        .fetch_all(&pool)
        .await
        .unwrap();
    let history: Vec<(
        i32,
        Option<String>,
        String,
        String,
        String,
        Option<i32>,
        bool,
    )> = rows
        .iter()
        .map(|r| {
            (
                r.get(0),
                r.get(1),
                r.get(2),
                r.get(3),
                r.get(4),
                r.get(5),
                r.get(6),
            )
        })
        .collect();
    assert_eq!(
        history[0],
        (
            0,
            None,
            "<< Flyway Schema Creation >>".into(),
            "SCHEMA".into(),
            "\"payment\"".into(),
            None,
            true
        )
    );
    assert_eq!(
        history[1],
        (
            1,
            Some("1".into()),
            "payment schema".into(),
            "SQL".into(),
            "V1__payment_schema.sql".into(),
            Some(1_164_699_294),
            true
        )
    );
    assert_eq!(history[4].4, "V4__correlation_ids.sql");
    let cursor: i64 = sqlx::query_scalar(
        "SELECT last_sequence FROM payment.event_cursors WHERE consumer = 'payment-service'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(cursor, 0);
    assert_eq!(
        migrate::run(&mut connection, &config.db.schema)
            .await
            .unwrap(),
        0,
        "a second run is a no-op"
    );
}

#[tokio::test]
async fn an_existing_schema_without_history_is_migrated_without_a_schema_row() {
    let (pool, config) = pool_for_fresh_database().await;
    sqlx::raw_sql("CREATE SCHEMA payment")
        .execute(&pool)
        .await
        .unwrap();
    let mut connection = pool.acquire().await.unwrap();
    migrate::run(&mut connection, &config.db.schema)
        .await
        .unwrap();
    let ranks: Vec<i32> =
        sqlx::query_scalar("SELECT installed_rank FROM payment.flyway_schema_history ORDER BY 1")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(ranks, vec![1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn a_changed_or_failed_migration_stops_the_start_and_newer_versions_are_ignored() {
    let (pool, config) = pool_for_fresh_database().await;
    let mut connection = pool.acquire().await.unwrap();
    migrate::run(&mut connection, &config.db.schema)
        .await
        .unwrap();
    sqlx::raw_sql("INSERT INTO payment.flyway_schema_history (installed_rank, version, description, type, script, checksum, installed_by, execution_time, success) VALUES (6, '6', 'future', 'SQL', 'V6__future.sql', 1, 'x', 0, true)")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        migrate::run(&mut connection, &config.db.schema)
            .await
            .unwrap(),
        0,
        "a newer schema is accepted"
    );
    sqlx::raw_sql("UPDATE payment.flyway_schema_history SET checksum = 42 WHERE version = '2'")
        .execute(&pool)
        .await
        .unwrap();
    let error = migrate::run(&mut connection, &config.db.schema)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("checksum mismatch for version 2"),
        "{error}"
    );
    sqlx::raw_sql("UPDATE payment.flyway_schema_history SET checksum = 582711440, success = false WHERE version = '2'").execute(&pool).await.unwrap();
    assert!(
        migrate::run(&mut connection, &config.db.schema)
            .await
            .is_err()
    );
}
