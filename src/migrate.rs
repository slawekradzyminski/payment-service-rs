//! Runs the Java service's Flyway migrations (`migrations/V*__*.sql`, byte for byte the same
//! files) and keeps Flyway's own history table, `flyway_schema_history`, with Flyway's checksums.
//! The Rust and the Java service can therefore replace each other on the same database in either
//! direction: each sees the other's migrations as applied. `sqlx::migrate!` would keep its own
//! `_sqlx_migrations` table and try to create the existing tables again.
//!
//! Flyway's rules that matter here: the schema is created when missing (recorded as a `SCHEMA`
//! row of rank 0), every migration runs in its own transaction together with its history row, an
//! applied migration whose checksum differs or that failed stops the start, and applied versions
//! newer than the newest local one are ignored (`ignoreMigrationPatterns=*:future`).

use std::time::Instant;

use sqlx::{AssertSqlSafe, Connection, PgConnection, Row};

/// One versioned migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration {
    pub version: u32,
    pub description: String,
    pub script: String,
    pub sql: &'static str,
}

impl Migration {
    /// Flyway's checksum: CRC-32 of the UTF-8 lines without their line terminators.
    #[must_use]
    pub fn checksum(&self) -> i32 {
        flyway_checksum(self.sql)
    }
}

/// CRC-32 over every line without its terminator (a leading BOM removed), as a signed int.
#[must_use]
#[expect(
    clippy::cast_possible_wrap,
    reason = "Flyway stores the unsigned CRC as a Java int"
)]
pub fn flyway_checksum(sql: &str) -> i32 {
    let mut crc = crc32fast::Hasher::new();
    let text = sql.strip_prefix('\u{feff}').unwrap_or(sql);
    for line in text.split('\n') {
        crc.update(line.strip_suffix('\r').unwrap_or(line).as_bytes());
    }
    // `split` yields an empty last line for a trailing newline; Java's readLine does not, and
    // an empty line adds nothing to the CRC either way.
    crc.finalize() as i32
}

macro_rules! migration {
    ($version:literal, $file:literal) => {
        Migration {
            version: $version,
            description: description($file),
            script: $file.to_owned(),
            sql: include_str!(concat!("../migrations/", $file)),
        }
    };
}

fn description(file: &str) -> String {
    file.split_once("__")
        .map_or(file, |(_, rest)| rest)
        .trim_end_matches(".sql")
        .replace('_', " ")
}

/// The service's migrations in version order.
#[must_use]
pub fn migrations() -> Vec<Migration> {
    vec![
        migration!(1, "V1__payment_schema.sql"),
        migration!(2, "V2__order_payment_locks.sql"),
        migration!(3, "V3__event_feed.sql"),
        migration!(4, "V4__correlation_ids.sql"),
    ]
}

#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("validate failed: {0}")]
    Validate(String),
}

struct Applied {
    version: Option<String>,
    checksum: Option<i32>,
    success: bool,
    kind: String,
}

/// Brings `schema` up to date. Serialised across instances with an advisory lock.
///
/// # Errors
/// The database fails, or the history does not match the local migrations.
pub async fn run(connection: &mut PgConnection, schema: &str) -> Result<usize, MigrateError> {
    let quoted = quote(schema);
    let lock_key = i64::from(flyway_checksum(&format!("flyway-lock:{schema}")));
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(lock_key)
        .execute(&mut *connection)
        .await?;
    let result = migrate_locked(connection, schema, &quoted).await;
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(lock_key)
        .execute(&mut *connection)
        .await?;
    result
}

#[expect(
    clippy::too_many_lines,
    reason = "Flyway's steps in order: create, validate, apply"
)]
async fn migrate_locked(
    connection: &mut PgConnection,
    schema: &str,
    quoted: &str,
) -> Result<usize, MigrateError> {
    let schema_exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_namespace WHERE nspname = $1)")
            .bind(schema)
            .fetch_one(&mut *connection)
            .await?;
    let history_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pg_tables WHERE schemaname = $1 AND tablename = 'flyway_schema_history')",
    )
    .bind(schema)
    .fetch_one(&mut *connection)
    .await?;

    if !history_exists {
        let mut tx = connection.begin().await?;
        if !schema_exists {
            sqlx::raw_sql(AssertSqlSafe(format!("CREATE SCHEMA {quoted}")))
                .execute(&mut *tx)
                .await?;
        }
        sqlx::raw_sql(AssertSqlSafe(format!(
            "CREATE TABLE {quoted}.\"flyway_schema_history\" (\n    \"installed_rank\" INT NOT NULL,\n    \"version\" VARCHAR(50),\n    \"description\" VARCHAR(200) NOT NULL,\n    \"type\" VARCHAR(20) NOT NULL,\n    \"script\" VARCHAR(1000) NOT NULL,\n    \"checksum\" INT,\n    \"installed_by\" VARCHAR(100) NOT NULL,\n    \"installed_on\" TIMESTAMP NOT NULL DEFAULT now(),\n    \"execution_time\" INT NOT NULL,\n    \"success\" BOOLEAN NOT NULL\n);\nALTER TABLE {quoted}.\"flyway_schema_history\" ADD CONSTRAINT \"flyway_schema_history_pk\" PRIMARY KEY (\"installed_rank\");\nCREATE INDEX \"flyway_schema_history_s_idx\" ON {quoted}.\"flyway_schema_history\" (\"success\");"
        )))
        .execute(&mut *tx)
        .await?;
        if !schema_exists {
            sqlx::query(AssertSqlSafe(format!(
                "INSERT INTO {quoted}.\"flyway_schema_history\" (\"installed_rank\", \"version\", \"description\", \"type\", \"script\", \"checksum\", \"installed_by\", \"execution_time\", \"success\") VALUES (0, NULL, '<< Flyway Schema Creation >>', 'SCHEMA', $1, NULL, current_user, 0, true)"
            )))
            .bind(quoted)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }

    let applied: Vec<Applied> = sqlx::query(AssertSqlSafe(format!(
        "SELECT \"version\", \"checksum\", \"success\", \"type\" FROM {quoted}.\"flyway_schema_history\" ORDER BY \"installed_rank\""
    )))
    .fetch_all(&mut *connection)
    .await?
    .into_iter()
    .map(|row| Applied {
        version: row.get(0),
        checksum: row.get(1),
        success: row.get(2),
        kind: row.get(3),
    })
    .collect();

    let local = migrations();
    let newest_local = local.iter().map(|m| m.version).max().unwrap_or(0);
    let mut newest_applied = 0;
    for row in applied.iter().filter(|row| row.kind != "SCHEMA") {
        let Some(version) = row.version.as_deref() else {
            continue;
        };
        if !row.success {
            return Err(MigrateError::Validate(format!(
                "detected failed migration to version {version}"
            )));
        }
        let number: u32 = version
            .parse()
            .map_err(|_| MigrateError::Validate(format!("unknown applied version {version}")))?;
        newest_applied = newest_applied.max(number);
        match local.iter().find(|m| m.version == number) {
            Some(migration) if row.checksum != Some(migration.checksum()) => {
                return Err(MigrateError::Validate(format!(
                    "migration checksum mismatch for version {version}: applied {:?}, local {}",
                    row.checksum,
                    migration.checksum()
                )));
            }
            Some(_) => {}
            None if number > newest_local => {
                tracing::warn!(
                    "Schema has version {version}, newer than the newest local migration {newest_local}"
                );
            }
            None => {
                return Err(MigrateError::Validate(format!(
                    "detected applied migration not resolved locally: {version}"
                )));
            }
        }
    }

    let mut ran = 0;
    for migration in &local {
        let already = applied
            .iter()
            .any(|row| row.version.as_deref() == Some(&migration.version.to_string()));
        if already {
            continue;
        }
        if migration.version < newest_applied {
            return Err(MigrateError::Validate(format!(
                "detected resolved migration not applied to database: {}",
                migration.version
            )));
        }
        let started = Instant::now();
        let mut tx = connection.begin().await?;
        sqlx::raw_sql(AssertSqlSafe(format!("SET LOCAL search_path TO {quoted}")))
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(migration.sql).execute(&mut *tx).await?;
        let rank: i32 = sqlx::query_scalar(AssertSqlSafe(format!(
            "SELECT COALESCE(MAX(\"installed_rank\"), 0) + 1 FROM {quoted}.\"flyway_schema_history\""
        )))
        .fetch_one(&mut *tx)
        .await?;
        let elapsed = i32::try_from(started.elapsed().as_millis()).unwrap_or(i32::MAX);
        sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {quoted}.\"flyway_schema_history\" (\"installed_rank\", \"version\", \"description\", \"type\", \"script\", \"checksum\", \"installed_by\", \"execution_time\", \"success\") VALUES ($1, $2, $3, 'SQL', $4, $5, current_user, $6, true)"
        )))
        .bind(rank)
        .bind(migration.version.to_string())
        .bind(&migration.description)
        .bind(&migration.script)
        .bind(migration.checksum())
        .bind(elapsed)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        tracing::info!(
            "Migrating schema {quoted} to version \"{} - {}\"",
            migration.version,
            migration.description
        );
        ran += 1;
    }
    if ran == 0 {
        tracing::info!("Schema {quoted} is up to date. No migration necessary.");
    } else {
        tracing::info!("Successfully applied {ran} migrations to schema {quoted}");
    }
    Ok(ran)
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_equal_the_ones_flyway_recorded_for_the_java_service() {
        // installed_rank 1-4 of flyway_schema_history written by payment-service 1.4.1
        let expected = [1_164_699_294, 582_711_440, -227_795_675, -1_914_717_681];
        let actual: Vec<i32> = migrations().iter().map(Migration::checksum).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn descriptions_and_scripts_follow_the_file_names() {
        let all = migrations();
        assert_eq!(all[0].description, "payment schema");
        assert_eq!(all[1].description, "order payment locks");
        assert_eq!(all[3].script, "V4__correlation_ids.sql");
        assert_eq!(
            all.iter().map(|m| m.version).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
    }

    #[test]
    fn line_terminators_do_not_change_the_checksum() {
        assert_eq!(flyway_checksum("a\nb\n"), flyway_checksum("a\r\nb"));
        assert_eq!(flyway_checksum("\u{feff}a\nb"), flyway_checksum("a\nb"));
    }

    #[test]
    fn descriptions_drop_the_version_prefix_and_extension() {
        assert_eq!(description("V12__add_index_on_x.sql"), "add index on x");
        assert_eq!(description("V1__a__b.sql"), "a  b");
        assert_eq!(description("plain.sql"), "plain");
        assert_eq!(description("V2__no_extension"), "no extension");
    }

    #[test]
    fn identifiers_are_quoted_with_doubled_quotes() {
        assert_eq!(quote("payment"), "\"payment\"");
        assert_eq!(quote("we\"ird"), "\"we\"\"ird\"");
        assert_eq!(quote(""), "\"\"");
    }

    #[test]
    fn checksum_edge_cases() {
        assert_eq!(flyway_checksum(""), 0);
        assert_eq!(flyway_checksum("\u{feff}"), 0);
        assert_eq!(flyway_checksum("a\n"), flyway_checksum("a"));
        // Empty lines add nothing, so blank lines between statements do not count.
        assert_eq!(flyway_checksum("a\n\nb"), flyway_checksum("a\nb"));
        // A lone carriage return is not a line break.
        assert_ne!(flyway_checksum("a\rb"), flyway_checksum("a\nb"));
        assert_ne!(flyway_checksum("a b"), flyway_checksum("ab"));
    }

    #[test]
    fn every_migration_has_sql_and_versions_ascend() {
        let all = migrations();
        assert!(all.iter().all(|m| !m.sql.trim().is_empty()));
        assert!(all.windows(2).all(|pair| pair[0].version < pair[1].version));
        assert!(
            all.iter()
                .all(|m| m.script.starts_with(&format!("V{}__", m.version)))
        );
    }
}
