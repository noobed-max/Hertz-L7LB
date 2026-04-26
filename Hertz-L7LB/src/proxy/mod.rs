pub mod connection_pool;

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use http_body_util::combinators::BoxBody;
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tracing::{error, info, instrument, warn, debug};

use crate::core::RequestContext;
use crate::health::circuit_breaker::CircuitBreakerManager;
use crate::ratelimit::RateLimiter;
use crate::router::RouteTable;
use crate::telemetry::metrics;

/// Type alias for the response body used throughout the proxy.
pub type ProxyBody = BoxBody<Bytes, hyper::Error>;

/// Type alias for the body type sent to backends.
///
/// We use `Incoming` directly from the client request. The hyper_util pooled
/// client handles connection reuse, keep-alive, and multiplexing internally.
type OutgoingBody = Incoming;

/// The core proxy service.
///
/// Handles a single HTTP request through the full pipeline:
/// 1. Rate limiting (fail fast)
/// 2. Route matching (expression engine)
/// 3. Load balancer selection
/// 4. Circuit breaker check
/// 5. Forward to backend (with hyper_util pooled client)
/// 6. Stream response back
/// 7. Record metrics + update backend stats
pub struct ProxyHandler {
    route_table: Arc<RouteTable>,
    rate_limiter: Arc<dyn RateLimiter>,
    circuit_breakers: Arc<CircuitBreakerManager>,
    /// Pooled HTTP client for forwarding requests to backends.
    http_client: HyperClient<HttpConnector, OutgoingBody>,
}

impl ProxyHandler {
    pub fn new(
        route_table: Arc<RouteTable>,
        rate_limiter: Arc<dyn RateLimiter>,
        circuit_breakers: Arc<CircuitBreakerManager>,
    ) -> Self {
        // Configure the HTTP connector with performance settings
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.set_keepalive(Some(Duration::from_secs(30)));
        connector.enforce_http(true);

        // Build the pooled HTTP client with keep-alive and connection reuse.
        let http_client = HyperClient::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(128)
            .retry_canceled_requests(true)
            .set_host(false) // We set Host header ourselves
            .build(connector);

        Self {
            route_table,
            rate_limiter,
            circuit_breakers,
            http_client,
        }
    }

    /// Handle a single HTTP request through the full proxy pipeline.
    #[instrument(skip(self, req), fields(method = %req.method(), uri = %req.uri()))]
    pub async fn handle_request(
        &self,
        req: Request<Incoming>,
        client_ip: IpAddr,
    ) -> Result<Response<ProxyBody>, hyper::Error> {
        let start = Instant::now();
        let method = req.method().to_string();
        let path = req.uri().path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());

        // --- 1. Rate Limiting (fail fast, before any routing work) ---
        if !self.rate_limiter.check(client_ip) {
            debug!(client_ip = %client_ip, "Rate limited");
            metrics::record_rate_limited(&client_ip.to_string());
            return Ok(error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "Rate limit exceeded. Retry later.",
            ));
        }

        // --- 2. Route Matching ---
        let headers = req.headers().clone();
        let ctx = RequestContext {
            method: &method,
            path: &path,
            headers: &headers,
            client_ip,
            request_id: uuid::Uuid::new_v4(),
            start_time: start,
        };

        let route = match self.route_table.match_route(&ctx) {
            Some(r) => r,
            None => {
                warn!(path = %path, "No route matched");
                return Ok(error_response(
                    StatusCode::NOT_FOUND,
                    "No route matched for this request.",
                ));
            }
        };

        let route_name = route.name.clone();

        // --- 3. Load Balancer Selection ---
        let backend = match route.balancer.select(&route.pool, client_ip) {
            Some(b) => b,
            None => {
                error!(route = %route_name, "No healthy backends available");
                return Ok(error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "No healthy backends available.",
                ));
            }
        };

        // --- 4. Circuit Breaker Check ---
        if !self.circuit_breakers.allow_request(backend.id) {
            let state = self.circuit_breakers.state(backend.id);
            warn!(
                backend = %backend.addr,
                state = ?state,
                "Circuit breaker rejected request"
            );
            metrics::set_circuit_breaker_state(
                &backend.addr.to_string(),
                state as u8,
            );
            return Ok(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Backend circuit breaker is open.",
            ));
        }

        // --- 5. Acquire Connection & Forward (with hyper_util pooled client) ---
        let _guard = backend.acquire();
        let backend_addr = backend.addr;

        let result = forward_request_pooled(
            req,
            backend_addr,
            &path,
            &self.http_client,
        ).await;

        let duration = start.elapsed();
        let duration_secs = duration.as_secs_f64();
        let latency_us = duration.as_micros() as u64;

        match result {
            Ok(response) => {
                let status = response.status().as_u16();

                // Record success/failure based on status code
                if status >= 500 {
                    backend.record_failure();
                    self.circuit_breakers.record_failure(backend.id, 20);
                } else {
                    backend.record_success(latency_us);
                    self.circuit_breakers.record_success(backend.id);
                }

                // Record metrics
                metrics::record_request(
                    &route_name,
                    &backend_addr.to_string(),
                    status,
                    &method,
                    duration_secs,
                );
                metrics::record_backend_response_time(
                    &backend_addr.to_string(),
                    duration_secs,
                );

                info!(
                    status,
                    latency_us,
                    backend = %backend_addr,
                    route = %route_name,
                    "Request proxied"
                );

                Ok(response)
            }
            Err(e) => {
                error!(
                    error = %e,
                    backend = %backend_addr,
                    route = %route_name,
                    "Upstream connection failed"
                );

                backend.record_failure();
                self.circuit_breakers.record_failure(backend.id, 20);

                metrics::record_request(
                    &route_name,
                    &backend_addr.to_string(),
                    502,
                    &method,
                    duration_secs,
                );

                Ok(error_response(
                    StatusCode::BAD_GATEWAY,
                    "Upstream connection failed.",
                ))
            }
        }
    }
}

/// Forward a request to a backend using hyper_util's pooled HTTP client.
///
/// Rewrites the request URI to an absolute form (`http://backend:port/path`)
/// required by the hyper client for connection routing. Connection reuse
/// and keep-alive are managed automatically by the pool.
async fn forward_request_pooled(
    req: Request<Incoming>,
    backend_addr: std::net::SocketAddr,
    path: &str,
    client: &HyperClient<HttpConnector, OutgoingBody>,
) -> Result<Response<ProxyBody>, Box<dyn std::error::Error + Send + Sync>> {
    // Build the absolute URI for the backend
    // hyper_util's Client needs scheme+authority to route to the correct pool
    let backend_uri = format!("http://{}{}", backend_addr, path);
    let uri: hyper::Uri = backend_uri.parse()?;

    // Rebuild the request with the backend URI and forwarded headers
    let (mut parts, body) = req.into_parts();
    parts.uri = uri;

    // Set the Host header to the backend address
    parts.headers.insert(
        hyper::header::HOST,
        hyper::header::HeaderValue::from_str(&backend_addr.to_string())
            .unwrap_or_else(|_| hyper::header::HeaderValue::from_static("localhost")),
    );

    let backend_req = Request::from_parts(parts, body);

    // Send via the pooled client
    let response = client.request(backend_req).await?;

    Ok(response.map(|b| b.boxed()))
}

/// Build an error response with a text body.
fn error_response(status: StatusCode, message: &str) -> Response<ProxyBody> {
    Response::builder()
        .status(status)
        .header("Content-Type", "text/plain")
        .header("X-Hertz-Error", "true")
        .body(
            Full::new(Bytes::from(message.to_string()))
                .map_err(|e| -> hyper::Error { match e {} })
                .boxed(),
        )
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_response_format() {
        let resp = error_response(StatusCode::TOO_MANY_REQUESTS, "Rate limited");
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers().get("X-Hertz-Error").unwrap().to_str().unwrap(),
            "true"
        );
    }

    #[test]
    fn test_error_response_bad_gateway() {
        let resp = error_response(StatusCode::BAD_GATEWAY, "Upstream failed");
        assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn test_error_response_not_found() {
        let resp = error_response(StatusCode::NOT_FOUND, "No route");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}