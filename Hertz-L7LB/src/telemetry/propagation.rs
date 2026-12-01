//! W3C trace-context propagation (`traceparent` / `tracestate`) through the proxy.
//!
//! For each proxied request Hertz starts a server span whose parent is the context extracted
//! from the client's headers, then injects that span's context into the request sent to the
//! backend. The backend's spans therefore join the client's trace with Hertz in between.

use opentelemetry::propagation::Extractor;
use opentelemetry::propagation::Injector;
use smallvec::SmallVec;
use tracing::Span;

/// Header names this module reads and writes.
pub const TRACE_HEADERS: [&str; 2] = ["traceparent", "tracestate"];

/// Trace headers taken from a client request.
#[derive(Default)]
pub struct IncomingTraceHeaders<'a> {
    pairs: SmallVec<[(&'static str, &'a str); 2]>,
}

impl<'a> IncomingTraceHeaders<'a> {
    /// Collects the trace headers using `lookup` to read header values by name.
    pub fn collect(lookup: impl Fn(&str) -> Option<&'a str>) -> Self {
        let mut pairs = SmallVec::new();
        for name in TRACE_HEADERS {
            if let Some(value) = lookup(name) {
                pairs.push((name, value));
            }
        }
        Self { pairs }
    }
}

impl Extractor for IncomingTraceHeaders<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| *value)
    }

    fn keys(&self) -> Vec<&str> {
        self.pairs.iter().map(|(name, _)| *name).collect()
    }
}

/// Trace headers to send to the backend.
#[derive(Default)]
pub struct OutgoingTraceHeaders {
    pub pairs: SmallVec<[(String, String); 2]>,
}

impl Injector for OutgoingTraceHeaders {
    fn set(&mut self, key: &str, value: String) {
        self.pairs.push((key.to_string(), value));
    }
}

/// Starts the server span for one proxied request, parented on the client's trace context.
pub fn start_request_span(incoming: &IncomingTraceHeaders<'_>, method: &str, target: &str) -> Span {
    use tracing_opentelemetry::OpenTelemetrySpanExt;

    let span = tracing::info_span!(
        "proxy_request",
        otel.kind = "server",
        http.request.method = method,
        url.path = target,
        http.response.status_code = tracing::field::Empty,
    );
    let parent = opentelemetry::global::get_text_map_propagator(|p| p.extract(incoming));
    span.set_parent(parent);
    span
}

/// Returns the trace headers that carry `span`'s context to the backend.
///
/// Empty when the span is disabled (for example filtered out by the log level); callers then
/// forward the client's original trace headers unchanged so the trace is not broken.
pub fn outgoing_headers(span: &Span) -> OutgoingTraceHeaders {
    use tracing_opentelemetry::OpenTelemetrySpanExt;

    let mut out = OutgoingTraceHeaders::default();
    if span.is_disabled() {
        return out;
    }
    let cx = span.context();
    opentelemetry::global::get_text_map_propagator(|p| p.inject_context(&cx, &mut out));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extractor_matches_names_case_insensitively() {
        let headers = IncomingTraceHeaders::collect(|name| {
            (name == "traceparent")
                .then_some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01")
        });
        assert_eq!(headers.keys(), vec!["traceparent"]);
        assert!(headers.get("TraceParent").is_some());
        assert!(headers.get("tracestate").is_none());
    }
}
