pub mod circuit_breaker;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use tokio::time;
use tracing::{debug, info, warn};

use crate::backend::Backend;
use crate::config::HealthCheckConfig;
use crate::health::circuit_breaker::CircuitBreakerManager;
use crate::state::StateHandle;

/// Passive + Active health checker.
///
/// Runs a background task that periodically probes each backend.
/// Updates `Backend::healthy` atomically — no locks on the request path.
pub struct HealthChecker {
    config: HealthCheckConfig,
    circuit_breakers: Arc<CircuitBreakerManager>,
}

impl HealthChecker {
    pub fn new(config: HealthCheckConfig) -> Self {
        Self {
            config,
            circuit_breakers: Arc::new(CircuitBreakerManager::new()),
        }
    }

    pub fn circuit_breakers(&self) -> Arc<CircuitBreakerManager> {
        Arc::clone(&self.circuit_breakers)
    }

    /// Spawns the background health-check loop.
    ///
    /// Each round reads the backend list and the health-check settings from the current
    /// runtime state, so backends added or removed by a hot reload are picked up automatically.
    pub fn spawn_health_checks(&self, state: Arc<StateHandle>) {
        let cb_manager = Arc::clone(&self.circuit_breakers);
        info!(
            interval_secs = self.config.interval_secs,
            timeout_ms = self.config.timeout_ms,
            threshold = self.config.failure_threshold,
            "Health checker started"
        );

        tokio::spawn(async move {
            loop {
                let snapshot = state.load();
                let config = snapshot.health_check.clone();
                let timeout = Duration::from_millis(config.timeout_ms);
                let mut checked: HashSet<usize> = HashSet::new();

                for pool in snapshot.route_table.all_pools() {
                    for backend in &pool.backends {
                        if !checked.insert(backend.id) {
                            continue; // shared by several routes; probe once per round
                        }
                        let healthy = check_backend(backend, &config.path, timeout).await;
                        if healthy {
                            if !backend.is_healthy() {
                                info!(
                                    backend = %backend.addr,
                                    "Backend recovered — marking healthy"
                                );
                            }
                            backend.mark_healthy();
                            cb_manager.record_success(backend.id);
                        } else {
                            let failures =
                                cb_manager.record_failure(backend.id, config.failure_threshold);
                            if failures >= config.failure_threshold {
                                if backend.is_healthy() {
                                    warn!(
                                        backend = %backend.addr,
                                        consecutive_failures = failures,
                                        "Backend failed health check — marking unhealthy"
                                    );
                                }
                                backend.mark_unhealthy();
                            } else {
                                debug!(
                                    backend = %backend.addr,
                                    failures,
                                    threshold = config.failure_threshold,
                                    "Health check failed (below threshold)"
                                );
                            }
                        }
                    }
                }
                drop(snapshot);
                time::sleep(Duration::from_secs(config.interval_secs.max(1))).await;
            }
        });
    }
}

/// Probe a single backend by sending an HTTP GET to its health path.
async fn check_backend(
    backend: &Backend,
    path: &str,
    timeout: Duration,
) -> bool {
    let _uri = format!("http://{}{}", backend.addr, path);

    match time::timeout(timeout, async {
        // Use a simple TCP connect + HTTP/1.1 request
        let stream = tokio::net::TcpStream::connect(backend.addr).await?;
        let io = hyper_util::rt::TokioIo::new(stream);

        let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;

        // Drive the connection in the background
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                debug!(error = %e, "Health check connection error");
            }
        });

        let req = hyper::Request::builder()
            .method(hyper::Method::GET)
            .uri(path)
            .header(hyper::header::HOST, backend.addr.to_string())
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .unwrap();

        let res = sender.send_request(req).await?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(res.status().is_success())
    })
    .await
    {
        Ok(Ok(true)) => true,
        Ok(Ok(false)) => {
            debug!(backend = %backend.addr, "Health check returned non-2xx");
            false
        }
        Ok(Err(e)) => {
            debug!(backend = %backend.addr, error = %e, "Health check connection failed");
            false
        }
        Err(_) => {
            debug!(backend = %backend.addr, "Health check timed out");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

    #[test]
    fn test_health_checker_creation() {
        let config = HealthCheckConfig {
            interval_secs: 5,
            timeout_ms: 2000,
            failure_threshold: 3,
            path: "/health".to_string(),
        };
        let checker = HealthChecker::new(config);
        assert!(Arc::strong_count(&checker.circuit_breakers) >= 1);
    }
}
