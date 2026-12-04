# payment-service-rs

Simulated card payments for the Awesome Testing stack: a fake card provider with deterministic
test cards, 3-D Secure, asynchronous settlement, signed result notifications to the backend and
card refunds from the backend's commerce event feed.

```bash
cargo test --locked                                   # needs Docker for the PostgreSQL container
docker build -t payment-service-rs:local .
scripts/container-smoke.sh payment-service-rs:local   # the container contract CI checks
```

Port 4004 · OpenAPI `/v3/api-docs` · Health `/actuator/health` · Metrics `/actuator/prometheus` ·
container healthcheck `/app/payment-service-rs health` (alias `healthcheck`).

## Modules

| Area | Module |
| --- | --- |
| Configuration from the environment | `config.rs` |
| Routes, request pipeline, actuator | `http.rs`, `request.rs`, `lenient.rs` |
| Error bodies | `error.rs` |
| Access tokens (RS256, JWKS cache by `kid`) | `jwt.rs` |
| Correlation ids (`X-Request-Id`, `traceparent`) | `correlation.rs` |
| Tracing (OpenTelemetry, OTLP HTTP) | `telemetry.rs` |
| Payments, per-order lock | `payments.rs`, `db.rs` |
| Payment lifecycle | `model/state_machine.rs` |
| Test cards | `card.rs` |
| Result notifications and their outbox | `outbox.rs`, `signature.rs`, `metrics.rs` |
| Settlement job | `settlement.rs` |
| Card refunds from the event feed | `refunds.rs`, `events.rs` |
| Backend internal-API client | `backend.rs` |
| Panic supervision of jobs and tasks | `supervise.rs` |
| Schema migrations | `migrate.rs`, `migrations/` |
| Training bug mode (`APP_BUG_MODE`, refused with `APP_DEPLOYMENT=production`) | `bugs.rs` |

## Design notes

- **Compatibility names.** Environment variables (`SPRING_PROFILES_ACTIVE`,
  `SPRING_DATASOURCE_*`), the JDBC-style datasource URL (`currentSchema`),
  duration formats (`PT10S`, `10s`), the actuator media type, the error bodies and the metric
  names (`http_server_requests_seconds`, `hikaricp_connections*`) keep the names existing
  deployments, dashboards and clients use.
- **Money.** `rust_decimal::Decimal` everywhere, rounded half-up to cents and serialised as JSON
  numbers with their scale (`42.50`) via serde_json's `arbitrary_precision`. PostgreSQL sends a
  zero `numeric(12,2)` as `0`, so every amount read from the database is rescaled.
- **Schema history.** `migrate.rs` keeps a Flyway-format `flyway_schema_history` table (CRC-32
  checksums, a `SCHEMA` row, one transaction per migration, newer versions ignored), so databases
  migrated earlier keep working. `sqlx::migrate!` would use its own table and try to recreate
  the tables.
- **Event feed.** `card-refund.requested` events are polled every 5 s. A poison event (malformed
  payload, no `id`, an integrity violation) is written to `parked_events` with the reason,
  recorded as processed and passed; any other failure stops the poll with the cursor unchanged,
  so the next poll retries it. To handle a parked event again after a fix, delete its
  `processed_events` row and move the cursor back before its `sequence`.
- **Correlation ids** live in a Tokio task-local scope, so a scope never leaks onto another task.
- **Failure handling.** A panicking request answers the standard 500 body; a panicking background
  job is logged at ERROR and restarted with a backoff of 1 s doubling to 60 s. A settlement run continues past a payment that fails on
  the database. An access token without `exp` is refused. A failed JWKS fetch does not start the
  refresh interval, so the next unknown `kid` fetches again.
- **Container.** Distroless image without a shell; the healthcheck is the binary's own `health`
  subcommand. Command-line arguments are ignored.
