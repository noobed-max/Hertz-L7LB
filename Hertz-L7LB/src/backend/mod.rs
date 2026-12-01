use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

/// Backend server representation with lock-free atomic state tracking.
///
/// All mutable state uses atomics to avoid locks on the request hot path.
/// The `ConnectionGuard` RAII pattern ensures connection counts stay accurate.
#[derive(Debug)]
pub struct Backend {
    pub id: usize,
    pub addr: SocketAddr,
    pub weight: u32,

    // --- Lock-free atomic state ---
    pub active_connections: AtomicUsize,
    pub total_requests: AtomicU64,
    pub failed_requests: AtomicU64,
    /// EMA of response time in microseconds × 1000 for precision.
    pub response_time_ema: AtomicU64,
    pub healthy: AtomicBool,
    /// Pre-registered histogram handle, so the hot path never formats metric labels.
    pub response_histogram: metrics::Histogram,
}

impl Backend {
    pub fn new(id: usize, addr: SocketAddr, weight: u32) -> Self {
        Self {
            id,
            addr,
            weight,
            active_connections: AtomicUsize::new(0),
            total_requests: AtomicU64::new(0),
            failed_requests: AtomicU64::new(0),
            response_time_ema: AtomicU64::new(0),
            healthy: AtomicBool::new(true),
            response_histogram: metrics::histogram!(
                "hertz_backend_response_time_seconds",
                "backend" => addr.to_string()
            ),
        }
    }

    pub fn is_healthy(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    pub fn mark_healthy(&self) {
        self.healthy.store(true, Ordering::Release);
    }

    pub fn mark_unhealthy(&self) {
        self.healthy.store(false, Ordering::Release);
    }

    /// Record a successful response. Updates EMA with α = 0.2.
    pub fn record_success(&self, latency_us: u64) {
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

    /// Acquire a connection slot. Returns a guard that releases on drop.
    pub fn acquire(self: &Arc<Self>) -> ConnectionGuard {
        self.active_connections.fetch_add(1, Ordering::Relaxed);
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        ConnectionGuard {
            backend: Arc::clone(self),
        }
    }
}

/// RAII guard that decrements active_connections on drop.
/// This ensures the count stays accurate even if the handler panics.
pub struct ConnectionGuard {
    backend: Arc<Backend>,
}

impl ConnectionGuard {
    pub fn backend(&self) -> &Arc<Backend> {
        &self.backend
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.backend
            .active_connections
            .fetch_sub(1, Ordering::Relaxed);
    }
}

/// A pool of backends for a single route, with shared state.
#[derive(Debug)]
pub struct BackendPool {
    pub backends: Vec<Arc<Backend>>,
    /// Round-robin index (atomic, lock-free).
    pub rr_index: AtomicUsize,
}

impl BackendPool {
    pub fn new(backends: Vec<Arc<Backend>>) -> Self {
        Self {
            backends,
            rr_index: AtomicUsize::new(0),
        }
    }

    /// Return only backends currently marked healthy.
    pub fn healthy_backends(&self) -> Vec<&Arc<Backend>> {
        self.backends
            .iter()
            .filter(|b| b.is_healthy())
            .collect()
    }

    /// Check if any backend is healthy.
    pub fn has_healthy_backend(&self) -> bool {
        self.backends.iter().any(|b| b.is_healthy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    fn test_addr(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    #[test]
    fn test_connection_guard_lifecycle() {
        let backend = Arc::new(Backend::new(0, test_addr(8080), 1));
        assert_eq!(backend.active_connections.load(Ordering::Relaxed), 0);

        let guard1 = backend.acquire();
        assert_eq!(backend.active_connections.load(Ordering::Relaxed), 1);

        let guard2 = backend.acquire();
        assert_eq!(backend.active_connections.load(Ordering::Relaxed), 2);

        drop(guard1);
        assert_eq!(backend.active_connections.load(Ordering::Relaxed), 1);

        drop(guard2);
        assert_eq!(backend.active_connections.load(Ordering::Relaxed), 0);

        assert_eq!(backend.total_requests.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn test_backend_pool_healthy_filtering() {
        let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
        let b2 = Arc::new(Backend::new(1, test_addr(8082), 1));
        let b3 = Arc::new(Backend::new(2, test_addr(8083), 1));

        b2.mark_unhealthy();

        let pool = BackendPool::new(vec![b1, b2, b3]);
        let healthy = pool.healthy_backends();

        assert_eq!(healthy.len(), 2);
        assert!(pool.has_healthy_backend());
    }

    #[test]
    fn test_backend_health_toggle() {
        let backend = Backend::new(0, test_addr(8080), 1);
        assert!(backend.is_healthy());

        backend.mark_unhealthy();
        assert!(!backend.is_healthy());

        backend.mark_healthy();
        assert!(backend.is_healthy());
    }
}
