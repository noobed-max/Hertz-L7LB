use std::net::SocketAddr;

use metrics::{counter, gauge, histogram, describe_counter, describe_gauge, describe_histogram};
use metrics_exporter_prometheus::PrometheusBuilder;
use tracing::{info, error};

/// Initialize Prometheus metrics endpoint.
///
/// Starts a standalone HTTP server on `admin_addr` that exposes
/// `/metrics` in Prometheus text format.
pub fn init_prometheus_metrics(admin_addr: SocketAddr) {
    // Register metric descriptions
    describe_counter!(
        "hertz_requests_total",
        "Total number of requests processed"
    );
    describe_counter!(
        "hertz_rate_limited_total",
        "Total number of rate-limited requests"
    );
    describe_histogram!(
        "hertz_request_duration_seconds",
        "Request processing duration in seconds"
    );
    describe_histogram!(
        "hertz_backend_response_time_seconds",
        "Backend response time in seconds"
    );
    describe_gauge!(
        "hertz_active_connections",
        "Number of currently active connections"
    );
    describe_gauge!(
        "hertz_backend_healthy",
        "Whether a backend is healthy (1) or not (0)"
    );
    describe_gauge!(
        "hertz_circuit_breaker_state",
        "Circuit breaker state: 0=closed, 1=open, 2=half-open"
    );

    match PrometheusBuilder::new()
        .with_http_listener(admin_addr)
        .install()
    {
        Ok(()) => {
            info!(
                addr = %admin_addr,
                "Prometheus metrics endpoint started at /metrics"
            );
        }
        Err(e) => {
            error!(error = %e, "Failed to start Prometheus metrics endpoint");
        }
    }
}

/// Metric handles for one route, registered once when the route is built.
///
/// Recording through pre-registered handles is a few atomic operations; the free functions
/// below format label strings on every call and are kept for compatibility only.
#[derive(Clone)]
pub struct RouteMetrics {
    /// Request counters indexed by status class (1xx..5xx).
    requests_by_class: [metrics::Counter; 5],
    duration: metrics::Histogram,
}

impl Default for RouteMetrics {
    fn default() -> Self {
        Self {
            requests_by_class: std::array::from_fn(|_| metrics::Counter::noop()),
            duration: metrics::Histogram::noop(),
        }
    }
}

impl RouteMetrics {
    /// Registers the handles for `route` with the installed recorder (no-op without one).
    pub fn register(route: &str) -> Self {
        const CLASSES: [&str; 5] = ["1xx", "2xx", "3xx", "4xx", "5xx"];
        Self {
            requests_by_class: std::array::from_fn(|i| {
                counter!(
                    "hertz_requests_total",
                    "route" => route.to_string(),
                    "status_class" => CLASSES[i]
                )
            }),
            duration: histogram!("hertz_request_duration_seconds", "route" => route.to_string()),
        }
    }

    /// Records one finished request.
    pub fn record(&self, status: u16, duration_secs: f64) {
        let class = usize::from((status / 100).clamp(1, 5)) - 1;
        self.requests_by_class[class].increment(1);
        self.duration.record(duration_secs);
    }
}

/// Record a completed request.
pub fn record_request(
    route: &str,
    backend: &str,
    status: u16,
    method: &str,
    duration_secs: f64,
) {
    let labels = [
        ("route", route.to_string()),
        ("backend", backend.to_string()),
        ("status", status.to_string()),
        ("method", method.to_string()),
    ];

    counter!("hertz_requests_total", &labels).increment(1);
    histogram!("hertz_request_duration_seconds", &labels).record(duration_secs);
}

/// Record a backend response time.
pub fn record_backend_response_time(backend: &str, duration_secs: f64) {
    let labels = [("backend", backend.to_string())];
    histogram!("hertz_backend_response_time_seconds", &labels).record(duration_secs);
}

/// Record a rate-limited request.
pub fn record_rate_limited(client_ip: &str) {
    let labels = [("client_ip", client_ip.to_string())];
    counter!("hertz_rate_limited_total", &labels).increment(1);
}

/// Update active connection count.
pub fn set_active_connections(worker_id: usize, count: usize) {
    let labels = [("worker_id", worker_id.to_string())];
    gauge!("hertz_active_connections", &labels).set(count as f64);
}

/// Update backend health status.
pub fn set_backend_health(backend: &str, healthy: bool) {
    let labels = [("backend", backend.to_string())];
    gauge!("hertz_backend_healthy", &labels).set(if healthy { 1.0 } else { 0.0 });
}

/// Update circuit breaker state.
pub fn set_circuit_breaker_state(backend: &str, state: u8) {
    let labels = [("backend", backend.to_string())];
    gauge!("hertz_circuit_breaker_state", &labels).set(state as f64);
}

#[cfg(test)]
mod tests {
    use super::*;

    // Metrics recording functions are tested via integration tests
    // since they require a metrics recorder to be installed.

    #[test]
    fn test_metric_functions_dont_panic() {
        // These should not panic even without a recorder installed
        // (the metrics crate uses a noop recorder by default)
        record_request("api", "127.0.0.1:8080", 200, "GET", 0.001);
        record_backend_response_time("127.0.0.1:8080", 0.005);
        record_rate_limited("192.168.1.1");
        set_active_connections(0, 42);
        set_backend_health("127.0.0.1:8080", true);
        set_circuit_breaker_state("127.0.0.1:8080", 0);
    }
}
