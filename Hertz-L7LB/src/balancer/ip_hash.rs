use std::net::IpAddr;
use std::sync::Arc;

use ahash::AHasher;
use std::hash::{Hash, Hasher};

use crate::backend::{Backend, BackendPool};
use crate::balancer::LoadBalancer;

/// IP Hash load balancer for soft session affinity.
///
/// Hashes the client IP address using AHash (non-cryptographic, extremely fast)
/// and maps to a backend index. This ensures the same client consistently
/// hits the same backend, enabling sticky sessions without a session table.
pub struct IpHash;

impl LoadBalancer for IpHash {
    fn select(
        &self,
        pool: &BackendPool,
        client_ip: IpAddr,
    ) -> Option<Arc<Backend>> {
        let healthy: Vec<&Arc<Backend>> = pool
            .backends
            .iter()
            .filter(|b| b.is_healthy())
            .collect();

        if healthy.is_empty() {
            return None;
        }

        // AHash: ~2ns per hash, no allocation, excellent distribution
        let mut hasher = AHasher::default();
        client_ip.hash(&mut hasher);
        let hash = hasher.finish();

        let idx = (hash as usize) % healthy.len();
        Some(Arc::clone(healthy[idx]))
    }

    fn name(&self) -> &'static str {
        "ip_hash"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

    fn test_addr(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    #[test]
    fn test_same_ip_same_backend() {
        let backends = vec![
            Arc::new(Backend::new(0, test_addr(8081), 1)),
            Arc::new(Backend::new(1, test_addr(8082), 1)),
            Arc::new(Backend::new(2, test_addr(8083), 1)),
        ];
        let pool = BackendPool::new(backends);
        let ip_hash = IpHash;

        let client = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 100));

        // Same IP should always map to the same backend
        let first = ip_hash.select(&pool, client).unwrap();
        for _ in 0..100 {
            let selected = ip_hash.select(&pool, client).unwrap();
            assert_eq!(selected.id, first.id, "Same IP must always select same backend");
        }
    }

    #[test]
    fn test_different_ips_distribute() {
        let backends = vec![
            Arc::new(Backend::new(0, test_addr(8081), 1)),
            Arc::new(Backend::new(1, test_addr(8082), 1)),
            Arc::new(Backend::new(2, test_addr(8083), 1)),
        ];
        let pool = BackendPool::new(backends);
        let ip_hash = IpHash;

        let mut seen = std::collections::HashSet::new();
        // 100 different IPs should hit more than 1 backend
        for i in 0..100u8 {
            let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, i));
            let b = ip_hash.select(&pool, ip).unwrap();
            seen.insert(b.id);
        }

        assert!(seen.len() > 1, "Different IPs should distribute across backends");
    }

    #[test]
    fn test_rehash_on_backend_removal() {
        let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
        let b2 = Arc::new(Backend::new(1, test_addr(8082), 1));
        let b3 = Arc::new(Backend::new(2, test_addr(8083), 1));

        let pool = BackendPool::new(vec![b1, b2.clone(), b3]);
        let ip_hash = IpHash;
        let client = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));

        let before = ip_hash.select(&pool, client).unwrap();

        // Mark one backend unhealthy
        b2.mark_unhealthy();

        let after = ip_hash.select(&pool, client).unwrap();
        // The backend may change (rehash), but it must be healthy
        assert!(after.is_healthy());
    }
}
