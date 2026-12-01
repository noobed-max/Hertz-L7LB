pub mod watcher;

use serde::Deserialize;
use std::net::SocketAddr;
use std::path::Path;

use crate::core::error::{HertzError, HertzResult};

/// Top-level configuration, deserialized from TOML.
#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub server: ServerConfig,
    pub routes: Vec<RouteConfig>,
    #[serde(default)]
    pub health_check: HealthCheckConfig,
    #[serde(default)]
    pub rate_limit: RateLimitConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ServerConfig {
    pub listen_addr: SocketAddr,
    /// Number of worker threads. Defaults to number of CPU cores.
    pub workers: Option<usize>,
    /// Admin API listen address for metrics/health endpoints.
    pub admin_addr: Option<SocketAddr>,
    /// I/O engine for the data plane.
    #[serde(default)]
    pub engine: Engine,
    /// Close an idle keep-alive client connection after this long.
    #[serde(default = "default_idle_timeout_ms")]
    pub idle_timeout_ms: u64,
    /// Time allowed to receive a complete request head once its first byte arrives.
    #[serde(default = "default_header_timeout_ms")]
    pub header_timeout_ms: u64,
    /// Time allowed to establish a TCP connection to a backend.
    #[serde(default = "default_upstream_connect_timeout_ms")]
    pub upstream_connect_timeout_ms: u64,
    /// Time allowed between bytes from a backend before the request fails.
    #[serde(default = "default_upstream_timeout_ms")]
    pub upstream_timeout_ms: u64,
    /// Idle keep-alive connections kept per backend, per worker thread (io_uring engine).
    #[serde(default = "default_max_idle_upstream")]
    pub max_idle_upstream_per_backend: usize,
    /// Open connections (idle and in use) per backend, per worker thread (io_uring engine).
    /// Requests beyond this wait for a free connection instead of stampeding the backend.
    #[serde(default = "default_max_upstream")]
    pub max_upstream_per_backend: usize,
}

/// Data-plane I/O engine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    /// io_uring via tokio-uring: thread-per-core, zero-copy body relay (Linux 5.11+).
    /// Falls back to `Epoll` at startup if io_uring is unavailable.
    #[default]
    IoUring,
    /// Tokio's epoll reactor with hyper; portable fallback.
    Epoll,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RouteConfig {
    /// Human-readable name for this route.
    pub name: String,
    /// Simple path prefix match (e.g. "/api").
    pub path_prefix: Option<String>,
    /// Expression-based matching (e.g. "header:X-Region == eu AND method:POST").
    pub expression: Option<String>,
    /// Load balancing strategy: "round_robin", "least_conn", "ip_hash", "peak_ewma".
    #[serde(default = "default_strategy")]
    pub strategy: String,
    /// Backend servers for this route.
    pub backends: Vec<BackendConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BackendConfig {
    pub addr: SocketAddr,
    #[serde(default = "default_weight")]
    pub weight: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct HealthCheckConfig {
    /// Health check interval in seconds.
    #[serde(default = "default_health_interval")]
    pub interval_secs: u64,
    /// Timeout for a single health check probe in milliseconds.
    #[serde(default = "default_health_timeout")]
    pub timeout_ms: u64,
    /// Number of consecutive failures before marking unhealthy.
    #[serde(default = "default_failure_threshold")]
    pub failure_threshold: u32,
    /// Health check endpoint path on backends.
    #[serde(default = "default_health_path")]
    pub path: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RateLimitConfig {
    /// Strategy: "token_bucket", "fixed_window", "none"
    #[serde(default = "default_rate_strategy")]
    pub strategy: String,
    /// Maximum requests per window.
    #[serde(default = "default_rate_limit")]
    pub limit: u64,
    /// Window duration in seconds.
    #[serde(default = "default_rate_window")]
    pub window_secs: u64,
    /// Burst capacity (for token bucket).
    #[serde(default = "default_rate_burst")]
    pub burst: u32,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct TelemetryConfig {
    /// Enable OpenTelemetry OTLP export.
    #[serde(default)]
    pub otel_enabled: bool,
    /// OTLP endpoint (e.g. "http://localhost:4317").
    pub otel_endpoint: Option<String>,
    /// Enable Prometheus metrics endpoint.
    #[serde(default = "default_true")]
    pub prometheus_enabled: bool,
    /// Trace sampling rate (0.0 to 1.0).
    #[serde(default = "default_sample_rate")]
    pub sample_rate: f64,
}

// --- Defaults ---

fn default_idle_timeout_ms() -> u64 {
    60_000
}
fn default_header_timeout_ms() -> u64 {
    10_000
}
fn default_upstream_connect_timeout_ms() -> u64 {
    1_000
}
fn default_upstream_timeout_ms() -> u64 {
    30_000
}
fn default_max_idle_upstream() -> usize {
    256
}
fn default_max_upstream() -> usize {
    256
}

fn default_strategy() -> String {
    "round_robin".to_string()
}
fn default_weight() -> u32 {
    1
}
fn default_health_interval() -> u64 {
    10
}
fn default_health_timeout() -> u64 {
    3000
}
fn default_failure_threshold() -> u32 {
    5
}
fn default_health_path() -> String {
    "/health".to_string()
}
fn default_rate_strategy() -> String {
    "none".to_string()
}
fn default_rate_limit() -> u64 {
    100
}
fn default_rate_window() -> u64 {
    60
}
fn default_rate_burst() -> u32 {
    150
}
fn default_true() -> bool {
    true
}
fn default_sample_rate() -> f64 {
    0.1
}

// --- Default trait impls ---

impl Default for HealthCheckConfig {
    fn default() -> Self {
        Self {
            interval_secs: default_health_interval(),
            timeout_ms: default_health_timeout(),
            failure_threshold: default_failure_threshold(),
            path: default_health_path(),
        }
    }
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            strategy: default_rate_strategy(),
            limit: default_rate_limit(),
            window_secs: default_rate_window(),
            burst: default_rate_burst(),
        }
    }
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            otel_enabled: false,
            otel_endpoint: None,
            prometheus_enabled: true,
            sample_rate: default_sample_rate(),
        }
    }
}

/// Load configuration from a TOML file.
pub fn load_config(path: &Path) -> HertzResult<Config> {
    let content = std::fs::read_to_string(path).map_err(HertzError::Io)?;
    let config: Config = toml::from_str(&content)?;
    validate_config(&config)?;
    Ok(config)
}

/// Validate configuration for logical correctness.
fn validate_config(config: &Config) -> HertzResult<()> {
    if config.routes.is_empty() {
        return Err(HertzError::Config(
            "At least one route must be defined".to_string(),
        ));
    }

    for route in &config.routes {
        if route.backends.is_empty() {
            return Err(HertzError::Config(format!(
                "Route '{}' must have at least one backend",
                route.name
            )));
        }

        // Validate strategy name
        match route.strategy.as_str() {
            "round_robin" | "least_conn" | "ip_hash" | "peak_ewma" => {}
            other => {
                return Err(HertzError::Config(format!(
                    "Unknown load balancing strategy '{}' for route '{}'",
                    other, route.name
                )));
            }
        }
    }

    // Validate rate limit strategy
    match config.rate_limit.strategy.as_str() {
        "token_bucket" | "fixed_window" | "none" => {}
        other => {
            return Err(HertzError::Config(format!(
                "Unknown rate limit strategy: '{}'",
                other
            )));
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_valid_config() {
        let toml_str = r#"
[server]
listen_addr = "0.0.0.0:3000"
workers = 4

[[routes]]
name = "api"
path_prefix = "/api"
strategy = "round_robin"

[[routes.backends]]
addr = "127.0.0.1:8081"
weight = 1

[[routes.backends]]
addr = "127.0.0.1:8082"
weight = 2

[[routes]]
name = "default"
path_prefix = "/"
strategy = "least_conn"

[[routes.backends]]
addr = "127.0.0.1:8080"

[health_check]
interval_secs = 5
timeout_ms = 2000
failure_threshold = 3

[rate_limit]
strategy = "token_bucket"
limit = 100
window_secs = 60
burst = 150

[telemetry]
otel_enabled = true
otel_endpoint = "http://localhost:4317"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.routes.len(), 2);
        assert_eq!(config.routes[0].backends.len(), 2);
        assert_eq!(config.routes[0].strategy, "round_robin");
        assert_eq!(config.rate_limit.strategy, "token_bucket");
        assert!(config.telemetry.otel_enabled);
        validate_config(&config).unwrap();
    }

    #[test]
    fn test_reject_empty_routes() {
        let config: Config =
            toml::from_str("routes = []\n[server]\nlisten_addr = \"0.0.0.0:3000\"\n").unwrap();
        assert!(validate_config(&config).is_err());
    }

    #[test]
    fn test_engine_and_timeout_defaults() {
        let config: Config = toml::from_str(
            "[server]\nlisten_addr = \"0.0.0.0:3000\"\n[[routes]]\nname = \"r\"\n\
             [[routes.backends]]\naddr = \"127.0.0.1:8080\"\n",
        )
        .unwrap();
        assert_eq!(config.server.engine, Engine::IoUring);
        assert_eq!(config.server.upstream_connect_timeout_ms, 1_000);
        let epoll: Config = toml::from_str(
            "[server]\nlisten_addr = \"0.0.0.0:3000\"\nengine = \"epoll\"\n[[routes]]\n\
             name = \"r\"\n[[routes.backends]]\naddr = \"127.0.0.1:8080\"\n",
        )
        .unwrap();
        assert_eq!(epoll.server.engine, Engine::Epoll);
    }

    #[test]
    fn test_reject_invalid_strategy() {
        let toml_str = r#"
[server]
listen_addr = "0.0.0.0:3000"

[[routes]]
name = "test"
path_prefix = "/"
strategy = "invalid_strategy"

[[routes.backends]]
addr = "127.0.0.1:8080"
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert!(validate_config(&config).is_err());
    }
}
