pub mod token_bucket;

use std::net::IpAddr;

/// Rate limiter trait. Implementations must be lock-free on the hot path.
pub trait RateLimiter: Send + Sync {
    /// Check if a request from the given client IP is allowed.
    /// Returns `true` if allowed, `false` if rate-limited.
    fn check(&self, client_ip: IpAddr) -> bool;

    /// Name of this rate limiting strategy.
    fn name(&self) -> &'static str;
}

/// No-op rate limiter that always allows requests.
pub struct NoopRateLimiter;

impl RateLimiter for NoopRateLimiter {
    fn check(&self, _client_ip: IpAddr) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "none"
    }
}

/// Factory to create a rate limiter from config.
pub fn create_rate_limiter(
    strategy: &str,
    limit: u64,
    _window_secs: u64,
    burst: u32,
) -> Box<dyn RateLimiter> {
    match strategy {
        "token_bucket" => Box::new(token_bucket::TokenBucketLimiter::new(limit, burst)),
        "none" => Box::new(NoopRateLimiter),
        _ => {
            tracing::warn!(strategy, "Unknown rate limit strategy, using noop");
            Box::new(NoopRateLimiter)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_noop_always_allows() {
        let limiter = NoopRateLimiter;
        let ip: IpAddr = "192.168.1.1".parse().unwrap();
        for _ in 0..1000 {
            assert!(limiter.check(ip));
        }
    }

    #[test]
    fn test_factory_creates_all_types() {
        let noop = create_rate_limiter("none", 100, 60, 150);
        assert_eq!(noop.name(), "none");

        let tb = create_rate_limiter("token_bucket", 100, 60, 150);
        assert_eq!(tb.name(), "token_bucket");

        let unknown = create_rate_limiter("unknown", 100, 60, 150);
        assert_eq!(unknown.name(), "none");
    }
}
