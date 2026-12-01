//! Hertz-L7LB — Ultra-low-latency Layer 7 load balancer.
//!
//! This library crate exposes all modules for use by integration tests
//! and benchmarks. The binary entrypoint is in `main.rs`.

pub mod backend;
pub mod balancer;
pub mod config;
pub mod core;
pub mod health;
pub mod http1;
pub mod proxy;
pub mod ratelimit;
pub mod router;
pub mod runtime;
pub mod server;
pub mod state;
pub mod telemetry;
#[cfg(target_os = "linux")]
pub mod uring;
