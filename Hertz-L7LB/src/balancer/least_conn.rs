use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::backend::{Backend, BackendPool};
use crate::balancer::LoadBalancer;

/// Least Connections load balancer.
///
/// Selects the healthy backend with the fewest active connections.
/// Uses AtomicUsize reads — no locking required. O(n) scan is acceptable
/// because backend counts are typically < 100.
pub struct LeastConnections;

impl LoadBalancer for LeastConnections {
    fn select(
        &self,
        pool: &BackendPool,
        _client_ip: IpAddr,
    ) -> Option<Arc<Backend>> {
        pool.backends
            .iter()
            .filter(|b| b.is_healthy())
            .min_by_key(|b| b.active_connections.load(Ordering::Relaxed))
            .map(Arc::clone)
    }

    fn name(&self) -> &'static str {
        "least_conn"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

    fn test_addr(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    fn test_ip() -> IpAddr {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    }

    #[test]
    fn test_selects_least_loaded() {
        let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
        let b2 = Arc::new(Backend::new(1, test_addr(8082), 1));
        let b3 = Arc::new(Backend::new(2, test_addr(8083), 1));

        // Simulate: b1 has 10 connections, b2 has 5, b3 has 2
        b1.active_connections.store(10, Ordering::Relaxed);
        b2.active_connections.store(5, Ordering::Relaxed);
        b3.active_connections.store(2, Ordering::Relaxed);

        let pool = BackendPool::new(vec![b1, b2, b3]);
        let lc = LeastConnections;

        let selected = lc.select(&pool, test_ip()).unwrap();
        assert_eq!(selected.id, 2, "Should select backend with fewest connections");
    }

    #[test]
    fn test_skips_unhealthy() {
        let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
        let b2 = Arc::new(Backend::new(1, test_addr(8082), 1));

        // b1 has fewer connections but is unhealthy
        b1.active_connections.store(0, Ordering::Relaxed);
        b2.active_connections.store(10, Ordering::Relaxed);
        b1.mark_unhealthy();

        let pool = BackendPool::new(vec![b1, b2]);
        let lc = LeastConnections;

        let selected = lc.select(&pool, test_ip()).unwrap();
        assert_eq!(selected.id, 1, "Should skip unhealthy backend");
    }

    #[test]
    fn test_ties_select_first() {
        let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
        let b2 = Arc::new(Backend::new(1, test_addr(8082), 1));

        // Both have 0 connections — should select first
        let pool = BackendPool::new(vec![b1, b2]);
        let lc = LeastConnections;

        let selected = lc.select(&pool, test_ip()).unwrap();
        assert_eq!(selected.id, 0);
    }
}
