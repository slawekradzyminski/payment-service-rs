# payment-service-rs

A Rust port of [payment-service](https://github.com/slawekradzyminski/payment-service): simulated
card payments for the Awesome Testing stack (test cards, 3-D Secure, settlement, signed result
notifications, card refunds from the event feed or the Artemis broker). Same API, schema and
environment variables as the Java service; see [PORTING.md](PORTING.md) for the mapping, the
deliberate differences and how parity was verified.

```bash
cargo test --locked                                   # needs Docker for the PostgreSQL container
docker build -t payment-service-rs:local .
scripts/container-smoke.sh payment-service-rs:local   # the Java service's smoke contract
scripts/parity-check.sh                               # Java and Rust side by side
```

Port 4004 · OpenAPI `/v3/api-docs` · Health `/actuator/health` · Metrics `/actuator/prometheus` ·
container healthcheck `/app/payment-service-rs health` (alias `healthcheck`).
