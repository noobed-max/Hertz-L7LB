//! Process startup and shutdown: configuration, telemetry, shared state, data-plane engine.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use tracing::error;
use tracing::info;
use tracing::warn;

use crate::config;
use crate::config::watcher::ConfigWatcher;
use crate::config::Config;
use crate::config::Engine;
use crate::health::HealthChecker;
use crate::proxy::ProxyHandler;
use crate::runtime;
use crate::state::StateHandle;
use crate::telemetry;

/// Runs the load balancer until SIGINT or SIGTERM.
///
/// Must be called from a Tokio runtime: it hosts the control plane (health checks, Prometheus
/// endpoint, trace export). The data plane runs on dedicated pinned worker threads.
pub async fn run(config_path: PathBuf) -> anyhow::Result<()> {
    let config = config::load_config(&config_path)
        .with_context(|| format!("failed to load config from {}", config_path.display()))?;
    telemetry::init_telemetry(&config.telemetry);

    match runtime::raise_fd_limit() {
        Ok(limit) => info!(limit, "Open-file limit"),
        Err(e) => warn!(error = %e, "Could not raise the open-file limit"),
    }

    // Install the metrics recorder before any metric handle is registered.
    if config.telemetry.prometheus_enabled {
        let admin_addr = config
            .server
            .admin_addr
            .unwrap_or_else(|| ([0, 0, 0, 0], 9090).into());
        telemetry::metrics::init_prometheus_metrics(admin_addr);
    }

    let state = Arc::new(StateHandle::new(&config));
    let health_checker = HealthChecker::new(config.health_check.clone());
    let breakers = health_checker.circuit_breakers();
    health_checker.spawn_health_checks(Arc::clone(&state));

    let reload_target = Arc::clone(&state);
    let _watcher = ConfigWatcher::new(config_path.clone(), move |new_config| {
        reload_target.reload(&new_config);
    })
    .map_err(|e| warn!(error = %e, "Config watcher failed to start; hot reload disabled"))
    .ok();

    let workers = config.server.workers.unwrap_or_else(num_cpus::get);
    let engine = start_data_plane(&config, workers, Arc::clone(&state), breakers);
    info!(
        engine,
        workers,
        listen_addr = %config.server.listen_addr,
        routes = config.routes.len(),
        "Hertz-L7LB is ready"
    );

    wait_for_shutdown().await;
    telemetry::shutdown_telemetry();
    info!("Hertz-L7LB shut down");
    Ok(())
}

/// Starts the configured engine (falling back to epoll if io_uring is unavailable) and returns
/// the name of the engine that is running.
fn start_data_plane(
    config: &Config,
    workers: usize,
    state: Arc<StateHandle>,
    breakers: Arc<crate::health::circuit_breaker::CircuitBreakerManager>,
) -> &'static str {
    if config.server.engine == Engine::IoUring {
        match start_uring(config, workers, Arc::clone(&state), Arc::clone(&breakers)) {
            Ok(()) => return "io_uring",
            Err(e) => {
                warn!(error = %e, "io_uring is unavailable; falling back to the epoll engine")
            }
        }
    }
    let handler = Arc::new(ProxyHandler::new(state, breakers));
    runtime::spawn_worker_threads(
        config.server.listen_addr,
        workers,
        move |worker_id, listener| {
            crate::proxy::serve_epoll_worker(worker_id, listener, Arc::clone(&handler))
        },
    );
    "epoll"
}

#[cfg(target_os = "linux")]
fn start_uring(
    config: &Config,
    workers: usize,
    state: Arc<StateHandle>,
    breakers: Arc<crate::health::circuit_breaker::CircuitBreakerManager>,
) -> std::io::Result<()> {
    use crate::uring;

    uring::probe()?;
    let shared = Arc::new(uring::SharedContext {
        state,
        breakers,
        timeouts: uring::Timeouts::from_config(&config.server),
        max_idle_upstream: config.server.max_idle_upstream_per_backend,
        max_upstream: config.server.max_upstream_per_backend,
    });
    let addr = config.server.listen_addr;
    runtime::spawn_pinned_threads(workers, move |worker_id| {
        let listener = match runtime::create_reuseport_listener(addr) {
            Ok(listener) => listener,
            Err(e) => {
                error!(worker_id, error = %e, "Failed to create listener");
                return;
            }
        };
        if let Err(e) = uring::run_worker(worker_id, listener, Arc::clone(&shared)) {
            error!(worker_id, error = %e, "io_uring worker stopped");
        }
    });
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn start_uring(
    _config: &Config,
    _workers: usize,
    _state: Arc<StateHandle>,
    _breakers: Arc<crate::health::circuit_breaker::CircuitBreakerManager>,
) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "io_uring requires Linux",
    ))
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::SignalKind;

        let mut term = match tokio::signal::unix::signal(SignalKind::terminate()) {
            Ok(term) => term,
            Err(e) => {
                warn!(error = %e, "Cannot listen for SIGTERM; only Ctrl-C stops the process");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    info!("Shutdown signal received");
}
