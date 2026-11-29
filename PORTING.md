# Porting payment-service (Java 1.4.1) to Rust

Status: work in progress (session stopped at a usage limit, 2026-11-29).

Source: `payment-service` `origin/master` = tag `v1.4.1` (commit bc9b841), the image the stack runs.

## Done
- Every endpoint, status code, error body (ErrorDto, field maps, Spring Boot error body for
  404/405/415), Jackson coercions, security headers, X-Request-Id/traceparent handling.
- Same Flyway migrations, byte for byte, with a Flyway-compatible migrator that writes
  `flyway_schema_history` with Flyway's checksums (verified equal to the Java service's), so the
  Java and Rust services can replace each other on one database.
- Money as `rust_decimal`, HALF_UP to cents; amounts serialized with scale (`42.50`).
- Outbox + dispatcher (backoff, voids, metrics), settlement, 3-D Secure expiry, event feed
  poller, card refunds, OpenTelemetry tracing (off by default), ECS logs.
- Broker transport over **AMQP 1.0** to Artemis's default 61616 acceptor (it accepts
  CORE,AMQP,STOMP,...). Spike verified: `modified{delivery-failed}` gives the same 1/2/4/8 s
  redelivery and DLQ as the Java JMS rollback. No stack change needed.
- `scripts/container-smoke.sh` (the Java native-smoke contract, ported) passes against the Rust
  image, with and without tracing (Rust: ~4 MiB RSS vs ~96 MiB Java).
- 78 unit tests + 91 flow tests (real PostgreSQL container, in-process fake backend).

## Deliberate differences (so far)
- Distroless image has no bash: the Compose `bash /dev/tcp` healthcheck must become
  `["CMD", "/app/payment-service-rs", "health"]` when the stack pins this image.
- Arguments (`-Xmx64m`) are ignored.
- Prometheus: no JVM/Tomcat/executor metrics; HTTP server/client timers, hikaricp_* gauges,
  outbox and process metrics kept with Micrometer names.
- Log `logger` names are Rust module paths; JSON key set as Spring's ECS.
- OpenAPI document is the Java one, captured and served with the request's server URL.

## Not done yet
- `scripts/parity-check.sh` side-by-side diff (parity/compose.yml and stub exist).
- Broker end-to-end against a real Artemis in a disposable stack; e2e suites
  (payments, checkout, fulfilment) against a disposable stack with the Rust image.
