//! Tracing (lab contract section 4), off unless `TRACING_ENABLED=true`. With it off nothing but
//! the correlation ids changes hands (the Java service's `Spans` with tracing off). With it on,
//! spans go over OTLP HTTP to `TRACING_OTLP_ENDPOINT` with service name `payment-service`, and
//! the correlation ids are the current span's, so logs, stored `traceparent`s and the
//! `traceparent` sent to the backend all name the span.
//!
//! | Span | Kind | Parent |
//! | --- | --- | --- |
//! | `http <method> <route>` | SERVER | the incoming `traceparent` |
//! | `http <method>` to the backend | CLIENT | the current span; never a root |
//! | `process <type>` | CONSUMER | the event's `traceId`/`spanId` |
//! | `dispatch payment-result` | PRODUCER | the outbox row's stored `traceparent` |
//! | `settle payment` | INTERNAL | none: a new trace linked to the creating request |

use opentelemetry::trace::{
    Link, Span as _, SpanContext, SpanId, SpanKind, Status, TraceContextExt, TraceFlags, TraceId,
    TraceState, Tracer as _,
};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::trace::{
    Sampler, SamplingDecision, SamplingResult, SdkTracer, SdkTracerProvider, ShouldSample,
};

use crate::correlation::{self, Correlation};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Internal,
    Server,
    Client,
    Producer,
    Consumer,
}

impl From<Kind> for SpanKind {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Internal => Self::Internal,
            Kind::Server => Self::Server,
            Kind::Client => Self::Client,
            Kind::Producer => Self::Producer,
            Kind::Consumer => Self::Consumer,
        }
    }
}

/// The runtime switch of tracing: off, nothing is sampled; on, parent-based with the configured
/// probability for new traces, except that an outgoing call outside any traced work (the feed
/// poll, a JWKS fetch) never starts a trace of its own.
#[derive(Debug, Clone)]
pub struct SwitchableSampler {
    enabled: bool,
    delegate: Sampler,
}

impl SwitchableSampler {
    #[must_use]
    pub fn new(enabled: bool, probability: f64) -> Self {
        Self {
            enabled,
            delegate: Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(probability))),
        }
    }
}

impl ShouldSample for SwitchableSampler {
    fn should_sample(
        &self,
        parent_context: Option<&Context>,
        trace_id: TraceId,
        name: &str,
        span_kind: &SpanKind,
        attributes: &[KeyValue],
        links: &[Link],
    ) -> SamplingResult {
        let parent_valid = parent_context.is_some_and(|cx| cx.span().span_context().is_valid());
        if !self.enabled || (*span_kind == SpanKind::Client && !parent_valid) {
            return SamplingResult {
                decision: SamplingDecision::Drop,
                attributes: Vec::new(),
                trace_state: TraceState::default(),
            };
        }
        self.delegate
            .should_sample(parent_context, trace_id, name, span_kind, attributes, links)
    }
}

/// Starts spans (with tracing on) and the correlation ids that go with them.
#[derive(Clone)]
pub struct Telemetry {
    tracer: Option<SdkTracer>,
}

impl std::fmt::Debug for Telemetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Telemetry")
            .field("enabled", &self.enabled())
            .finish()
    }
}

/// Keeps the exporter alive; [`TelemetryProvider::shutdown`] flushes it.
pub struct TelemetryProvider(Option<SdkTracerProvider>);

impl TelemetryProvider {
    /// Nothing to flush (tracing off).
    #[must_use]
    pub fn none() -> Self {
        Self(None)
    }

    pub fn shutdown(self) {
        if let Some(provider) = self.0
            && let Err(error) = provider.shutdown()
        {
            tracing::warn!(error = %error, "Span exporter did not shut down cleanly");
        }
    }
}

impl Telemetry {
    /// Tracing off: only correlation scopes.
    #[must_use]
    pub fn disabled() -> Self {
        Self { tracer: None }
    }

    /// Tracing with an OTLP HTTP exporter. Must run outside the Tokio runtime: the exporter
    /// sends from its own thread with a blocking HTTP client.
    ///
    /// # Errors
    /// The exporter cannot be built (an invalid endpoint).
    pub fn otlp(endpoint: &str, probability: f64) -> Result<(Self, TelemetryProvider), String> {
        use opentelemetry_otlp::{Protocol, WithExportConfig};
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_protocol(Protocol::HttpBinary)
            .with_endpoint(endpoint)
            .build()
            .map_err(|error| error.to_string())?;
        let provider = SdkTracerProvider::builder()
            .with_sampler(SwitchableSampler::new(true, probability))
            .with_batch_exporter(exporter)
            .with_resource(
                opentelemetry_sdk::Resource::builder()
                    .with_service_name("payment-service")
                    .build(),
            )
            .build();
        Ok(Self::with_provider(provider))
    }

    /// Tracing into the given provider (tests use an in-memory exporter).
    #[must_use]
    pub fn with_provider(provider: SdkTracerProvider) -> (Self, TelemetryProvider) {
        use opentelemetry::trace::TracerProvider as _;
        let tracer = provider.tracer("payment-service");
        (
            Self {
                tracer: Some(tracer),
            },
            TelemetryProvider(Some(provider)),
        )
    }

    #[must_use]
    pub fn enabled(&self) -> bool {
        self.tracer.is_some()
    }

    /// A span of `kind` whose parent is `trace_id`/`parent_span_id` (a remote parent such as a
    /// feed event's ids or a stored `traceparent`). A trace id without a span id keeps the trace
    /// under a made-up parent; without a trace id the span starts a new trace. Tracing off: only
    /// `Correlation::open(request_id, trace_id)`. Callers filter invalid ids out first.
    #[must_use]
    pub fn child(
        &self,
        name: &str,
        kind: Kind,
        request_id: Option<String>,
        trace_id: Option<String>,
        parent_span_id: Option<String>,
    ) -> (Correlation, SpanGuard) {
        let Some(tracer) = &self.tracer else {
            return (Correlation::open(request_id, trace_id), SpanGuard::none());
        };
        let cx = match trace_id {
            Some(trace) => {
                let parent = parent_span_id.unwrap_or_else(correlation::new_span_id);
                remote_context(&trace, &parent, true)
            }
            None => Context::new(),
        };
        let span = tracer
            .span_builder(name.to_owned())
            .with_kind(kind.into())
            .start_with_context(tracer, &cx);
        started(request_id, span)
    }

    /// An internal span that starts a new trace, linked to the span of `origin_traceparent`
    /// (when valid). Tracing off: the ids keep the origin's trace id.
    #[must_use]
    pub fn root(
        &self,
        name: &str,
        request_id: Option<String>,
        origin_traceparent: Option<&str>,
    ) -> (Correlation, SpanGuard) {
        let origin = correlation::parse_traceparent(origin_traceparent);
        let Some(tracer) = &self.tracer else {
            return (
                Correlation::open(request_id, origin.map(|o| o.trace_id)),
                SpanGuard::none(),
            );
        };
        let mut builder = tracer
            .span_builder(name.to_owned())
            .with_kind(SpanKind::Internal);
        if let Some(origin) = origin
            && let Some(link) = span_context(&origin.trace_id, &origin.parent_id, true, true)
        {
            builder = builder.with_links(vec![Link::with_context(link)]);
        }
        let span = builder.start_with_context(tracer, &Context::new());
        started(request_id, span)
    }

    /// The SERVER span of a request whose `traceparent` header is `incoming`, or `None` with
    /// tracing off.
    #[must_use]
    pub fn server(&self, name: &str, incoming: Option<&str>) -> Option<(Correlation, SpanGuard)> {
        let tracer = self.tracer.as_ref()?;
        let cx = correlation::parse_traceparent(incoming).map_or_else(Context::new, |parent| {
            remote_context(
                &parent.trace_id,
                &parent.parent_id,
                parent.flags.ends_with('1'),
            )
        });
        let span = tracer
            .span_builder(name.to_owned())
            .with_kind(SpanKind::Server)
            .start_with_context(tracer, &cx);
        Some(started(None, span))
    }

    /// A CLIENT span for a backend call made under `parent`, and the `traceparent` to send.
    /// `None` with tracing off.
    #[must_use]
    pub fn client(&self, name: &str, parent: &Correlation) -> Option<(SpanGuard, String)> {
        let tracer = self.tracer.as_ref()?;
        let cx = match (&parent.trace_id, &parent.span_id, parent.sampled) {
            (Some(trace), Some(span), Some(sampled)) => span_context(trace, span, sampled, false)
                .map_or_else(Context::new, |sc| {
                    Context::new().with_remote_span_context(sc)
                }),
            _ => Context::new(),
        };
        let span = tracer
            .span_builder(name.to_owned())
            .with_kind(SpanKind::Client)
            .start_with_context(tracer, &cx);
        let sc = span.span_context().clone();
        let flags = if sc.is_sampled() { "01" } else { "00" };
        let header = format!("00-{}-{}-{flags}", sc.trace_id(), sc.span_id());
        Some((SpanGuard { span: Some(span) }, header))
    }
}

fn span_context(trace: &str, span: &str, sampled: bool, remote: bool) -> Option<SpanContext> {
    let trace_id = TraceId::from_hex(trace).ok()?;
    let span_id = SpanId::from_hex(span).ok()?;
    let flags = if sampled {
        TraceFlags::SAMPLED
    } else {
        TraceFlags::default()
    };
    Some(SpanContext::new(
        trace_id,
        span_id,
        flags,
        remote,
        TraceState::default(),
    ))
}

fn remote_context(trace: &str, parent: &str, sampled: bool) -> Context {
    span_context(trace, parent, sampled, true).map_or_else(Context::new, |sc| {
        Context::new().with_remote_span_context(sc)
    })
}

fn started(
    request_id: Option<String>,
    span: opentelemetry_sdk::trace::Span,
) -> (Correlation, SpanGuard) {
    let sc = span.span_context();
    let ids = Correlation {
        request_id,
        trace_id: Some(sc.trace_id().to_string()),
        span_id: Some(sc.span_id().to_string()),
        sampled: Some(sc.is_sampled()),
    };
    (ids, SpanGuard { span: Some(span) })
}

/// Ends the span (if any) when dropped; tags and errors are ignored without a span.
pub struct SpanGuard {
    span: Option<opentelemetry_sdk::trace::Span>,
}

impl SpanGuard {
    #[must_use]
    pub fn none() -> Self {
        Self { span: None }
    }

    /// Adds a span attribute.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "call sites pass ids and numbers, as Java's tag(key, Object)"
    )]
    pub fn tag(&mut self, key: &'static str, value: impl ToString) -> &mut Self {
        if let Some(span) = &mut self.span {
            span.set_attribute(KeyValue::new(key, value.to_string()));
        }
        self
    }

    /// Marks the span as failed.
    pub fn error(&mut self, failure: &dyn std::fmt::Display) {
        if let Some(span) = &mut self.span {
            let message = failure.to_string();
            span.set_attribute(KeyValue::new("error", message.clone()));
            span.set_status(Status::error(message));
        }
    }

    /// Renames the span (the server span learns its route after routing).
    pub fn rename(&mut self, name: String) {
        if let Some(span) = &mut self.span {
            span.update_name(name);
        }
    }
}

impl Drop for SpanGuard {
    fn drop(&mut self) {
        if let Some(span) = &mut self.span {
            span.end();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracing_off_records_nothing_and_only_opens_correlation() {
        let telemetry = Telemetry::disabled();
        let (ids, _span) = telemetry.child(
            "process x",
            Kind::Consumer,
            Some("req".into()),
            Some("4bf92f3577b34da6a3ce929d0e0e4736".into()),
            Some("00f067aa0ba902b7".into()),
        );
        assert_eq!(ids.request_id.as_deref(), Some("req"));
        assert_eq!(
            ids.trace_id.as_deref(),
            Some("4bf92f3577b34da6a3ce929d0e0e4736")
        );
        assert_ne!(ids.span_id.as_deref(), Some("00f067aa0ba902b7"));
        assert!(ids.sampled.is_none());
        assert!(telemetry.client("http get", &ids).is_none());
        let (root, _) = telemetry.root(
            "settle payment",
            None,
            Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01"),
        );
        assert_eq!(
            root.trace_id.as_deref(),
            Some("0af7651916cd43dd8448eb211c80319c")
        );
    }

    #[test]
    fn the_sampler_follows_the_switch_and_never_roots_a_client_span() {
        let off = SwitchableSampler::new(false, 1.0);
        let on = SwitchableSampler::new(true, 1.0);
        let id = TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").unwrap();
        let decide = |sampler: &SwitchableSampler, kind: SpanKind| {
            sampler
                .should_sample(None, id, "x", &kind, &[], &[])
                .decision
        };
        assert_eq!(decide(&off, SpanKind::Server), SamplingDecision::Drop);
        assert_eq!(
            decide(&on, SpanKind::Server),
            SamplingDecision::RecordAndSample
        );
        assert_eq!(decide(&on, SpanKind::Client), SamplingDecision::Drop);
    }

    const TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const PARENT: &str = "00f067aa0ba902b7";

    /// Tracing on, without an exporter: spans get real ids and sampling decisions.
    fn traced(probability: f64) -> Telemetry {
        let provider = SdkTracerProvider::builder()
            .with_sampler(SwitchableSampler::new(true, probability))
            .build();
        Telemetry::with_provider(provider).0
    }

    #[test]
    fn enabled_reports_whether_a_tracer_is_set() {
        assert!(!Telemetry::disabled().enabled());
        assert!(traced(1.0).enabled());
        assert_eq!(
            format!("{:?}", Telemetry::disabled()),
            "Telemetry { enabled: false }"
        );
    }

    #[test]
    fn a_server_span_continues_the_incoming_trace_and_its_sampling() {
        let telemetry = traced(1.0);
        let (ids, _span) = telemetry
            .server("http get", Some(&format!("00-{TRACE}-{PARENT}-01")))
            .unwrap();
        assert_eq!(ids.trace_id.as_deref(), Some(TRACE));
        assert_ne!(ids.span_id.as_deref(), Some(PARENT));
        assert!(valid_span_id_of(&ids));
        assert_eq!((ids.request_id, ids.sampled), (None, Some(true)));
        let (unsampled, _span) = telemetry
            .server("http get", Some(&format!("00-{TRACE}-{PARENT}-00")))
            .unwrap();
        assert_eq!(unsampled.trace_id.as_deref(), Some(TRACE));
        assert_eq!(unsampled.sampled, Some(false));
    }

    #[test]
    fn a_server_span_without_a_valid_parent_starts_a_new_trace() {
        let telemetry = traced(1.0);
        for incoming in [None, Some("garbage")] {
            let (ids, _span) = telemetry.server("http get", incoming).unwrap();
            assert!(correlation::valid_trace_id(ids.trace_id.as_deref()).is_some());
            assert_ne!(ids.trace_id.as_deref(), Some(TRACE));
            assert_eq!(ids.sampled, Some(true));
        }
        let (never, _span) = traced(0.0).server("http get", None).unwrap();
        assert_eq!(never.sampled, Some(false));
        assert!(Telemetry::disabled().server("http get", None).is_none());
    }

    #[test]
    fn a_client_span_sends_its_own_id_under_the_callers_trace() {
        let telemetry = traced(1.0);
        let (caller, _span) = telemetry
            .server("http post", Some(&format!("00-{TRACE}-{PARENT}-01")))
            .unwrap();
        let (_client, header) = telemetry.client("http get", &caller).unwrap();
        let parsed = correlation::parse_traceparent(Some(&header)).unwrap();
        assert_eq!(parsed.trace_id, TRACE);
        assert_ne!(Some(parsed.parent_id), caller.span_id);
        assert_eq!(parsed.flags, "01");
    }

    #[test]
    fn a_client_call_outside_traced_work_is_not_sampled() {
        let telemetry = traced(1.0);
        let untraced = Correlation::open(Some("r".into()), Some(TRACE.into()));
        let (_client, header) = telemetry.client("http get", &untraced).unwrap();
        let parsed = correlation::parse_traceparent(Some(&header)).unwrap();
        assert_eq!(parsed.flags, "00");
        assert_ne!(parsed.trace_id, TRACE);
    }

    #[test]
    fn a_child_keeps_the_remote_trace_even_without_a_parent_span() {
        let telemetry = traced(0.0);
        let (ids, _span) = telemetry.child(
            "process card-refund.requested",
            Kind::Consumer,
            Some("req".into()),
            Some(TRACE.into()),
            None,
        );
        assert_eq!(ids.trace_id.as_deref(), Some(TRACE));
        assert_eq!(ids.request_id.as_deref(), Some("req"));
        // A remote parent counts as sampled, whatever the probability for new traces.
        assert_eq!(ids.sampled, Some(true));
        let (fresh, _span) = telemetry.child("x", Kind::Internal, None, None, None);
        assert_ne!(fresh.trace_id.as_deref(), Some(TRACE));
        assert_eq!(fresh.sampled, Some(false));
    }

    #[test]
    fn a_root_span_starts_a_new_trace_with_tracing_on() {
        let telemetry = traced(1.0);
        let (ids, _span) = telemetry.root(
            "settle payment",
            Some("req".into()),
            Some(&format!("00-{TRACE}-{PARENT}-01")),
        );
        assert_ne!(ids.trace_id.as_deref(), Some(TRACE));
        assert_eq!(ids.request_id.as_deref(), Some("req"));
        assert_eq!(ids.sampled, Some(true));
        let (off, _span) = Telemetry::disabled().root("settle payment", None, Some("bogus"));
        assert_eq!(off.trace_id, None);
    }

    #[test]
    fn span_guards_without_a_span_ignore_everything() {
        let mut guard = SpanGuard::none();
        guard.tag("k", 1).tag("l", "v");
        guard.error(&"boom");
        guard.rename("renamed".into());
        drop(guard);
        let (_ids, mut span) = traced(1.0).root("x", None, None);
        span.tag("k", 1);
        span.error(&"boom");
        span.rename("y".into());
    }

    #[test]
    fn span_kinds_map_one_to_one() {
        for (kind, expected) in [
            (Kind::Internal, SpanKind::Internal),
            (Kind::Server, SpanKind::Server),
            (Kind::Client, SpanKind::Client),
            (Kind::Producer, SpanKind::Producer),
            (Kind::Consumer, SpanKind::Consumer),
        ] {
            assert_eq!(SpanKind::from(kind), expected);
        }
    }

    fn valid_span_id_of(ids: &Correlation) -> bool {
        correlation::valid_span_id(ids.span_id.as_deref()).is_some()
    }
}
