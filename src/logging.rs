//! Console logging in the two formats of the Java service: plain lines with
//! `[traceId,requestId]` (Spring Boot's `logging.pattern.correlation`), or with
//! `LOGGING_STRUCTURED_FORMAT_CONSOLE=ecs` one Elastic Common Schema JSON object per line with
//! `requestId`, `traceId` and `spanId` as fields. The ids come from [`crate::correlation`].

use std::fmt::Write as _;
use std::io::Write as _;

use serde_json::{Map, Value, json};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use tracing_subscriber::{EnvFilter, Registry};

use crate::correlation;

const DEFAULT_FILTER: &str =
    "info,sqlx=warn,fe2o3_amqp=warn,hyper=warn,reqwest=warn,h2=warn,opentelemetry=warn";

/// Installs the global subscriber. `RUST_LOG` overrides the default levels.
pub fn init(ecs: bool) {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));
    let layer = ConsoleLayer { ecs };
    // A second init (tests) keeps the first subscriber.
    let _ = Registry::default().with(filter).with(layer).try_init();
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

pub struct ConsoleLayer {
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

impl<S: Subscriber> Layer<S> for ConsoleLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let metadata = event.metadata();
        let line = if self.ecs {
            ecs_line(*metadata.level(), metadata.target(), &fields)
        } else {
            plain_line(*metadata.level(), metadata.target(), &fields)
        };
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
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
}
