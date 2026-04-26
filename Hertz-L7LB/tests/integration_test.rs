//! Integration tests for Hertz-L7LB
//!
//! These tests verify the load balancer components work together correctly.

#[cfg(test)]
mod config_tests {

    #[test]
    fn test_full_config_roundtrip() {
        let toml_str = r#"
[server]
listen_addr = "0.0.0.0:3000"
workers = 4
admin_addr = "0.0.0.0:9090"

[[routes]]
name = "api-v2"
expression = "path:/api/v2 AND method:GET"
strategy = "peak_ewma"

[[routes.backends]]
addr = "127.0.0.1:8081"
weight = 2

[[routes.backends]]
addr = "127.0.0.1:8082"
weight = 1

[[routes]]
name = "api-v1"
path_prefix = "/api/v1"
strategy = "round_robin"

[[routes.backends]]
addr = "127.0.0.1:8083"

[[routes]]
name = "uploads"
expression = "method:POST AND path:/upload"
strategy = "least_conn"

[[routes.backends]]
addr = "127.0.0.1:8084"

[[routes]]
name = "default"
path_prefix = "/"
strategy = "round_robin"

[[routes.backends]]
addr = "127.0.0.1:8080"

[health_check]
interval_secs = 5
timeout_ms = 2000
failure_threshold = 3
path = "/health"

[rate_limit]
strategy = "token_bucket"
limit = 100
window_secs = 60
burst = 150

[telemetry]
otel_enabled = false
prometheus_enabled = true
sample_rate = 0.1
"#;

        let config: hertz_l7lb::config::Config = toml::from_str(toml_str).unwrap();

        assert_eq!(config.routes.len(), 4);
        assert_eq!(config.routes[0].name, "api-v2");
        assert_eq!(config.routes[0].strategy, "peak_ewma");
        assert_eq!(config.routes[0].backends.len(), 2);
        assert_eq!(config.routes[0].backends[0].weight, 2);

        assert_eq!(config.health_check.interval_secs, 5);
        assert_eq!(config.rate_limit.strategy, "token_bucket");
        assert_eq!(config.rate_limit.burst, 150);
    }
}

#[cfg(test)]
mod balancer_integration_tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};

    fn test_addr(port: u16) -> SocketAddr {
        SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
    }

    #[test]
    fn test_all_strategies_with_mixed_health() {
        use hertz_l7lb::backend::{Backend, BackendPool};
        use hertz_l7lb::balancer::{self, LoadBalancer};

        let strategies = ["round_robin", "least_conn", "ip_hash", "peak_ewma"];

        for strategy_name in &strategies {
            let b1 = Arc::new(Backend::new(0, test_addr(8081), 1));
            let b2 = Arc::new(Backend::new(1, test_addr(8082), 1));
            let b3 = Arc::new(Backend::new(2, test_addr(8083), 1));

            // Set some EMA data for peak_ewma
            b1.response_time_ema.store(100_000, Ordering::Relaxed);
            b2.response_time_ema.store(200_000, Ordering::Relaxed);
            b3.response_time_ema.store(50_000, Ordering::Relaxed);

            // Mark b2 as unhealthy
            b2.mark_unhealthy();

            let pool = BackendPool::new(vec![b1, b2, b3]);
            let balancer = balancer::create_balancer(strategy_name);

            let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));

            // Every strategy should return a healthy backend
            for _ in 0..100 {
                let selected = balancer.select(&pool, ip);
                assert!(
                    selected.is_some(),
                    "{}: Should find a healthy backend",
                    strategy_name
                );
                let selected = selected.unwrap();
                assert!(
                    selected.is_healthy(),
                    "{}: Should never select unhealthy backend (selected id={})",
                    strategy_name,
                    selected.id
                );
                assert_ne!(
                    selected.id, 1,
                    "{}: Should not select backend 1 (unhealthy)",
                    strategy_name
                );
            }
        }
    }

    #[test]
    fn test_concurrent_round_robin() {
        use hertz_l7lb::backend::{Backend, BackendPool};
        use hertz_l7lb::balancer::round_robin::RoundRobin;
        use hertz_l7lb::balancer::LoadBalancer;
        use std::thread;

        let backends = vec![
            Arc::new(Backend::new(0, test_addr(8081), 1)),
            Arc::new(Backend::new(1, test_addr(8082), 1)),
        ];
        let pool = Arc::new(BackendPool::new(backends));
        let rr = Arc::new(RoundRobin);

        let mut handles = vec![];
        let total_requests = 10_000;
        let num_threads = 4;
        let per_thread = total_requests / num_threads;

        for _ in 0..num_threads {
            let pool = Arc::clone(&pool);
            let rr = Arc::clone(&rr);
            handles.push(thread::spawn(move || {
                let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
                for _ in 0..per_thread {
                    let _ = rr.select(&pool, ip);
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }

        // Total requests should equal what we sent (via atomic counter)
        let idx = pool.rr_index.load(Ordering::Relaxed);
        assert_eq!(idx, total_requests as usize);
    }
}

#[cfg(test)]
mod circuit_breaker_integration_tests {
    use hertz_l7lb::health::circuit_breaker::{CircuitBreakerManager, CircuitState};
    use std::time::Duration;
    use std::thread::sleep;

    #[test]
    fn test_full_circuit_breaker_lifecycle() {
        let mgr = CircuitBreakerManager::with_open_duration(Duration::from_millis(50));

        // 1. Start closed
        assert_eq!(mgr.state(0), CircuitState::Closed);
        assert!(mgr.allow_request(0));

        // 2. Record successes — stays closed
        for _ in 0..10 {
            mgr.record_success(0);
        }
        assert_eq!(mgr.state(0), CircuitState::Closed);

        // 3. Record failures — opens after threshold
        for i in 0..5 {
            let count = mgr.record_failure(0, 5);
            if i < 4 {
                assert_eq!(mgr.state(0), CircuitState::Closed);
            }
        }
        assert_eq!(mgr.state(0), CircuitState::Open);
        assert!(!mgr.allow_request(0));

        // 4. Wait for open_duration → half-open
        sleep(Duration::from_millis(60));
        assert_eq!(mgr.state(0), CircuitState::HalfOpen);
        assert!(mgr.allow_request(0)); // probe allowed

        // 5. Record success → closed again
        mgr.record_success(0);
        assert_eq!(mgr.state(0), CircuitState::Closed);
        assert!(mgr.allow_request(0));
    }

    #[test]
    fn test_multiple_backends_independent() {
        let mgr = CircuitBreakerManager::with_open_duration(Duration::from_secs(30));

        // Trip backend 0
        for _ in 0..5 {
            mgr.record_failure(0, 5);
        }
        assert!(!mgr.allow_request(0));

        // Backend 1 should be unaffected
        assert!(mgr.allow_request(1));
        mgr.record_success(1);
        assert_eq!(mgr.state(1), CircuitState::Closed);
    }
}

#[cfg(test)]
mod expression_integration_tests {
    use hertz_l7lb::router::expression::compile_expression;
    use hertz_l7lb::core::RequestContext;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::Instant;

    fn make_ctx<'a>(
        method: &'a str,
        path: &'a str,
        headers: &'a hyper::HeaderMap,
    ) -> RequestContext<'a> {
        RequestContext {
            method,
            path,
            headers,
            client_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            request_id: uuid::Uuid::new_v4(),
            start_time: Instant::now(),
        }
    }

    #[test]
    fn test_realistic_routing_rules() {
        // Rule: Route POST/PUT requests to /api/v2 with X-Region: eu
        let expr = compile_expression(
            "(method:POST OR method:PUT) AND path:/api/v2 AND header:X-Region == eu"
        ).unwrap();

        // Match: POST /api/v2/users with X-Region: eu
        let mut headers = hyper::HeaderMap::new();
        headers.insert("X-Region", "eu".parse().unwrap());
        let ctx = make_ctx("POST", "/api/v2/users", &headers);
        assert!(expr.evaluate(&ctx));

        // No match: GET request
        let ctx = make_ctx("GET", "/api/v2/users", &headers);
        assert!(!expr.evaluate(&ctx));

        // No match: wrong region
        let mut headers2 = hyper::HeaderMap::new();
        headers2.insert("X-Region", "us".parse().unwrap());
        let ctx = make_ctx("POST", "/api/v2/users", &headers2);
        assert!(!expr.evaluate(&ctx));

        // No match: wrong path
        let ctx = make_ctx("POST", "/api/v1/users", &headers);
        assert!(!expr.evaluate(&ctx));

        // Match: PUT is also allowed
        let ctx = make_ctx("PUT", "/api/v2/users", &headers);
        assert!(expr.evaluate(&ctx));
    }

    #[test]
    fn test_health_endpoint_bypass() {
        // Rule: Match /health OR /ready endpoints (regardless of method)
        let expr = compile_expression("path:/health OR path:/ready").unwrap();
        let headers = hyper::HeaderMap::new();

        assert!(expr.evaluate(&make_ctx("GET", "/health", &headers)));
        assert!(expr.evaluate(&make_ctx("HEAD", "/ready", &headers)));
        assert!(!expr.evaluate(&make_ctx("GET", "/api/users", &headers)));
    }

    #[test]
    fn test_negative_routing() {
        // Rule: Route everything except DELETE requests
        let expr = compile_expression("NOT method:DELETE").unwrap();
        let headers = hyper::HeaderMap::new();

        assert!(expr.evaluate(&make_ctx("GET", "/api", &headers)));
        assert!(expr.evaluate(&make_ctx("POST", "/api", &headers)));
        assert!(!expr.evaluate(&make_ctx("DELETE", "/api", &headers)));
    }
}

#[cfg(test)]
mod rate_limit_integration_tests {
    use hertz_l7lb::ratelimit::{create_rate_limiter, RateLimiter};
    use std::net::{IpAddr, Ipv4Addr};

    #[test]
    fn test_rate_limiter_under_load() {
        let limiter = create_rate_limiter("token_bucket", 5, 60, 5);
        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));

        let mut allowed = 0;
        let mut blocked = 0;

        for _ in 0..20 {
            if limiter.check(ip) {
                allowed += 1;
            } else {
                blocked += 1;
            }
        }

        // With burst=5, first 5 should be allowed, rest blocked
        assert_eq!(allowed, 5, "Should allow exactly burst capacity");
        assert_eq!(blocked, 15, "Should block the rest");
    }

    #[test]
    fn test_rate_limiter_per_ip_isolation() {
        let limiter = create_rate_limiter("token_bucket", 3, 60, 3);

        let ip1 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        let ip2 = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

        // Exhaust ip1's tokens
        for _ in 0..3 {
            limiter.check(ip1);
        }
        assert!(!limiter.check(ip1), "IP1 should be rate limited");

        // IP2 should be independent
        assert!(limiter.check(ip2), "IP2 should not be affected");
    }
}
