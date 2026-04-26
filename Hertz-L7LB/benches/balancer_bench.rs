use criterion::{black_box, criterion_group, criterion_main, Criterion, BenchmarkId};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};

use hertz_l7lb::backend::{Backend, BackendPool};
use hertz_l7lb::balancer::{self, LoadBalancer};
use hertz_l7lb::router::expression::compile_expression;
use hertz_l7lb::core::RequestContext;
use hertz_l7lb::ratelimit::{create_rate_limiter, RateLimiter};

fn test_addr(port: u16) -> SocketAddr {
    SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
}

fn make_pool(n: usize) -> BackendPool {
    let backends: Vec<Arc<Backend>> = (0..n)
        .map(|i| {
            let b = Arc::new(Backend::new(i, test_addr(8080 + i as u16), 1));
            b.response_time_ema.store(100_000 + (i as u64 * 10_000), Ordering::Relaxed);
            b.active_connections.store(i, Ordering::Relaxed);
            b
        })
        .collect();
    BackendPool::new(backends)
}

/// Benchmark load balancer selection across all strategies.
fn bench_balancer_selection(c: &mut Criterion) {
    let strategies = ["round_robin", "least_conn", "ip_hash", "peak_ewma"];
    let pool_sizes = [3, 10, 50];

    let mut group = c.benchmark_group("balancer_selection");

    for strategy_name in &strategies {
        for &pool_size in &pool_sizes {
            let pool = make_pool(pool_size);
            let balancer = balancer::create_balancer(strategy_name);
            let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));

            group.bench_with_input(
                BenchmarkId::new(*strategy_name, pool_size),
                &pool_size,
                |b, _| {
                    b.iter(|| {
                        black_box(balancer.select(&pool, ip));
                    });
                },
            );
        }
    }

    group.finish();
}

/// Benchmark expression evaluation.
fn bench_expression_evaluation(c: &mut Criterion) {
    let mut group = c.benchmark_group("expression_evaluation");

    let expressions = vec![
        ("simple_path", "path:/api"),
        ("method_and_path", "method:POST AND path:/upload"),
        ("complex_or", "(method:POST OR method:PUT) AND path:/api/v2 AND header:X-Region == eu"),
        ("regex_path", r"path_regex:^/users/\d+$"),
        ("nested_boolean", "(path:/api AND method:GET) OR (path:/health OR path:/ready)"),
    ];

    let mut headers = hyper::HeaderMap::new();
    headers.insert("X-Region", "eu".parse().unwrap());

    for (name, expr_str) in &expressions {
        let expr = compile_expression(expr_str).unwrap();

        group.bench_function(*name, |b| {
            let ctx = RequestContext {
                method: "POST",
                path: "/api/v2/users/123",
                headers: &headers,
                client_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
                request_id: uuid::Uuid::new_v4(),
                start_time: std::time::Instant::now(),
            };

            b.iter(|| {
                black_box(expr.evaluate(&ctx));
            });
        });
    }

    group.finish();
}

/// Benchmark rate limiter check.
fn bench_rate_limiter(c: &mut Criterion) {
    let mut group = c.benchmark_group("rate_limiter");

    let limiter = create_rate_limiter("token_bucket", 100_000, 60, 100_000);

    group.bench_function("token_bucket_check", |b| {
        let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1));
        b.iter(|| {
            black_box(limiter.check(ip));
        });
    });

    // Benchmark with many different IPs (simulates DashMap shard distribution)
    group.bench_function("token_bucket_many_ips", |b| {
        let mut counter: u32 = 0;
        b.iter(|| {
            counter = counter.wrapping_add(1);
            let ip = IpAddr::V4(Ipv4Addr::from(counter));
            black_box(limiter.check(ip));
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_balancer_selection,
    bench_expression_evaluation,
    bench_rate_limiter
);
criterion_main!(benches);
