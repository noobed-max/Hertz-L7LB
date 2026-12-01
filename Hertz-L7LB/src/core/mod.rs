pub mod error;

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Unique identifier for a backend server.
pub type BackendId = usize;

/// Represents a single backend server with atomic state tracking.
/// All counters use relaxed or acquire/release ordering for lock-free performance.
#[derive(Debug)]
pub struct Backend {
    pub id: BackendId,
    pub addr: SocketAddr,
    pub weight: u32,

    // --- Atomic state (written from hot path, lock-free) ---
    pub active_connections: AtomicUsize,
    pub total_requests: AtomicU64,
    pub failed_requests: AtomicU64,
    /// Exponentially-weighted moving average of response time in microseconds × 1000
    /// for sub-microsecond precision without floating point.
    pub response_time_ema: AtomicU64,
    pub healthy: AtomicBool,
}

impl Backend {
    pub fn new(id: BackendId, addr: SocketAddr, weight: u32) -> Self {
        Self {
            id,
            addr,
            weight,
            active_connections: AtomicUsize::new(0),
            total_requests: AtomicU64::new(0),
            failed_requests: AtomicU64::new(0),
            response_time_ema: AtomicU64::new(0),
            healthy: AtomicBool::new(true),
        }
    }

    /// Increment active connections. Returns a guard that decrements on drop.
    pub fn acquire_connection(self: &Arc<Self>) -> ConnectionGuard {
        self.active_connections.fetch_add(1, Ordering::Relaxed);
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        ConnectionGuard {
            backend: Arc::clone(self),
        }
    }

    pub fn record_success(&self, latency_us: u64) {
        // EMA with α = 0.2 (stored as integer math: new = old * 800/1000 + sample * 200/1000)
        let old = self.response_time_ema.load(Ordering::Relaxed);
        let ema = if old == 0 {
            latency_us * 1000
        } else {
            (old * 800 + latency_us * 1000 * 200) / 1000
        };
        self.response_time_ema.store(ema, Ordering::Relaxed);
    }

    pub fn record_failure(&self) {
        self.failed_requests.fetch_add(1, Ordering::Relaxed);
    }
}

/// RAII guard that decrements active_connections when the request completes.
pub struct ConnectionGuard {
    backend: Arc<Backend>,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.backend
            .active_connections
            .fetch_sub(1, Ordering::Relaxed);
    }
}

/// Read access to request headers, independent of how they were parsed.
///
/// The epoll engine routes on hyper's `HeaderMap`; the io_uring engine routes on header byte
/// ranges inside its read buffer. Both implement this trait so routing code is shared.
pub trait HeaderLookup {
    /// Returns the value of the first header named `name` (case-insensitive), if it is UTF-8.
    fn header(&self, name: &str) -> Option<&str>;
}

impl HeaderLookup for hyper::HeaderMap {
    fn header(&self, name: &str) -> Option<&str> {
        self.get(name).and_then(|v| v.to_str().ok())
    }
}

/// Per-request context built once with borrowed data.
/// Used by the routing expression engine and load balancer.
pub struct RequestContext<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub headers: &'a dyn HeaderLookup,
    pub client_ip: IpAddr,
    pub request_id: uuid::Uuid,
    pub start_time: Instant,
}

impl<'a> RequestContext<'a> {
    pub fn header_value(&self, name: &str) -> Option<&'a str> {
        self.headers.header(name)
    }

    pub fn query_param(&self, name: &str) -> Option<&'a str> {
        // Parse query string from path
        let query = self.path.split('?').nth(1)?;
        for pair in query.split('&') {
            let mut parts = pair.splitn(2, '=');
            if let (Some(key), Some(value)) = (parts.next(), parts.next()) {
                if key == name {
                    return Some(value);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[test]
    fn test_backend_connection_guard() {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));
        let backend = Arc::new(Backend::new(0, addr, 1));
        assert_eq!(backend.active_connections.load(Ordering::Relaxed), 0);

        {
            let _guard = backend.acquire_connection();
            assert_eq!(backend.active_connections.load(Ordering::Relaxed), 1);
            assert_eq!(backend.total_requests.load(Ordering::Relaxed), 1);
        }
        // Guard dropped → count back to 0
        assert_eq!(backend.active_connections.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_backend_ema_tracking() {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));
        let backend = Backend::new(0, addr, 1);

        // First sample initializes EMA
        backend.record_success(1000); // 1ms
        assert_eq!(backend.response_time_ema.load(Ordering::Relaxed), 1_000_000);

        // Second sample should be weighted
        backend.record_success(2000); // 2ms
        let ema = backend.response_time_ema.load(Ordering::Relaxed);
        assert!(ema > 1_000_000 && ema < 2_000_000);
    }

    #[test]
    fn test_request_context_query_param() {
        let headers = hyper::HeaderMap::new();
        let ctx = RequestContext {
            method: "GET",
            path: "/api/users?version=2&format=json",
            headers: &headers,
            client_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            request_id: uuid::Uuid::new_v4(),
            start_time: Instant::now(),
        };

        assert_eq!(ctx.query_param("version"), Some("2"));
        assert_eq!(ctx.query_param("format"), Some("json"));
        assert_eq!(ctx.query_param("missing"), None);
    }
}
