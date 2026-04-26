mod backend;
mod balancer;
mod config;
mod core;
mod health;
mod proxy;
mod ratelimit;
mod router;
mod runtime;
mod telemetry;

use std::path::PathBuf;
use std::sync::Arc;

use arc_swap::ArcSwap;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::signal;
use tracing::{error, info, warn};

use crate::backend::{Backend, BackendPool};
use crate::balancer::create_balancer;
use crate::config::{load_config, Config};
use crate::config::watcher::ConfigWatcher;
use crate::health::HealthChecker;

use crate::proxy::ProxyHandler;
use crate::ratelimit::{create_rate_limiter, RateLimiter};
use crate::router::{Route, RouteTable};
use crate::router::expression::compile_expression;
use crate::router::matcher::RouteMatcher;

// Use mimalloc as the global allocator for better performance
// under high-concurrency network workloads (less fragmentation,
// better thread-local caching than jemalloc).
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // --- 1. Load Configuration ---
    let config_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("config.toml"));

    let config = match load_config(&config_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("❌ Failed to load config from {:?}: {}", config_path, e);
            std::process::exit(1);
        }
    };

    // --- 2. Initialize Telemetry ---
    telemetry::init_telemetry(&config.telemetry);

    info!(
        config_path = %config_path.display(),
        listen_addr = %config.server.listen_addr,
        routes = config.routes.len(),
        rate_limit = %config.rate_limit.strategy,
        "Hertz-L7LB starting"
    );

    // --- 3. Build Route Table ---
    let (route_table, all_pools) = build_route_table(&config);
    let route_table = Arc::new(route_table);

    // --- 4. Initialize Rate Limiter ---
    let rate_limiter: Arc<dyn RateLimiter> = Arc::from(create_rate_limiter(
        &config.rate_limit.strategy,
        config.rate_limit.limit,
        config.rate_limit.window_secs,
        config.rate_limit.burst,
    ));

    // --- 5. Initialize Health Checker + Circuit Breakers ---
    let health_checker = HealthChecker::new(config.health_check.clone());
    let circuit_breakers = health_checker.circuit_breakers();
    health_checker.spawn_health_checks(all_pools);

    // --- 6. Initialize Prometheus Metrics ---
    if config.telemetry.prometheus_enabled {
        let admin_addr = config.server.admin_addr
            .unwrap_or_else(|| "0.0.0.0:9090".parse().unwrap());
        telemetry::metrics::init_prometheus_metrics(admin_addr);
    }

    // --- 7. Start Config Hot-Reload Watcher ---
    let config_holder = Arc::new(ArcSwap::from_pointee(config.clone()));
    let _config_watcher = ConfigWatcher::new(
        config_path.clone(),
        Arc::clone(&config_holder),
    ).map_err(|e| {
        warn!(error = %e, "Config watcher failed to start, hot-reload disabled");
    }).ok();

    // --- 8. Create Proxy Handler ---
    let proxy_handler = Arc::new(ProxyHandler::new(
        route_table,
        rate_limiter,
        circuit_breakers,
    ));

    // --- 9. Start Accepting Connections ---
    let listen_addr = config.server.listen_addr;
    let num_workers = config.server.workers.unwrap_or_else(num_cpus::get);

    info!(
        workers = num_workers,
        listen_addr = %listen_addr,
        "Starting worker threads with SO_REUSEPORT"
    );

    // Spawn worker threads (thread-per-core with SO_REUSEPORT)
    let _handles = runtime::spawn_worker_threads(
        listen_addr,
        num_workers,
        move |worker_id, listener| {
            let handler = Arc::clone(&proxy_handler);
            run_accept_loop(worker_id, listener, handler)
        },
    );

    info!(
        "🚀 Hertz-L7LB is ready. {} workers accepting on {}",
        num_workers, listen_addr
    );

    // --- 10. Wait for Shutdown Signal ---
    match signal::ctrl_c().await {
        Ok(()) => {
            info!("Received shutdown signal, draining connections...");
        }
        Err(e) => {
            error!(error = %e, "Failed to listen for shutdown signal");
        }
    }

    // Graceful shutdown: flush telemetry
    telemetry::shutdown_telemetry();
    info!("Hertz-L7LB shut down gracefully");

    Ok(())
}

/// Build the route table from configuration.
fn build_route_table(config: &Config) -> (RouteTable, Vec<Arc<BackendPool>>) {
    let mut routes = Vec::new();
    let mut all_pools = Vec::new();

    for (idx, route_config) in config.routes.iter().enumerate() {
        // Build backends
        let backends: Vec<Arc<Backend>> = route_config
            .backends
            .iter()
            .enumerate()
            .map(|(bid, bc)| {
                Arc::new(Backend::new(
                    idx * 1000 + bid, // unique ID across all routes
                    bc.addr,
                    bc.weight,
                ))
            })
            .collect();

        let pool = Arc::new(BackendPool::new(backends));
        all_pools.push(Arc::clone(&pool));

        // Build matcher
        let matcher = if let Some(expr) = &route_config.expression {
            match compile_expression(expr) {
                Ok(compiled) => RouteMatcher::Expression(compiled),
                Err(e) => {
                    warn!(
                        route = %route_config.name,
                        error = %e,
                        "Failed to compile expression, using path prefix fallback"
                    );
                    route_config
                        .path_prefix
                        .as_ref()
                        .map(|p| RouteMatcher::PathPrefix(p.clone()))
                        .unwrap_or(RouteMatcher::CatchAll)
                }
            }
        } else if let Some(prefix) = &route_config.path_prefix {
            RouteMatcher::PathPrefix(prefix.clone())
        } else {
            RouteMatcher::CatchAll
        };

        // Build balancer
        let balancer = create_balancer(&route_config.strategy);

        info!(
            route = %route_config.name,
            strategy = %route_config.strategy,
            backends = route_config.backends.len(),
            "Route configured"
        );

        routes.push(Route {
            name: route_config.name.clone(),
            matcher,
            pool,
            balancer,
        });
    }

    (RouteTable::new(routes), all_pools)
}

/// Run the accept loop for a single worker thread.
///
/// This is an async function driven by the per-thread Tokio runtime
/// created in `spawn_worker_threads`. It runs forever, accepting
/// connections and spawning handler tasks.
async fn run_accept_loop(
    worker_id: usize,
    listener: TcpListener,
    handler: Arc<ProxyHandler>,
) {
    loop {
        match listener.accept().await {
            Ok((stream, remote_addr)) => {
                let handler = Arc::clone(&handler);
                let client_ip = remote_addr.ip();

                tokio::task::spawn(async move {
                    let io = TokioIo::new(stream);

                    if let Err(e) = http1::Builder::new()
                        .serve_connection(
                            io,
                            service_fn(move |req| {
                                let h = handler.clone();
                                async move { h.handle_request(req, client_ip).await }
                            }),
                        )
                        .await
                    {
                        // Don't log connection resets (common for health probes)
                        if !e.to_string().contains("connection reset") {
                            error!(
                                error = %e,
                                remote_addr = %remote_addr,
                                worker_id,
                                "Connection error"
                            );
                        }
                    }
                });
            }
            Err(e) => {
                error!(error = %e, worker_id, "Failed to accept connection");
            }
        }
    }
}