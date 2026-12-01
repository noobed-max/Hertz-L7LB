//! Hot-reloadable runtime state shared by every worker thread.
//!
//! Each request takes one snapshot (`StateHandle::load`) and uses it from start to finish, so a
//! reload can never mix old and new routing within one request. A reload builds a complete new
//! [`RuntimeState`] and publishes it with a single atomic pointer swap; listeners and existing
//! connections are untouched, which is what makes the reload zero-downtime.

use std::collections::HashMap;
use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;

use arc_swap::ArcSwap;
use tracing::info;
use tracing::warn;

use crate::backend::Backend;
use crate::backend::BackendPool;
use crate::balancer;
use crate::config::Config;
use crate::config::HealthCheckConfig;
use crate::config::ServerConfig;
use crate::config::TelemetryConfig;
use crate::ratelimit;
use crate::ratelimit::RateLimiter;
use crate::router::expression;
use crate::router::matcher::RouteMatcher;
use crate::router::Route;
use crate::router::RouteTable;
use crate::telemetry::metrics::RouteMetrics;

/// Everything a request needs that can change on reload.
pub struct RuntimeState {
    /// Increments on every successful reload; 1 for the startup configuration.
    pub generation: u64,
    pub route_table: RouteTable,
    pub rate_limiter: Box<dyn RateLimiter>,
    pub health_check: HealthCheckConfig,
    /// Whether to create spans and propagate W3C trace context.
    pub otel_enabled: bool,
}

/// Shared handle to the current [`RuntimeState`].
pub struct StateHandle {
    current: ArcSwap<RuntimeState>,
    /// Backends survive reloads (keyed by address and weight) so their health, connection
    /// counts, latency EMA and circuit-breaker identity carry over.
    registry: Mutex<BackendRegistry>,
    /// Settings that need a restart; kept to warn when a reload tries to change them.
    restart_only: Mutex<(ServerConfig, TelemetryConfig)>,
}

#[derive(Default)]
struct BackendRegistry {
    backends: HashMap<(SocketAddr, u32), Arc<Backend>>,
    next_id: usize,
}

impl BackendRegistry {
    fn get_or_create(&mut self, addr: SocketAddr, weight: u32) -> Arc<Backend> {
        if let Some(existing) = self.backends.get(&(addr, weight)) {
            return Arc::clone(existing);
        }
        let backend = Arc::new(Backend::new(self.next_id, addr, weight));
        self.next_id += 1;
        self.backends.insert((addr, weight), Arc::clone(&backend));
        backend
    }

    /// Forgets backends no longer referenced by `keep`. In-flight requests still holding an
    /// `Arc` to a removed backend finish normally.
    fn retain(&mut self, keep: &HashSet<(SocketAddr, u32)>) {
        self.backends.retain(|key, _| keep.contains(key));
    }
}

impl StateHandle {
    /// Builds the initial state from the startup configuration.
    pub fn new(config: &Config) -> Self {
        let mut registry = BackendRegistry::default();
        let state = build_state(config, &mut registry, 1);
        Self {
            current: ArcSwap::from_pointee(state),
            registry: Mutex::new(registry),
            restart_only: Mutex::new((config.server.clone(), config.telemetry.clone())),
        }
    }

    /// Returns the current state. Cheap (one atomic increment); call once per request.
    pub fn load(&self) -> Arc<RuntimeState> {
        self.current.load_full()
    }

    /// Applies a new configuration and returns its generation number.
    ///
    /// Routes, backends, strategies, matchers, rate limits and health-check settings take
    /// effect for the next request. Listener address, worker count, engine, timeouts and
    /// telemetry exporter settings need a restart; changes to them are logged and ignored.
    pub fn reload(&self, config: &Config) -> u64 {
        let generation = self.current.load().generation + 1;
        let state = {
            let mut registry = self
                .registry
                .lock()
                .expect("backend registry lock poisoned");
            let state = build_state(config, &mut registry, generation);
            let keep: HashSet<(SocketAddr, u32)> = config
                .routes
                .iter()
                .flat_map(|r| r.backends.iter().map(|b| (b.addr, b.weight)))
                .collect();
            registry.retain(&keep);
            state
        };
        {
            let restart_only = self
                .restart_only
                .lock()
                .expect("restart-only settings lock poisoned");
            if restart_only.0 != config.server || restart_only.1 != config.telemetry {
                warn!("[server] and [telemetry] changes need a restart; they were not applied");
            }
        }
        self.current.store(Arc::new(state));
        info!(
            generation,
            routes = config.routes.len(),
            "Configuration hot-reloaded (zero-downtime)"
        );
        generation
    }

    /// Distinct backend pools of the current state (for health checking).
    pub fn pools(&self) -> Vec<Arc<BackendPool>> {
        self.load().route_table.all_pools()
    }
}

fn build_state(config: &Config, registry: &mut BackendRegistry, generation: u64) -> RuntimeState {
    let routes = config
        .routes
        .iter()
        .map(|route_config| {
            let backends: Vec<Arc<Backend>> = route_config
                .backends
                .iter()
                .map(|b| registry.get_or_create(b.addr, b.weight))
                .collect();
            let matcher = build_matcher(
                route_config.name.as_str(),
                &route_config.expression,
                &route_config.path_prefix,
            );
            Route {
                name: route_config.name.clone(),
                matcher,
                pool: Arc::new(BackendPool::new(backends)),
                balancer: balancer::create_balancer(&route_config.strategy),
                metrics: RouteMetrics::register(&route_config.name),
            }
        })
        .collect();
    RuntimeState {
        generation,
        route_table: RouteTable::new(routes),
        rate_limiter: ratelimit::create_rate_limiter(
            &config.rate_limit.strategy,
            config.rate_limit.limit,
            config.rate_limit.window_secs,
            config.rate_limit.burst,
        ),
        health_check: config.health_check.clone(),
        otel_enabled: config.telemetry.otel_enabled,
    }
}

fn build_matcher(
    route: &str,
    expression: &Option<String>,
    path_prefix: &Option<String>,
) -> RouteMatcher {
    if let Some(expr) = expression {
        match expression::compile_expression(expr) {
            Ok(compiled) => return RouteMatcher::Expression(compiled),
            Err(e) => {
                warn!(route, error = %e, "Failed to compile expression, using path prefix fallback")
            }
        }
    }
    match path_prefix {
        Some(prefix) => RouteMatcher::PathPrefix(prefix.clone()),
        None => RouteMatcher::CatchAll,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;
    use std::net::Ipv4Addr;
    use std::time::Instant;

    use crate::core::RequestContext;

    fn config(toml_text: &str) -> Config {
        toml::from_str(toml_text).expect("valid test config")
    }

    fn route_for(state: &RuntimeState, path: &str) -> String {
        let headers = hyper::HeaderMap::new();
        let ctx = RequestContext {
            method: "GET",
            path,
            headers: &headers,
            client_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            request_id: uuid::Uuid::nil(),
            start_time: Instant::now(),
        };
        state
            .route_table
            .match_route(&ctx)
            .map(|r| r.name.clone())
            .unwrap_or_default()
    }

    const V1: &str = "[server]\nlisten_addr = \"127.0.0.1:3000\"\n\
                      [[routes]]\nname = \"api\"\npath_prefix = \"/api\"\n\
                      [[routes.backends]]\naddr = \"127.0.0.1:8081\"\n\
                      [[routes]]\nname = \"default\"\npath_prefix = \"/\"\n\
                      [[routes.backends]]\naddr = \"127.0.0.1:8080\"\n";
    const V2: &str = "[server]\nlisten_addr = \"127.0.0.1:3000\"\n\
                      [[routes]]\nname = \"api-v2\"\npath_prefix = \"/api\"\n\
                      [[routes.backends]]\naddr = \"127.0.0.1:8081\"\n\
                      [[routes.backends]]\naddr = \"127.0.0.1:8082\"\n";

    #[test]
    fn reload_swaps_routing_for_new_requests() {
        let handle = StateHandle::new(&config(V1));
        let before = handle.load();
        assert_eq!(route_for(&before, "/api/x"), "api");
        assert_eq!(route_for(&before, "/other"), "default");

        assert_eq!(handle.reload(&config(V2)), 2);
        let after = handle.load();
        assert_eq!(route_for(&after, "/api/x"), "api-v2");
        assert_eq!(route_for(&after, "/other"), "", "default route was removed");
        // A request that started before the reload keeps its snapshot.
        assert_eq!(route_for(&before, "/api/x"), "api");
    }

    #[test]
    fn reload_preserves_backend_identity_and_health() {
        let handle = StateHandle::new(&config(V1));
        let old = Arc::clone(&handle.load().route_table.all_pools()[0].backends[0]);
        old.mark_unhealthy();
        handle.reload(&config(V2));
        let new = Arc::clone(&handle.load().route_table.all_pools()[0].backends[0]);
        assert!(
            Arc::ptr_eq(&old, &new),
            "same address and weight keeps the same backend object"
        );
        assert!(!new.is_healthy(), "health state carries over");
    }
}
