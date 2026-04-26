use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::backend::{Backend, BackendPool};
use crate::balancer::LoadBalancer;

/// Lock-free Round-Robin load balancer.
///
/// Uses `AtomicUsize::fetch_add` — a single atomic instruction per selection.
/// Skips unhealthy backends by scanning forward.
pub struct RoundRobin;

impl LoadBalancer for RoundRobin {
    fn select(
        &self,
        pool: &BackendPool,
        _client_ip: IpAddr,
    ) -> Option<Arc<Backend>> {
        let backends = &pool.backends;
        let len = backends.len();
        if len == 0 {
            return None;
        }

        // Atomically increment and wrap. This is a single CPU instruction (LOCK XADD).
        let start = pool.rr_index.fetch_add(1, Ordering::Relaxed);

        // Scan up to `len` positions to find a healthy backend
        for i in 0..len {
            let idx = (start + i) % len;
            let backend = &backends[idx];
            if backend.is_healthy() {
                return Some(Arc::clone(backend));
            }
        }

        None // All backends unhealthy
    }

    fn name(&self) -> &'static str {
        "round_robin"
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
    fn test_round_robin_distributes_evenly() {
        let backends = vec![
            Arc::new(Backend::new(0, test_addr(8081), 1)),
            Arc::new(Backend::new(1, test_addr(8082), 1)),
            Arc::new(Backend::new(2, test_addr(8083), 1)),
        ];
        let pool = BackendPool::new(backends);
        let rr = RoundRobin;

        let mut counts = [0u32; 3];
        for _ in 0..300 {
            let b = rr.select(&pool, test_ip()).unwrap();
            counts[b.id] += 1;
        }

        // Each backend should get exactly 100 requests
        assert_eq!(counts[0], 100);
        assert_eq!(counts[1], 100);
        assert_eq!(counts[2], 100);
    }

    #[test]
    fn test_round_robin_skips_unhealthy() {
        let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
        let b2 = Arc::new(Backend::new(1, test_addr(8082), 1));
        let b3 = Arc::new(Backend::new(2, test_addr(8083), 1));

        b2.mark_unhealthy(); // middle backend is down

        let pool = BackendPool::new(vec![b1, b2, b3]);
        let rr = RoundRobin;

        for _ in 0..100 {
            let selected = rr.select(&pool, test_ip()).unwrap();
            assert_ne!(selected.id, 1, "Should never select unhealthy backend");
        }
    }

    #[test]
    fn test_round_robin_all_unhealthy() {
        let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
        b1.mark_unhealthy();
        let pool = BackendPool::new(vec![b1]);
        let rr = RoundRobin;

        assert!(rr.select(&pool, test_ip()).is_none());
    }

    #[test]
    fn test_round_robin_empty_pool() {
        let pool = BackendPool::new(vec![]);
        let rr = RoundRobin;
        assert!(rr.select(&pool, test_ip()).is_none());
    }
}
