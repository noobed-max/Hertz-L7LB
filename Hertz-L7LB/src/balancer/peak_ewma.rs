use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::backend::{Backend, BackendPool};
use crate::balancer::LoadBalancer;

/// Peak EWMA (Exponentially Weighted Moving Average) load balancer.
///
/// This is the **recommended default** strategy from the architecture doc.
/// It combines latency and load into a single score:
///
///   score = ewma_latency × (active_connections + 1)
///
/// The backend with the lowest score is selected. This naturally routes
/// traffic away from slow or overloaded backends without explicit health
/// checks, and adapts in real-time to heterogeneous server capacities.
///
/// Used by production load balancers like Linkerd and Finagle.
pub struct PeakEwma;

impl LoadBalancer for PeakEwma {
    fn select(
        &self,
        pool: &BackendPool,
        _client_ip: IpAddr,
    ) -> Option<Arc<Backend>> {
        pool.backends
            .iter()
            .filter(|b| b.is_healthy())
            .min_by_key(|b| {
                let ema = b.response_time_ema.load(Ordering::Relaxed);
                let active = b.active_connections.load(Ordering::Relaxed) as u64;
                // Score = latency_ema × (active_connections + 1)
                // If EMA is 0 (no data yet), use 1 to avoid always picking unknown backends
                let latency = if ema == 0 { 1 } else { ema };
                latency.saturating_mul(active + 1)
            })
            .map(Arc::clone)
    }

    fn name(&self) -> &'static str {
        "peak_ewma"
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
    fn test_prefers_low_latency_low_load() {
        let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
        let b2 = Arc::new(Backend::new(1, test_addr(8082), 1));
        let b3 = Arc::new(Backend::new(2, test_addr(8083), 1));

        // b1: fast (100us EMA) but loaded (10 connections) → score = 100_000 × 11 = 1_100_000
        b1.response_time_ema.store(100_000, Ordering::Relaxed);
        b1.active_connections.store(10, Ordering::Relaxed);

        // b2: slow (500us EMA) but idle (0 connections) → score = 500_000 × 1 = 500_000
        b2.response_time_ema.store(500_000, Ordering::Relaxed);
        b2.active_connections.store(0, Ordering::Relaxed);

        // b3: medium (200us EMA) and light load (2 connections) → score = 200_000 × 3 = 600_000
        b3.response_time_ema.store(200_000, Ordering::Relaxed);
        b3.active_connections.store(2, Ordering::Relaxed);

        let pool = BackendPool::new(vec![b1, b2, b3]);
        let ewma = PeakEwma;

        let selected = ewma.select(&pool, test_ip()).unwrap();
        assert_eq!(selected.id, 1, "Should select b2 (lowest score: idle + medium latency)");
    }

    #[test]
    fn test_new_backends_get_traffic() {
        let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
        let b2 = Arc::new(Backend::new(1, test_addr(8082), 1));

        // b1 has established EMA
        b1.response_time_ema.store(100_000, Ordering::Relaxed);
        b1.active_connections.store(5, Ordering::Relaxed);

        // b2 is fresh (EMA = 0)
        // score = 1 × 1 = 1 (very low, gets picked first)

        let pool = BackendPool::new(vec![b1, b2]);
        let ewma = PeakEwma;

        let selected = ewma.select(&pool, test_ip()).unwrap();
        assert_eq!(selected.id, 1, "Fresh backends should get traffic to establish baseline");
    }

    #[test]
    fn test_naturally_avoids_overloaded() {
        let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
        let b2 = Arc::new(Backend::new(1, test_addr(8082), 1));

        // Both same latency, but b1 has way more connections
        b1.response_time_ema.store(100_000, Ordering::Relaxed);
        b1.active_connections.store(100, Ordering::Relaxed);

        b2.response_time_ema.store(100_000, Ordering::Relaxed);
        b2.active_connections.store(2, Ordering::Relaxed);

        let pool = BackendPool::new(vec![b1, b2]);
        let ewma = PeakEwma;

        let selected = ewma.select(&pool, test_ip()).unwrap();
        assert_eq!(selected.id, 1, "Should avoid overloaded backend");
    }
}
