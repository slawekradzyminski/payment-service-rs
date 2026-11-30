# payment-service-rs contributor guide

A Rust port of `payment-service` (Java 25 / Spring Boot). The HTTP contract, the database
schema, the backend calls and the broker queue are the Java service's; `PORTING.md` maps every
part to its Rust module and lists the deliberate differences.

## Communication language

Use English for everything in this repository: responses, plans, docs, code comments, test
names and commit messages, unless the user asks otherwise for a specific artifact.

## Verification

Run all three checks after every code change, before reporting work as done and before every
commit. CI runs the same commands and fails on any of them.

```bash
cargo fmt --all
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

- Run them with the toolchain pinned in `rust-toolchain.toml`, which CI and the Dockerfile also
  use. Only rustup honours that file: Homebrew's `rust` formula ignores it, and an older clippy
  misses lints that fail CI. Check with `cargo clippy --version`
  (`PATH=/opt/homebrew/opt/rustup/bin:$PATH` on a Mac with both installed).
- `cargo test` starts a disposable PostgreSQL container (the production `postgres:16.14-bookworm`
  image) for the integration tests (`tests/flows/support/mod.rs`). Set `TEST_DATABASE_URL` to use
  an existing database instead. Without Docker the flow tests are skipped with a `SKIPPED:` line
  on stderr, or fail when `CI` is set.
- Silence a lint only on the item that needs it, with `#[expect(..., reason = "...")]`; keep
  `#[allow]` (with a comment) only where the lint does not fire on every build.
- When the Dockerfile, runtime configuration or anything on the wire changes, also build the
  image and run the container contract, as CI does:
  `docker build -t payment-service-rs:local . && scripts/container-smoke.sh payment-service-rs:local`
  (and `SMOKE_TRACING=1` for the tracing variant).
- `scripts/parity-check.sh` runs the Java and the Rust image side by side (Compose project
  `payment-rs-check`, ports 17004/17005/17432) and diffs their answers; run it after changing
  any response.

## Contract

- Match the Java service's observable behaviour: routes, status codes, JSON field names and
  formats (amounts with two decimals, `LocalDateTime` timestamps), headers, the signed result
  notification (body byte for byte), the backend calls and the Flyway history. Record any
  intentional difference in `PORTING.md` and pin it in a test.
- Money is `rust_decimal::Decimal`, rounded half-up to cents; never `f64`.
- Migrations in `migrations/` are the Java service's files, unchanged. Add a new one only
  together with the Java service, and keep the checksum test in `src/migrate.rs` passing.
- Card data: only brand and last four digits are stored. Never log, persist or echo a card
  number or CVC.
- Never touch a running `awesome-light` stack; use your own Compose project names and ports.
