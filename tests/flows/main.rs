//! Flow tests: the service end to end over HTTP, against a real PostgreSQL and the in-memory
//! fake backend. They port the intent of the Java service's `*FlowTest`s.

#![expect(
    clippy::cast_possible_wrap,
    clippy::type_complexity,
    clippy::bool_assert_comparison,
    clippy::zombie_processes,
    clippy::doc_markdown,
    dead_code,
    reason = "test code: small casts of counters, tuple rows read straight from SQL, a watcher \
              process that outlives the test binary on purpose, and shared support helpers \
              that not every flow uses"
)]

mod support;

mod concurrency;
mod correlation;
mod create_payment;
mod event_feed;
mod http_contract;
mod idempotency;
mod migrations;
mod queries;
mod reservation;
mod result_outbox;
mod security;
mod settlement;
mod three_ds;
