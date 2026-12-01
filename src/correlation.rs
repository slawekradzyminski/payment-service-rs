//! Correlation ids shared by every hop (contract section "Correlation IDs"): the `X-Request-Id`
//! header (1-128 characters of `[A-Za-z0-9._-]`) and the W3C `traceparent`
//! (`00-<32 hex trace id>-<16 hex parent id>-<2 hex flags>`, neither id all zeros).
//!
//! The Java service keeps them in the logging MDC (a thread-local). Here they live in a Tokio
//! task-local that [`scope`] sets for the duration of a future, so a scope can never leak onto
//! another task: leaving the future restores whatever was there before.

use std::future::Future;

use rand::Rng as _;

pub const REQUEST_ID_HEADER: &str = "x-request-id";
pub const TRACEPARENT_HEADER: &str = "traceparent";

/// The ids of the work in progress; the logger writes them on every line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Correlation {
    pub request_id: Option<String>,
    pub trace_id: Option<String>,
    /// This hop's span (a made-up one with tracing off, the current tracing span with it on).
    pub span_id: Option<String>,
    /// With tracing on: whether the current span is sampled. `None` with tracing off.
    pub sampled: Option<bool>,
}

impl Correlation {
    /// `request_id` and `trace_id` with a new span id for this hop (`Correlation.open`).
    #[must_use]
    pub fn open(request_id: Option<String>, trace_id: Option<String>) -> Self {
        let span_id = trace_id.as_ref().map(|_| new_span_id());
        Self {
            request_id,
            trace_id,
            span_id,
            sampled: None,
        }
    }

    /// The `traceparent` of the current span, or `None` outside a traced context.
    #[must_use]
    pub fn traceparent(&self) -> Option<String> {
        match (&self.trace_id, &self.span_id) {
            (Some(trace), Some(span)) => Some(traceparent(trace, span)),
            _ => None,
        }
    }
}

tokio::task_local! {
    static CURRENT: Correlation;
}

/// The ids of the current task, or empty ones outside any scope.
#[must_use]
pub fn current() -> Correlation {
    CURRENT.try_with(Clone::clone).unwrap_or_default()
}

/// Runs `future` with `correlation` as the current ids.
pub async fn scope<F: Future>(correlation: Correlation, future: F) -> F::Output {
    CURRENT.scope(correlation, future).await
}

/// Runs `f` with `correlation` as the current ids (for synchronous code such as tests).
pub fn sync_scope<R>(correlation: Correlation, f: impl FnOnce() -> R) -> R {
    CURRENT.sync_scope(correlation, f)
}

/// A parsed, valid `traceparent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceParent {
    pub trace_id: String,
    pub parent_id: String,
    pub flags: String,
}

/// `candidate` when it is a valid request id.
#[must_use]
pub fn valid_request_id(candidate: Option<&str>) -> Option<String> {
    candidate
        .filter(|value| {
            (1..=128).contains(&value.len())
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
        .map(ToOwned::to_owned)
}

/// `candidate` when it is 32 lower-case hex digits, not all zeros.
#[must_use]
pub fn valid_trace_id(candidate: Option<&str>) -> Option<String> {
    candidate
        .filter(|value| lower_hex(value, 32))
        .map(ToOwned::to_owned)
}

/// `candidate` when it is 16 lower-case hex digits, not all zeros.
#[must_use]
pub fn valid_span_id(candidate: Option<&str>) -> Option<String> {
    candidate
        .filter(|value| lower_hex(value, 16))
        .map(ToOwned::to_owned)
}

fn lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && !value.bytes().all(|b| b == b'0')
}

/// The parsed header, or `None` when it is missing or invalid.
#[must_use]
pub fn parse_traceparent(header: Option<&str>) -> Option<TraceParent> {
    let header = header?;
    let mut parts = header.split('-');
    let (version, trace, parent, flags) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some()
        || version != "00"
        || flags.len() != 2
        || !flags
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        || !lower_hex(trace, 32)
        || !lower_hex(parent, 16)
    {
        return None;
    }
    Some(TraceParent {
        trace_id: trace.to_owned(),
        parent_id: parent.to_owned(),
        flags: flags.to_owned(),
    })
}

#[must_use]
pub fn new_request_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

#[must_use]
pub fn new_trace_id() -> String {
    random_hex::<16>()
}

#[must_use]
pub fn new_span_id() -> String {
    random_hex::<8>()
}

/// `00-<traceId>-<spanId>-01`.
#[must_use]
pub fn traceparent(trace_id: &str, span_id: &str) -> String {
    format!("00-{trace_id}-{span_id}-01")
}

fn random_hex<const N: usize>() -> String {
    let mut bytes = [0u8; N];
    loop {
        rand::rng().fill_bytes(&mut bytes);
        if bytes.iter().any(|b| *b != 0) {
            return hex::encode(bytes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_id_of_128_characters_is_kept_and_129_are_not() {
        let ok = "a".repeat(128);
        assert_eq!(valid_request_id(Some(&ok)), Some(ok.clone()));
        assert_eq!(valid_request_id(Some(&"a".repeat(129))), None);
        assert_eq!(valid_request_id(Some("")), None);
        assert_eq!(valid_request_id(Some("bad id;x")), None);
        assert_eq!(valid_request_id(Some("A.b_c-1")), Some("A.b_c-1".into()));
    }

    #[test]
    fn a_valid_traceparent_is_parsed() {
        let parsed = parse_traceparent(Some(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        ))
        .unwrap();
        assert_eq!(parsed.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(parsed.parent_id, "00f067aa0ba902b7");
        assert_eq!(parsed.flags, "01");
        for invalid in [
            "01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-x",
            "garbage",
        ] {
            assert_eq!(parse_traceparent(Some(invalid)), None, "{invalid}");
        }
    }

    #[test]
    fn generated_ids_are_valid_and_distinct() {
        let (a, b) = (new_trace_id(), new_trace_id());
        assert!(valid_trace_id(Some(&a)).is_some() && a != b);
        assert!(valid_span_id(Some(&new_span_id())).is_some());
        assert!(valid_request_id(Some(&new_request_id())).is_some());
    }

    #[test]
    fn a_scope_sets_the_ids_and_restores_the_previous_ones() {
        assert_eq!(current(), Correlation::default());
        let outer = Correlation::open(Some("outer".into()), Some(new_trace_id()));
        sync_scope(outer.clone(), || {
            assert_eq!(current(), outer);
            sync_scope(Correlation::open(Some("inner".into()), None), || {
                assert_eq!(current().request_id.as_deref(), Some("inner"));
                assert_eq!(current().trace_id, None);
                assert_eq!(current().traceparent(), None);
            });
            assert_eq!(current(), outer);
        });
        assert_eq!(current(), Correlation::default());
    }

    #[test]
    fn opening_without_a_trace_has_no_span_and_no_traceparent() {
        let ids = Correlation::open(Some("r".into()), None);
        assert_eq!((ids.span_id, ids.sampled), (None, None));
        let traced = Correlation::open(None, Some("a".repeat(32)));
        let span = traced.span_id.clone().unwrap();
        assert!(valid_span_id(Some(&span)).is_some());
        assert_eq!(
            traced.traceparent(),
            Some(format!("00-{}-{span}-01", "a".repeat(32)))
        );
    }

    #[test]
    fn trace_and_span_ids_must_be_lower_case_hex_of_their_length() {
        assert!(valid_trace_id(Some(&"f".repeat(32))).is_some());
        assert_eq!(valid_trace_id(Some(&"F".repeat(32))), None);
        assert_eq!(valid_trace_id(Some(&"a".repeat(31))), None);
        assert_eq!(valid_trace_id(Some(&"a".repeat(33))), None);
        assert_eq!(valid_trace_id(Some(&"0".repeat(32))), None);
        assert_eq!(valid_trace_id(Some(&"g".repeat(32))), None);
        assert_eq!(valid_trace_id(None), None);
        assert!(valid_span_id(Some("0000000000000001")).is_some());
        assert_eq!(valid_span_id(Some(&"0".repeat(16))), None);
        assert_eq!(valid_span_id(Some(&"a".repeat(32))), None);
    }

    #[test]
    fn request_ids_refuse_non_ascii_and_other_punctuation() {
        for bad in ["é", "a b", "a/b", "a+b", "a\nb", "ä".repeat(10).as_str()] {
            assert_eq!(valid_request_id(Some(bad)), None, "{bad}");
        }
        assert_eq!(valid_request_id(None), None);
        assert_eq!(valid_request_id(Some("...")), Some("...".into()));
    }

    #[test]
    fn traceparent_flags_are_two_lower_case_hex_digits() {
        let with_flags = |flags: &str| {
            parse_traceparent(Some(&format!(
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-{flags}"
            )))
        };
        assert_eq!(with_flags("00").unwrap().flags, "00");
        assert_eq!(with_flags("ff").unwrap().flags, "ff");
        for bad in ["0", "001", "0A", "zz", ""] {
            assert_eq!(with_flags(bad), None, "{bad}");
        }
        assert_eq!(parse_traceparent(None), None);
        assert_eq!(parse_traceparent(Some("")), None);
        assert_eq!(
            parse_traceparent(Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7")),
            None
        );
    }

    #[test]
    fn the_traceparent_is_always_sampled_version_zero() {
        assert_eq!(traceparent("t", "s"), "00-t-s-01");
        let header = traceparent(&new_trace_id(), &new_span_id());
        assert!(parse_traceparent(Some(&header)).is_some(), "{header}");
    }

    #[tokio::test]
    async fn an_async_scope_does_not_leak_into_other_tasks() {
        let ids = Correlation::open(Some("scoped".into()), None);
        let inside = scope(ids.clone(), async {
            let spawned = tokio::spawn(async { current() }).await.unwrap();
            (current(), spawned)
        })
        .await;
        assert_eq!(inside, (ids, Correlation::default()));
        assert_eq!(current(), Correlation::default());
    }
}
