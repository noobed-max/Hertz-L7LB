pub mod round_robin;
pub mod least_conn;
pub mod ip_hash;
pub mod peak_ewma;

use std::net::IpAddr;
use std::sync::Arc;

use crate::backend::{Backend, BackendPool};

/// Trait for load balancing strategies.
/// All implementations must be lock-free and allocation-free on the hot path.
pub trait LoadBalancer: Send + Sync {
    /// Select a backend from the pool for the given request context.
    /// Returns None if no healthy backend is available.
    fn select(
        &self,
        pool: &BackendPool,
        client_ip: IpAddr,
    ) -> Option<Arc<Backend>>;

    /// Name of this strategy (for logging/metrics).
    fn name(&self) -> &'static str;
}

/// Factory to create a LoadBalancer from a strategy name string.
pub fn create_balancer(strategy: &str) -> Box<dyn LoadBalancer> {
    match strategy {
        "round_robin" => Box::new(round_robin::RoundRobin),
        "least_conn" => Box::new(least_conn::LeastConnections),
        "ip_hash" => Box::new(ip_hash::IpHash),
        "peak_ewma" => Box::new(peak_ewma::PeakEwma),
        _ => Box::new(round_robin::RoundRobin), // fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_create_all_balancers() {
        let strategies = ["round_robin", "least_conn", "ip_hash", "peak_ewma", "unknown"];
        for s in &strategies {
            let b = create_balancer(s);
            assert!(!b.name().is_empty());
        }
    }
}
