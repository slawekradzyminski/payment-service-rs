# Porting payment-service to Rust

The Rust service replaces `slawekradzyminski/payment-service:1.4.1` (tag `v1.4.1`, the same tree
as `origin/master` bc9b841 on 2026-11-29) without changing what the backend, the gateway, the
broker or the database see. This file maps the Java service to the Rust modules, lists the
deliberate differences and records how parity was verified.

## What the service is

Simulated card payments for the Awesome Testing stack: a fake provider with deterministic test
cards, 3-D Secure, asynchronous settlement, signed result notifications to the backend and card
refunds from the backend's commerce events. Port 4004. The backend never calls it.

## Map

| Java | Rust | Notes |
| --- | --- | --- |
| `application*.yml`, profiles | `config.rs` | Same env vars and defaults; the `docker` profile still requires `PAYMENT_SERVICE_TOKEN`/`PAYMENT_WEBHOOK_SECRET`; `SPRING_DATASOURCE_URL` is parsed as a JDBC URL (`currentSchema`); Spring duration formats (`PT10S`, `10s`) |
| `PaymentController`, `AdminPaymentController` | `http.rs`, `request.rs` | Routes, binding and validation messages, Jackson coercions (`lenient.rs`) |
| `GlobalExceptionHandlerController`, `ErrorResponses` | `error.rs`, `http.rs` | `{"message"}`, field maps, Spring Boot's `{timestamp,status,error,path}` for 404/405/415/500 |
| `WebSecurityConfig`, `JwtTokenFilter`, `JwtTokenValidator`, `BackendKeyLocator` | `http.rs` (pipeline), `jwt.rs` | RS256 only, JWKS cache by `kid`, one throttled refetch, roles from `auth` |
| `CorrelationFilter`, `CorrelationInterceptor`, `Correlation` | `correlation.rs`, `http.rs`, `backend.rs` | MDC replaced by a Tokio task-local |
| `Spans`, `SwitchableSampler`, `TracingConfig` | `telemetry.rs` | OpenTelemetry SDK + OTLP HTTP; same span names, kinds and parents |
| `PaymentService`, `OrderPaymentLocks` | `payments.rs`, `db.rs` | Same check order; row lock `order_payment_locks`; no pooled connection held during backend calls |
| `PaymentStateMachine` | `model/state_machine.rs` (re-exported as `state_machine`) | Lifecycle fields of `Payment` are private to `model`, so only the state machine changes them |
| `CardChecks`, `FakeCardProvider` | `card.rs` | |
| `PaymentResultOutbox`, `PaymentResultDispatcher`, `PaymentSignature`, `PaymentOutboxMetrics` | `outbox.rs`, `signature.rs`, `metrics.rs` | Worker task with coalesced triggers; backoff 30 s doubling to 30 min, 10 attempts |
| `SettlementJob` | `settlement.rs` | |
| `RefundService`, `CardRefundRequestedHandler`, `EventFeedPoller` | `refunds.rs`, `events.rs` | Poison/transient classification as in `isPoisonEvent` |
| `EventBrokerConfig`, `EventBrokerListener` | `broker.rs` | AMQP 1.0 instead of the Artemis core protocol (below) |
| `RestBackendClient`, `BackendErrorMapper` | `backend.rs` | 2 s connect / 10 s read timeout, plus a 12 s cap on the whole call (a trickling answer cannot hold a call open), no redirects, HTTP/1.1 |
| (Spring's per-run exception handling) | `supervise.rs` | Panics caught per job run / task and restarted with backoff |
| `ClockConfig` | `clock.rs` | Microsecond clock, Jackson's `LocalDateTime` format |
| Flyway | `migrate.rs` | The same four files in `migrations/`, unchanged |
| SpringDoc | `openapi/` | The Java service's generated document, served as is |
| Actuator | `http.rs` | `health` (+ `liveness`/`readiness`), `prometheus`, `/actuator` links |
| `scripts/native-smoke.sh` | `scripts/container-smoke.sh` | Same checks, ported unchanged apart from names and port |

## Key decisions

- **Money.** `rust_decimal::Decimal` everywhere, rounded half-up to cents (`BigDecimal.setScale(2,
  HALF_UP)`), serialized as JSON numbers with their scale (`42.50`) via serde_json's
  `arbitrary_precision`. PostgreSQL sends a zero `numeric(12,2)` as `0`, so every amount read
  from the database is rescaled to two decimals.
- **Schema and Flyway.** `sqlx::migrate!` keeps its own `_sqlx_migrations` table, so it would
  try to recreate the tables on a database the Java service migrated. `migrate.rs` keeps
  Flyway's `flyway_schema_history` with Flyway's CRC-32 checksums (a unit test pins them to the
  values Java wrote), the `SCHEMA` creation row, one transaction per migration, validation of
  changed and failed migrations, and ignores newer versions. Either service can take over the
  other's database.
- **Broker.** The Java service uses the Artemis core (JMS) client, which has no Rust
  implementation. Artemis's default acceptor on 61616 (made by `artemis create`, as in every
  stack) also speaks AMQP 1.0, so the Rust service attaches an AMQP receiver (`fe2o3-amqp`) to
  the same queue by its fully qualified name, with the same `SPRING_ARTEMIS_BROKER_URL`/`_USER`/
  `_PASSWORD`. Success settles `accepted`; failure settles `modified{delivery-failed}`, which
  Artemis treats like a rolled-back JMS session: redelivery after 1, 2, 4 and 8 s, then
  `DLQ.<queue>`. The relay's `traceparent` property parents the `process <type>` span. Not
  verified: the production broker's `broker.xml` (assumed to have the default acceptor).
- **Correlation ids** live in a Tokio task-local scope instead of a thread-local MDC, so a scope
  can never leak onto another task.

## Deliberate differences

| Difference | Why | Effect on the stack |
| --- | --- | --- |
| Distroless image without a shell; healthcheck is `/app/payment-service-rs health` (also the image's `HEALTHCHECK`) | The task asked for `gcr.io/distroless/cc-debian13:nonroot` | **The Compose healthchecks (`bash` + `/dev/tcp`) must change** to `["CMD", "/app/payment-service-rs", "health"]` when the stack pins this image |
| Command-line arguments are ignored | `command: ["-Xmx64m"]` in the server Compose file is a JVM flag | None |
| Prometheus: no `jvm_*`, `tomcat_*`, `executor_*`, `spring_data_*`, `jdbc_*`, `logback_*`, `disk_*`, `application_*` metrics | No JVM | JVM panels of the shared Spring dashboards stay empty for this job. Kept with Micrometer names: `http_server_requests_seconds`, `http_client_requests_seconds`, `hikaricp_connections{,_active,_idle,_max,_min}`, `payment_outbox_pending`, `payment_outbox_failed_total`, `process_start_time_seconds`, `process_uptime_seconds` |
| Logs: `log.logger` is the Rust module path (`payment_service_rs::payments`), thread names are Tokio's; Spring's start-up lines are gone | A Rust port | None known (no log pipeline parses them); the ECS shape, the messages that scripts grep and the correlation fields are the same |
| A blank card number answers `Card number is required` | Java reports `@NotBlank` and `@Pattern` in hash order, so it answers either message (both observed) | None |
| Health checks only the database (no `diskSpace` indicator) | Not meaningful for this service | None (details are hidden anyway) |
| The disk-free and ready-time metrics, `Vary` headers of Spring MVC are not sent | Framework internals | None |
| The migrator takes its own advisory lock, not Flyway's | Flyway's lock id is an implementation detail | Do not start a Java and a Rust instance against an empty schema at the same instant |
| Panics: a panicking request answers Spring's 500 body; a panicking background job (settlement, result retry, feed poll, broker listener, dispatcher worker) is logged at ERROR and restarted with a backoff of 1 s doubling to 60 s; every panic is logged through the console/ECS logger with its location | A Rust panic would otherwise drop the connection or end the task silently while health stays UP; Spring catches exceptions per request and per scheduled run | None in normal operation; an operator sees `panicked` ERROR lines instead of a silently stopped job |
| A feed event without an `id` is poison: logged at ERROR and skipped (cursor moves past it, nothing recorded in `processed_events`) | The Java poller fails on Spring Data's null id and retries the event forever, blocking the feed | A backend bug that drops event ids no longer stops refunds |
| A settlement run continues past a payment that fails on the database (logged at ERROR, left for the next run) | In the Java job the first such failure ends the run, so one broken row delays every later payment | Due payments behind a failing one settle on time |
| An access token without `exp` is refused with 401 `Invalid or expired token` | jjwt in the Java service accepts it, so a leaked token without `exp` would never expire; both backends (Java and Rust) always issue `exp` | None for real tokens; `scripts/parity-check.sh` lists "token without exp" as an allowed difference |
| A failed JWKS fetch does not start the refresh interval: the next request with an uncached `kid` fetches again | When the fetch fails, the Java locator still counts it as a refresh, so valid tokens are 401 for up to `JWT_JWKS_REFRESH_INTERVAL` after a backend blip | Fewer spurious 401s after a backend restart; fetches stay one at a time |
| Memory: about 4 MiB RSS against about 96 MiB for the native Java image | | The 160 MiB limit is generous |

## Verification

All run locally on 2026-11-29 with the toolchain from `rust-toolchain.toml` (1.100.1).

| Check | Result |
| --- | --- |
| `cargo fmt --all --check`, `cargo clippy --all-targets --locked -- -D warnings` | clean (`clippy::pedantic`) |
| `cargo test --locked` | 78 unit + 91 flow tests pass (flow tests: real PostgreSQL 16 container, in-process fake backend with the backend's result rules, mutable clock) |
| `scripts/container-smoke.sh payment-service-rs:local` (the Java native smoke test, ported) | passes, also with `SMOKE_TRACING=1` (spans exported over OTLP); the same script passes against the Java 1.4.1 image |
| `scripts/parity-check.sh`: Java 1.4.1 and Rust side by side (Compose project `payment-rs-check`, ports 17004/17005/17432), 115 comparisons of status, headers, bodies and database rows | **114 identical**; the one difference is the blank-card-number message above. Identical database: schema columns and indexes, Flyway history (checksums included), payments, outbox payloads (signed bytes), refunds, processed events, cursor and idempotency fingerprints |
| Disposable lightweight stack + broker overlay with the Rust payment image (Compose project `payment-rs-e2e`, gateway on 17081), full `awesome-localstack-e2e-tests` suite (4 workers) | **827 passed** in 4.6 min (payments, orders, reservations, fulfilment, refunds, journeys and the rest) |
| Broker on that stack | 130 card refunds consumed from the queue (feed cursor stayed at 0); a poison message was delivered 5 times and landed in `DLQ.awesome.commerce.events.payment-service`; with Artemis stopped health stayed UP, the consumer reconnected every 5 s and a refund published after the restart was booked under the relay's trace id; no `Session is closed` |

Parity found and fixed in the port: zero amounts read back as `0`, 405 `Allow` listing `HEAD`,
the security filter's `application/json;charset=UTF-8`, the empty 404 for hidden health
components, and the first value of a repeated query parameter.

## Not done

- No GitHub repository, push or image publish; the stack's pins and healthchecks are unchanged.
- CI (`.github/workflows/ci.yml`) has not run on GitHub yet; it runs the same checks as above
  except the parity check and the e2e suite.
