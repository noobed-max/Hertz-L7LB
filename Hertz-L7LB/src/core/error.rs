use thiserror::Error;

/// Unified error type for Hertz-L7LB.
#[derive(Error, Debug)]
pub enum HertzError {
    #[error("Configuration error: {0}")]
    Config(String),

    #[error("Configuration file parse error: {0}")]
    ConfigParse(#[from] toml::de::Error),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("No healthy backends available for route: {0}")]
    NoHealthyBackends(String),

    #[error("Rate limited: client {0} exceeded {1} requests per window")]
    RateLimited(std::net::IpAddr, u64),

    #[error("Circuit breaker open for backend {0}")]
    CircuitOpen(std::net::SocketAddr),

    #[error("Upstream connection failed: {0}")]
    UpstreamError(String),

    #[error("Route not found for path: {0}")]
    RouteNotFound(String),

    #[error("Expression parse error: {0}")]
    ExpressionParse(String),

    #[error("Hyper error: {0}")]
    Hyper(#[from] hyper::Error),

    #[error("HTTP error: {0}")]
    Http(#[from] hyper::http::Error),

    #[error("File watch error: {0}")]
    FileWatch(#[from] notify::Error),
}

pub type HertzResult<T> = Result<T, HertzError>;
