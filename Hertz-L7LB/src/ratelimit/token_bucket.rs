use std::net::IpAddr;
use std::num::NonZeroU32;
use std::sync::Arc;

use governor::{
    clock::DefaultClock,
    state::keyed::DashMapStateStore,
    Quota, RateLimiter as GovRateLimiter,
};

use crate::ratelimit::RateLimiter;

/// Token bucket rate limiter using the `governor` crate (GCRA algorithm).
///
/// Uses DashMap internally for lock-free concurrent access.
/// Each client IP gets its own token bucket that refills over time.
///
/// Performance: ~50ns per check (DashMap shard lookup + atomic CAS).
pub struct TokenBucketLimiter {
    limiter: Arc<GovRateLimiter<IpAddr, DashMapStateStore<IpAddr>, DefaultClock>>,
}

impl TokenBucketLimiter {
    /// Create a new token bucket limiter.
    ///
    /// - `requests_per_window`: Maximum sustained requests per second.
    /// - `burst`: Maximum burst capacity (tokens).
    pub fn new(requests_per_second: u64, burst: u32) -> Self {
        let rps = NonZeroU32::new(requests_per_second as u32).unwrap_or(NonZeroU32::new(1).unwrap());
        let burst_size = NonZeroU32::new(burst).unwrap_or(NonZeroU32::new(1).unwrap());

        let quota = Quota::per_second(rps).allow_burst(burst_size);
        let limiter = GovRateLimiter::dashmap(quota);

        Self {
            limiter: Arc::new(limiter),
        }
    }
}

impl RateLimiter for TokenBucketLimiter {
    fn check(&self, client_ip: IpAddr) -> bool {
        self.limiter.check_key(&client_ip).is_ok()
    }

    fn name(&self) -> &'static str {
        "token_bucket"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn test_allows_within_limit() {
        // 10 requests per second, burst of 10
        let limiter = TokenBucketLimiter::new(10, 10);
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));

        // First 10 requests should be allowed (burst capacity)
        for i in 0..10 {
            assert!(limiter.check(ip), "Request {} should be allowed", i);
        }
    }

    #[test]
    fn test_blocks_over_limit() {
        // 5 requests per second, burst of 5
        let limiter = TokenBucketLimiter::new(5, 5);
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));

        // Exhaust burst capacity
        for _ in 0..5 {
            limiter.check(ip);
        }

        // Next request should be blocked (no tokens left)
        assert!(!limiter.check(ip), "Should be rate limited after burst");
    }

    #[test]
    fn test_different_ips_independent() {
        // 2 requests per second, burst of 2
        let limiter = TokenBucketLimiter::new(2, 2);
        let ip1 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let ip2 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

        // Exhaust ip1's bucket
        for _ in 0..2 {
            limiter.check(ip1);
        }
        assert!(!limiter.check(ip1), "IP1 should be limited");

        // IP2 should still have tokens
        assert!(limiter.check(ip2), "IP2 should not be affected by IP1's limit");
    }

    #[test]
    fn test_rate_limiter_trait() {
        let limiter: Box<dyn RateLimiter> = Box::new(TokenBucketLimiter::new(100, 150));
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        assert!(limiter.check(ip));
        assert_eq!(limiter.name(), "token_bucket");
    }
}
