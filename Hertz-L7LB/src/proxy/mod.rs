//! Epoll engine: Tokio's reactor with hyper. Portable fallback for the io_uring engine.

pub mod connection_pool;

use std::cell::Cell;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use http_body_util::BodyExt;
use http_body_util::Full;
use hyper::body::Incoming;
use hyper::header::HeaderName;
use hyper::header::HeaderValue;
use hyper::server::conn::http1;
use hyper::Request;
use hyper::Response;
use hyper::StatusCode;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client as HyperClient;
use hyper_util::rt::TokioExecutor;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tracing::debug;
use tracing::warn;

use crate::core::RequestContext;
use crate::health::circuit_breaker::CircuitBreakerManager;
use crate::state::StateHandle;
use crate::telemetry::propagation;

/// Type alias for the response body used throughout the proxy.
pub type ProxyBody = BoxBody<Bytes, hyper::Error>;

/// Body type sent to backends: the client's body, streamed through.
type OutgoingBody = Incoming;

thread_local! {
    /// Per-worker request counter used to build cheap, unique request IDs.
    static REQUEST_SEQ: Cell<u64> = const { Cell::new(0) };
}

/// The epoll engine's request handler.
///
/// Pipeline: rate limit, route match, balancer selection, circuit-breaker check, forward through
/// hyper's pooled client, stream the response back, record metrics and backend statistics.
pub struct ProxyHandler {
    state: Arc<StateHandle>,
    circuit_breakers: Arc<CircuitBreakerManager>,
    http_client: HyperClient<HttpConnector, OutgoingBody>,
}

impl ProxyHandler {
    pub fn new(state: Arc<StateHandle>, circuit_breakers: Arc<CircuitBreakerManager>) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.set_keepalive(Some(Duration::from_secs(30)));
        connector.enforce_http(true);
        let http_client = HyperClient::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(128)
            .retry_canceled_requests(true)
            .set_host(false)
            .build(connector);
        Self {
            state,
            circuit_breakers,
            http_client,
        }
    }

    /// Handles one request through the full proxy pipeline.
    pub async fn handle_request(
        &self,
        req: Request<Incoming>,
        client_ip: IpAddr,
    ) -> Result<Response<ProxyBody>, hyper::Error> {
        let start = Instant::now();
        let state = self.state.load();

        if !state.rate_limiter.check(client_ip) {
            debug!(client_ip = %client_ip, "Rate limited");
            return Ok(error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "Rate limit exceeded. Retry later.",
            ));
        }

        let seq = REQUEST_SEQ.with(|c| {
            c.set(c.get() + 1);
            c.get()
        });
        let path_and_query = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/")
            .to_string();
        let (route, backend) = {
            let ctx = RequestContext {
                method: req.method().as_str(),
                path: &path_and_query,
                headers: req.headers(),
                client_ip,
                request_id: uuid::Uuid::from_u64_pair(std::process::id().into(), seq),
                start_time: start,
            };
            let Some(route) = state.route_table.match_route(&ctx) else {
                return Ok(error_response(
                    StatusCode::NOT_FOUND,
                    "No route matched for this request.",
                ));
            };
            let Some(backend) = route.balancer.select(&route.pool, client_ip) else {
                return Ok(error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "No healthy backends available.",
                ));
            };
            (route, backend)
        };

        if !self.circuit_breakers.allow_request(backend.id) {
            warn!(backend = %backend.addr, "Circuit breaker rejected request");
            return Ok(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Backend circuit breaker is open.",
            ));
        }

        let (mut parts, body) = req.into_parts();
        let forwarded_for = match parts
            .headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
        {
            Some(previous) => format!("{previous}, {client_ip}"),
            None => client_ip.to_string(),
        };
        if let Ok(value) = HeaderValue::try_from(forwarded_for) {
            parts
                .headers
                .insert(HeaderName::from_static("x-forwarded-for"), value);
        }
        let span = state.otel_enabled.then(|| {
            let incoming = propagation::IncomingTraceHeaders::collect(|name| {
                parts.headers.get(name).and_then(|v| v.to_str().ok())
            });
            propagation::start_request_span(&incoming, parts.method.as_str(), &path_and_query)
        });
        if let Some(span) = &span {
            let outgoing = propagation::outgoing_headers(span);
            for (name, value) in outgoing.pairs {
                if let (Ok(name), Ok(value)) =
                    (HeaderName::try_from(name), HeaderValue::try_from(value))
                {
                    parts.headers.insert(name, value);
                }
            }
        }

        let _guard = backend.acquire();
        let backend_addr = backend.addr;
        let result = forward_request_pooled(
            Request::from_parts(parts, body),
            backend_addr,
            &path_and_query,
            &self.http_client,
        )
        .await;
        let elapsed = start.elapsed();
        let status = match &result {
            Ok(response) => response.status().as_u16(),
            Err(_) => 502,
        };
        if status >= 500 {
            backend.record_failure();
            self.circuit_breakers.record_failure(backend.id, 20);
        } else {
            backend.record_success(elapsed.as_micros() as u64);
            self.circuit_breakers.record_success(backend.id);
        }
        route.metrics.record(status, elapsed.as_secs_f64());
        backend.response_histogram.record(elapsed.as_secs_f64());
        if let Some(span) = &span {
            span.record("http.response.status_code", status);
        }
        debug!(status, latency_us = elapsed.as_micros() as u64, backend = %backend_addr, route = %route.name, "Request proxied");

        match result {
            Ok(response) => Ok(response),
            Err(e) => {
                warn!(error = %e, backend = %backend_addr, route = %route.name, "Upstream connection failed");
                Ok(error_response(
                    StatusCode::BAD_GATEWAY,
                    "Upstream connection failed.",
                ))
            }
        }
    }
}

/// Runs one epoll worker's accept loop: one hyper HTTP/1.1 connection task per client.
pub async fn serve_epoll_worker(
    worker_id: usize,
    listener: TcpListener,
    handler: Arc<ProxyHandler>,
) {
    loop {
        match listener.accept().await {
            Ok((stream, remote_addr)) => {
                let handler = Arc::clone(&handler);
                let client_ip = remote_addr.ip();
                tokio::task::spawn(async move {
                    let service = hyper::service::service_fn(move |req| {
                        let handler = Arc::clone(&handler);
                        async move { handler.handle_request(req, client_ip).await }
                    });
                    if let Err(e) = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await
                    {
                        debug!(error = %e, remote_addr = %remote_addr, worker_id, "Connection ended with error");
                    }
                });
            }
            Err(e) => {
                warn!(error = %e, worker_id, "Failed to accept connection");
                // Usually EMFILE; back off briefly instead of spinning.
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }
}

/// Forwards a request to a backend using hyper_util's pooled client.
async fn forward_request_pooled(
    req: Request<Incoming>,
    backend_addr: std::net::SocketAddr,
    path: &str,
    client: &HyperClient<HttpConnector, OutgoingBody>,
) -> Result<Response<ProxyBody>, Box<dyn std::error::Error + Send + Sync>> {
    let uri: hyper::Uri = format!("http://{backend_addr}{path}").parse()?;
    let (mut parts, body) = req.into_parts();
    parts.uri = uri;
    let response = client.request(Request::from_parts(parts, body)).await?;
    Ok(response.map(|b| b.boxed()))
}

/// Builds a proxy-generated error response with a text body.
fn error_response(status: StatusCode, message: &'static str) -> Response<ProxyBody> {
    let mut response = Response::new(
        Full::new(Bytes::from_static(message.as_bytes()))
            .map_err(|e| match e {})
            .boxed(),
    );
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        hyper::header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain"),
    );
    headers.insert(
        HeaderName::from_static("x-hertz-error"),
        HeaderValue::from_static("true"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_error_response_format() {
        let resp = error_response(StatusCode::TOO_MANY_REQUESTS, "Rate limited");
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            resp.headers()
                .get("X-Hertz-Error")
                .unwrap()
                .to_str()
                .unwrap(),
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
