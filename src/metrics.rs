//! `/actuator/prometheus`: the metrics the stack's dashboards and the outbox convention (ADR 3)
//! read, with Micrometer's names and labels. JVM, Tomcat and executor metrics have no Rust
//! counterpart and are left out.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a recorded maximum stays visible (Micrometer's default expiry).
const MAX_WINDOW: Duration = Duration::from_secs(120);

#[derive(Debug)]
struct Timer {
    count: u64,
    sum: f64,
    max: f64,
    max_at: Instant,
}

#[derive(Debug)]
pub struct Metrics {
    started: Instant,
    started_epoch: f64,
    server: Mutex<BTreeMap<Vec<(&'static str, String)>, Timer>>,
    client: Mutex<BTreeMap<Vec<(&'static str, String)>, Timer>>,
    outbox_failed: AtomicU64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

/// Snapshot of the connection pool for the `hikaricp_connections*` gauges.
#[derive(Debug, Clone, Copy)]
pub struct PoolSnapshot {
    pub size: u32,
    pub idle: u32,
    pub max: u32,
    pub min: u32,
}

impl Metrics {
    #[must_use]
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            started_epoch: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64()),
            server: Mutex::new(BTreeMap::new()),
            client: Mutex::new(BTreeMap::new()),
            outbox_failed: AtomicU64::new(0),
        }
    }

    /// One HTTP request served (`http.server.requests`).
    pub fn record_server(&self, method: &str, uri: &str, status: u16, elapsed: Duration) {
        let labels = vec![
            ("error", "none".to_owned()),
            ("exception", "none".to_owned()),
            ("method", method.to_owned()),
            ("outcome", outcome(status).to_owned()),
            ("status", status.to_string()),
            ("uri", uri.to_owned()),
        ];
        record(&self.server, labels, elapsed);
    }

    /// One backend call (`http.client.requests`, `client.name=backend`). `status` 0 is an I/O error.
    pub fn record_client(&self, method: &str, uri: &str, status: u16, elapsed: Duration) {
        let (status_label, outcome_label, exception) = if status == 0 {
            ("CLIENT_ERROR".to_owned(), "UNKNOWN", "IOException")
        } else {
            (status.to_string(), outcome(status), "none")
        };
        let labels = vec![
            ("client_name", "backend".to_owned()),
            ("error", exception.to_owned()),
            ("exception", exception.to_owned()),
            ("method", method.to_owned()),
            ("outcome", outcome_label.to_owned()),
            ("status", status_label),
            ("uri", uri.to_owned()),
        ];
        record(&self.client, labels, elapsed);
    }

    /// One more outbox row given up (`payment.outbox.failed`).
    pub fn outbox_given_up(&self) {
        self.outbox_failed.fetch_add(1, Ordering::Relaxed);
    }

    #[must_use]
    pub fn outbox_failed(&self) -> u64 {
        self.outbox_failed.load(Ordering::Relaxed)
    }

    /// The Prometheus text exposition.
    ///
    /// # Panics
    /// A metrics mutex was poisoned by a panicking thread.
    #[must_use]
    #[expect(clippy::cast_precision_loss, reason = "counts far below 2^52")]
    pub fn render(&self, outbox_pending: Option<i64>, pool: PoolSnapshot) -> String {
        let mut out = String::new();
        let gauge = |out: &mut String, name: &str, help: &str, labels: &str, value: f64| {
            let _ = writeln!(
                out,
                "# HELP {name} {help}\n# TYPE {name} gauge\n{name}{labels} {}",
                number(value)
            );
        };
        let pool_label = "{pool=\"HikariPool-1\"}";
        gauge(
            &mut out,
            "hikaricp_connections",
            "Total connections",
            pool_label,
            f64::from(pool.size),
        );
        gauge(
            &mut out,
            "hikaricp_connections_active",
            "Active connections",
            pool_label,
            f64::from(pool.size.saturating_sub(pool.idle)),
        );
        gauge(
            &mut out,
            "hikaricp_connections_idle",
            "Idle connections",
            pool_label,
            f64::from(pool.idle),
        );
        gauge(
            &mut out,
            "hikaricp_connections_max",
            "Max connections",
            pool_label,
            f64::from(pool.max),
        );
        gauge(
            &mut out,
            "hikaricp_connections_min",
            "Min connections",
            pool_label,
            f64::from(pool.min),
        );
        timers(
            &mut out,
            "http_client_requests_seconds",
            &self.client.lock().expect("metrics mutex"),
        );
        timers(
            &mut out,
            "http_server_requests_seconds",
            &self.server.lock().expect("metrics mutex"),
        );
        let _ = writeln!(
            out,
            "# HELP payment_outbox_failed_total Payment results given up on (final rejection or attempts exhausted)\n# TYPE payment_outbox_failed_total counter\npayment_outbox_failed_total {}",
            number(self.outbox_failed() as f64)
        );
        if let Some(pending) = outbox_pending {
            gauge(
                &mut out,
                "payment_outbox_pending",
                "Payment results not yet delivered to the backend and not given up",
                "",
                pending as f64,
            );
        }
        gauge(
            &mut out,
            "process_start_time_seconds",
            "Start time of the process since unix epoch.",
            "",
            self.started_epoch,
        );
        gauge(
            &mut out,
            "process_uptime_seconds",
            "The uptime of the process",
            "",
            self.started.elapsed().as_secs_f64(),
        );
        out
    }
}

fn record(
    timers: &Mutex<BTreeMap<Vec<(&'static str, String)>, Timer>>,
    labels: Vec<(&'static str, String)>,
    elapsed: Duration,
) {
    let seconds = elapsed.as_secs_f64();
    let now = Instant::now();
    let mut timers = timers.lock().expect("metrics mutex");
    let timer = timers.entry(labels).or_insert(Timer {
        count: 0,
        sum: 0.0,
        max: 0.0,
        max_at: now,
    });
    timer.count += 1;
    timer.sum += seconds;
    if seconds >= timer.max || now.duration_since(timer.max_at) > MAX_WINDOW {
        timer.max = seconds;
        timer.max_at = now;
    }
}

fn timers(out: &mut String, name: &str, timers: &BTreeMap<Vec<(&'static str, String)>, Timer>) {
    if timers.is_empty() {
        return;
    }
    let _ = writeln!(out, "# HELP {name}  \n# TYPE {name} summary");
    for (labels, timer) in timers {
        let labels = render_labels(labels);
        let _ = writeln!(out, "{name}_count{labels} {}", timer.count);
        let _ = writeln!(out, "{name}_sum{labels} {}", number(timer.sum));
    }
    let _ = writeln!(out, "# HELP {name}_max  \n# TYPE {name}_max gauge");
    let now = Instant::now();
    for (labels, timer) in timers {
        let max = if now.duration_since(timer.max_at) > MAX_WINDOW {
            0.0
        } else {
            timer.max
        };
        let _ = writeln!(out, "{name}_max{} {}", render_labels(labels), number(max));
    }
}

fn render_labels(labels: &[(&'static str, String)]) -> String {
    let inner: Vec<String> = labels
        .iter()
        .map(|(key, value)| {
            format!(
                "{key}=\"{}\"",
                value.replace('\\', "\\\\").replace('"', "\\\"")
            )
        })
        .collect();
    format!("{{{}}}", inner.join(","))
}

/// Micrometer writes every gauge as a double (`2.0`).
fn number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e15 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

/// Micrometer's outcome tag.
#[must_use]
pub fn outcome(status: u16) -> &'static str {
    match status {
        100..=199 => "INFORMATIONAL",
        200..=299 => "SUCCESS",
        300..=399 => "REDIRECTION",
        400..=499 => "CLIENT_ERROR",
        500..=599 => "SERVER_ERROR",
        _ => "UNKNOWN",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_outbox_metrics_use_micrometers_names() {
        let metrics = Metrics::new();
        metrics.outbox_given_up();
        let pool = PoolSnapshot {
            size: 2,
            idle: 2,
            max: 3,
            min: 1,
        };
        let text = metrics.render(Some(4), pool);
        assert!(
            text.contains("\npayment_outbox_failed_total 1.0\n"),
            "{text}"
        );
        assert!(text.contains("\npayment_outbox_pending 4.0\n"), "{text}");
        assert!(text.contains("hikaricp_connections_max{pool=\"HikariPool-1\"} 3.0"));
    }

    #[test]
    fn requests_are_counted_per_route_and_status() {
        let metrics = Metrics::new();
        metrics.record_server("POST", "/api/v1/payments", 201, Duration::from_millis(5));
        metrics.record_server("POST", "/api/v1/payments", 201, Duration::from_millis(7));
        let pool = PoolSnapshot {
            size: 1,
            idle: 1,
            max: 3,
            min: 1,
        };
        let text = metrics.render(None, pool);
        assert!(text.contains(
            "http_server_requests_seconds_count{error=\"none\",exception=\"none\",method=\"POST\",outcome=\"SUCCESS\",status=\"201\",uri=\"/api/v1/payments\"} 2"
        ), "{text}");
        assert!(!text.contains("payment_outbox_pending"));
    }
}
