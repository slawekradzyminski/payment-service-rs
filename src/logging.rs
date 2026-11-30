//! Console logging in the two formats of the Java service: plain lines with
//! `[traceId,requestId]` (Spring Boot's `logging.pattern.correlation`), or with
//! `LOGGING_STRUCTURED_FORMAT_CONSOLE=ecs` one Elastic Common Schema JSON object per line with
//! `requestId`, `traceId` and `spanId` as fields. The ids come from [`crate::correlation`].

use std::fmt::Write as _;

use serde_json::{Map, Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::layer::Layer;
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{EnvFilter, Registry};

use crate::correlation;

const DEFAULT_FILTER: &str =
    "info,sqlx=warn,fe2o3_amqp=warn,hyper=warn,reqwest=warn,h2=warn,opentelemetry=warn";

/// Installs the global subscriber. `RUST_LOG` overrides the default levels.
pub fn init(ecs: bool) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));
    // A second init (tests) keeps the first subscriber.
    let _ = Registry::default()
        .with(filter)
        .with(console_layer(ecs, std::io::stdout))
        .try_init();
}

/// The layer that writes one console line (plain or ECS) per event to `writer`.
fn console_layer<S, W>(ecs: bool, writer: W) -> impl Layer<S>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    W: for<'a> MakeWriter<'a> + 'static,
{
    tracing_subscriber::fmt::layer()
        .event_format(ConsoleFormat { ecs })
        .with_writer(writer)
        // A failed write to stdout is dropped silently rather than reported on stderr.
        .log_internal_errors(false)
}

/// Logs every panic through `tracing` (so it reaches the ECS log with the correlation ids of the
/// task that panicked) instead of the default plain line on stderr. The payload is the panic
/// message; the code never formats card data into one.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let message = crate::supervise::panic_message(info.payload());
        let location = info.location().map_or_else(
            || "unknown location".to_owned(),
            |at| format!("{}:{}", at.file(), at.line()),
        );
        let thread = std::thread::current();
        tracing::error!(
            error = %message,
            "Panic in thread '{}' at {location}",
            thread.name().unwrap_or("unnamed")
        );
    }));
}

struct ConsoleFormat {
    ecs: bool,
}

#[derive(Default)]
struct Fields {
    message: String,
    error: Option<String>,
    extra: Vec<(String, String)>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message.push_str(value),
            "error" => self.error = Some(value.to_owned()),
            name => self.extra.push((name.to_owned(), value.to_owned())),
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => {
                let _ = write!(self.message, "{value:?}");
            }
            "error" => self.error = Some(format!("{value:?}")),
            name => self.extra.push((name.to_owned(), format!("{value:?}"))),
        }
    }
}

impl<S, N> FormatEvent<S, N> for ConsoleFormat
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(
        &self,
        _ctx: &FmtContext<'_, S, N>,
        mut writer: Writer<'_>,
        event: &Event<'_>,
    ) -> std::fmt::Result {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let metadata = event.metadata();
        let line = if self.ecs {
            ecs_line(*metadata.level(), metadata.target(), &fields)
        } else {
            plain_line(*metadata.level(), metadata.target(), &fields)
        };
        writeln!(writer, "{line}")
    }
}

fn message_of(fields: &Fields) -> String {
    let mut message = fields.message.clone();
    for (name, value) in &fields.extra {
        let _ = write!(message, " {name}={value}");
    }
    message
}

fn thread_name() -> String {
    std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_owned()
}

fn ecs_line(level: Level, target: &str, fields: &Fields) -> String {
    let ids = correlation::current();
    let mut object = Map::new();
    object.insert(
        "@timestamp".into(),
        Value::String(
            chrono::Utc::now()
                .format("%Y-%m-%dT%H:%M:%S%.9fZ")
                .to_string(),
        ),
    );
    object.insert(
        "log".into(),
        json!({"level": level.as_str(), "logger": target}),
    );
    object.insert(
        "process".into(),
        json!({"pid": std::process::id(), "thread": {"name": thread_name()}}),
    );
    object.insert(
        "service".into(),
        json!({"name": "payment-service", "node": {}}),
    );
    object.insert("message".into(), Value::String(message_of(fields)));
    for (key, value) in [
        ("traceId", ids.trace_id),
        ("spanId", ids.span_id),
        ("requestId", ids.request_id),
    ] {
        if let Some(value) = value {
            object.insert(key.into(), Value::String(value));
        }
    }
    if let Some(error) = &fields.error {
        object.insert("error".into(), json!({"message": error}));
    }
    object.insert("ecs".into(), json!({"version": "8.11"}));
    Value::Object(object).to_string()
}

fn plain_line(level: Level, target: &str, fields: &Fields) -> String {
    let ids = correlation::current();
    let mut line = format!(
        "{} {:>5} {} --- [payment-service] [{:>15}] [{},{}] {} : {}",
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ"),
        level.as_str(),
        std::process::id(),
        thread_name(),
        ids.trace_id.unwrap_or_default(),
        ids.request_id.unwrap_or_default(),
        target,
        message_of(fields),
    );
    if let Some(error) = &fields.error {
        let _ = write!(line, ": {error}");
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::correlation::Correlation;

    fn fields(message: &str) -> Fields {
        Fields {
            message: message.to_owned(),
            ..Fields::default()
        }
    }

    #[test]
    fn ecs_lines_carry_the_correlation_ids_as_fields() {
        let ids = Correlation {
            request_id: Some("req-1".into()),
            trace_id: Some("4bf92f3577b34da6a3ce929d0e0e4736".into()),
            span_id: Some("00f067aa0ba902b7".into()),
            sampled: None,
        };
        let line = correlation::sync_scope(ids, || {
            ecs_line(Level::INFO, "payment_service_rs::payments", &fields("Paid"))
        });
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["message"], "Paid");
        assert_eq!(parsed["requestId"], "req-1");
        assert_eq!(parsed["traceId"], "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(parsed["spanId"], "00f067aa0ba902b7");
        assert_eq!(parsed["log"]["level"], "INFO");
        assert_eq!(parsed["service"]["name"], "payment-service");
        assert_eq!(parsed["ecs"]["version"], "8.11");
    }

    #[test]
    fn ecs_lines_outside_a_scope_have_no_ids() {
        let parsed: Value =
            serde_json::from_str(&ecs_line(Level::WARN, "x", &fields("m"))).unwrap();
        assert!(parsed.get("requestId").is_none() && parsed.get("traceId").is_none());
    }

    #[test]
    fn plain_lines_show_trace_and_request_id() {
        let ids = Correlation::open(Some("req-2".into()), Some("ab".repeat(16)));
        let line = correlation::sync_scope(ids, || plain_line(Level::INFO, "t", &fields("hello")));
        assert!(
            line.contains(&format!("[{},req-2] t : hello", "ab".repeat(16))),
            "{line}"
        );
    }

    /// Byte-for-byte output of the installed layer, captured through a writer. Only the
    /// timestamp varies between runs; it is checked for its format and replaced by `<ts>`.
    mod golden {
        use super::super::*;
        use crate::correlation::Correlation;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Captured(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for Captured {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        /// Runs `emit` on a thread named `thread` with `ids` as the correlation scope and the
        /// console layer as the only subscriber; returns everything it wrote.
        fn capture(ecs: bool, thread: &str, ids: Option<Correlation>, emit: fn()) -> String {
            let captured = Captured::default();
            let writer = captured.clone();
            std::thread::Builder::new()
                .name(thread.to_owned())
                .spawn(move || {
                    let subscriber = Registry::default()
                        .with(EnvFilter::new("trace"))
                        .with(console_layer(ecs, move || writer.clone()));
                    tracing::subscriber::with_default(subscriber, || match ids {
                        Some(ids) => correlation::sync_scope(ids, emit),
                        None => emit(),
                    });
                })
                .unwrap()
                .join()
                .unwrap();
            let bytes = captured.0.lock().unwrap().clone();
            String::from_utf8(bytes).unwrap()
        }

        fn ids() -> Correlation {
            Correlation {
                request_id: Some("req-1".into()),
                trace_id: Some("4bf92f3577b34da6a3ce929d0e0e4736".into()),
                span_id: Some("00f067aa0ba902b7".into()),
                sampled: None,
            }
        }

        fn emit_all() {
            tracing::info!(target: "payment_service_rs::payments", "Payment captured");
            tracing::warn!(target: "payment_service_rs::outbox", order_id = 7, status = "FAILED", "Retry {} of {}", 2, 10);
            let error = std::io::Error::other("connection refused");
            tracing::error!(target: "payment_service_rs::backend", error = %error, "Backend call failed");
            tracing::debug!(target: "x", "quote \" backslash \\ newline\n tab\t unicode \u{e9}");
            tracing::trace!(target: "x", flag = true, ratio = 0.5, "levels");
        }

        /// Replaces the plain line's leading timestamp (`2026-11-30T19:00:00.123Z`).
        fn plain_masked(output: &str) -> String {
            let mut masked = String::new();
            for line in output.split_inclusive('\n') {
                // The continuation of a message with a line break has no timestamp.
                if line.starts_with(' ') || line.starts_with('\n') {
                    masked.push_str(line);
                    continue;
                }
                let (stamp, rest) = line.split_at(24);
                assert!(
                    chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S%.3fZ").is_ok(),
                    "{stamp}"
                );
                masked.push_str("<ts>");
                masked.push_str(rest);
            }
            masked
        }

        /// Replaces the ECS `@timestamp` value (`2026-11-30T19:00:00.123456789Z`).
        fn ecs_masked(output: &str) -> String {
            const PREFIX: &str = r#"{"@timestamp":""#;
            let mut masked = String::new();
            for line in output.split_inclusive('\n') {
                assert!(line.starts_with(PREFIX), "{line}");
                let (stamp, rest) = line[PREFIX.len()..].split_at(30);
                assert!(
                    chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S%.9fZ").is_ok(),
                    "{stamp}"
                );
                masked.push_str(PREFIX);
                masked.push_str("<ts>");
                masked.push_str(rest);
            }
            masked
        }

        #[test]
        fn plain_lines() {
            let pid = std::process::id();
            let output = plain_masked(&capture(false, "golden", Some(ids()), emit_all));
            let expected = format!(
                "<ts>  INFO {pid} --- [payment-service] [         golden] [4bf92f3577b34da6a3ce929d0e0e4736,req-1] payment_service_rs::payments : Payment captured\n\
                 <ts>  WARN {pid} --- [payment-service] [         golden] [4bf92f3577b34da6a3ce929d0e0e4736,req-1] payment_service_rs::outbox : Retry 2 of 10 order_id=7 status=FAILED\n\
                 <ts> ERROR {pid} --- [payment-service] [         golden] [4bf92f3577b34da6a3ce929d0e0e4736,req-1] payment_service_rs::backend : Backend call failed: connection refused\n\
                 <ts> DEBUG {pid} --- [payment-service] [         golden] [4bf92f3577b34da6a3ce929d0e0e4736,req-1] x : quote \" backslash \\ newline\n tab\t unicode \u{e9}\n\
                 <ts> TRACE {pid} --- [payment-service] [         golden] [4bf92f3577b34da6a3ce929d0e0e4736,req-1] x : levels flag=true ratio=0.5\n"
            );
            assert_eq!(output, expected);
        }

        #[test]
        fn plain_lines_without_ids_on_a_long_thread_name() {
            let pid = std::process::id();
            let output = plain_masked(&capture(false, "tokio-runtime-worker", None, || {
                tracing::info!(target: "payment_service_rs", "Starting");
            }));
            assert_eq!(
                output,
                format!(
                    "<ts>  INFO {pid} --- [payment-service] [tokio-runtime-worker] [,] payment_service_rs : Starting\n"
                )
            );
        }

        #[test]
        fn ecs_lines() {
            let pid = std::process::id();
            let output = ecs_masked(&capture(true, "golden", Some(ids()), emit_all));
            let head = |level: &str, logger: &str| {
                format!(
                    r#"{{"@timestamp":"<ts>","log":{{"level":"{level}","logger":"{logger}"}},"process":{{"pid":{pid},"thread":{{"name":"golden"}}}},"service":{{"name":"payment-service","node":{{}}}},"#
                )
            };
            let ids = r#""traceId":"4bf92f3577b34da6a3ce929d0e0e4736","spanId":"00f067aa0ba902b7","requestId":"req-1""#;
            let expected = [
                format!(r#"{}"message":"Payment captured",{ids},"ecs":{{"version":"8.11"}}}}"#, head("INFO", "payment_service_rs::payments")),
                format!(r#"{}"message":"Retry 2 of 10 order_id=7 status=FAILED",{ids},"ecs":{{"version":"8.11"}}}}"#, head("WARN", "payment_service_rs::outbox")),
                format!(r#"{}"message":"Backend call failed",{ids},"error":{{"message":"connection refused"}},"ecs":{{"version":"8.11"}}}}"#, head("ERROR", "payment_service_rs::backend")),
                format!(r#"{}"message":"quote \" backslash \\ newline\n tab\t unicode é",{ids},"ecs":{{"version":"8.11"}}}}"#, head("DEBUG", "x")),
                format!(r#"{}"message":"levels flag=true ratio=0.5",{ids},"ecs":{{"version":"8.11"}}}}"#, head("TRACE", "x")),
            ]
            .map(|line| line + "\n")
            .concat();
            assert_eq!(output, expected);
        }

        #[test]
        fn ecs_lines_without_ids() {
            let pid = std::process::id();
            let output = ecs_masked(&capture(true, "tokio-runtime-worker", None, || {
                tracing::info!(target: "payment_service_rs", "Starting");
            }));
            assert_eq!(
                output,
                format!(
                    r#"{{"@timestamp":"<ts>","log":{{"level":"INFO","logger":"payment_service_rs"}},"process":{{"pid":{pid},"thread":{{"name":"tokio-runtime-worker"}}}},"service":{{"name":"payment-service","node":{{}}}},"message":"Starting","ecs":{{"version":"8.11"}}}}"#
                ) + "\n"
            );
        }
    }
}
