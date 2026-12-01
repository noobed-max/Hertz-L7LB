//! io_uring engine.
//!
//! Each worker is an OS thread pinned to one core that runs a `tokio-uring` runtime: a Tokio
//! current-thread runtime whose socket I/O is submitted to the kernel through an io_uring
//! instance owned by that thread. Each worker has its own `SO_REUSEPORT` listener, its own idle
//! backend connections and its own buffer pools, so connection handling shares nothing between
//! cores (thread-per-core). See [`connection`] for the zero-copy relay.

mod connection;
mod pool;

use std::io;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use tracing::info;
use tracing::warn;

use crate::config::ServerConfig;
use crate::health::circuit_breaker::CircuitBreakerManager;
use crate::state::StateHandle;

/// Submission-queue size of each worker's io_uring instance. Operations in flight are not limited
/// by this (the kernel queues completions beyond the ring), it only bounds one submission batch.
const SUBMISSION_QUEUE_ENTRIES: u32 = 4096;

/// Engine-wide settings and shared state handed to every worker.
pub struct SharedContext {
    pub state: Arc<StateHandle>,
    pub breakers: Arc<CircuitBreakerManager>,
    pub timeouts: Timeouts,
    /// Idle keep-alive connections kept per backend, per worker.
    pub max_idle_upstream: usize,
    /// Open connections (idle and in use) allowed per backend, per worker.
    pub max_upstream: usize,
}

/// Connection timeouts, copied out of the startup configuration.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub idle: Duration,
    pub header: Duration,
    pub upstream_connect: Duration,
    pub upstream: Duration,
}

impl Timeouts {
    pub fn from_config(server: &ServerConfig) -> Self {
        Self {
            idle: Duration::from_millis(server.idle_timeout_ms),
            header: Duration::from_millis(server.header_timeout_ms),
            upstream_connect: Duration::from_millis(server.upstream_connect_timeout_ms),
            upstream: Duration::from_millis(server.upstream_timeout_ms),
        }
    }
}

/// Checks that this kernel and sandbox allow io_uring (seccomp profiles often block it).
///
/// Runs on its own thread: the probe builds and drops a runtime, which Tokio forbids inside an
/// async context such as the control plane.
pub fn probe() -> io::Result<()> {
    std::thread::spawn(|| {
        let mut builder = tokio_uring::builder();
        builder.entries(8);
        tokio_uring::Runtime::new(&builder).map(drop)
    })
    .join()
    .unwrap_or_else(|_| Err(io::Error::other("io_uring probe thread panicked")))
}

/// Runs one worker until the process exits.
pub fn run_worker(
    worker_id: usize,
    listener: std::net::TcpListener,
    shared: Arc<SharedContext>,
) -> io::Result<()> {
    // io_uring waits for readiness itself; a blocking fd avoids EAGAIN round trips.
    listener.set_nonblocking(false)?;
    let mut builder = tokio_uring::builder();
    builder.entries(SUBMISSION_QUEUE_ENTRIES);
    let runtime = tokio_uring::Runtime::new(&builder)?;
    runtime.block_on(accept_loop(worker_id, listener, shared));
    Ok(())
}

async fn accept_loop(
    worker_id: usize,
    listener: std::net::TcpListener,
    shared: Arc<SharedContext>,
) {
    let listener = tokio_uring::net::TcpListener::from_std(listener);
    let ctx = Rc::new(connection::WorkerContext::new(worker_id, shared));
    info!(
        worker_id,
        engine = "io_uring",
        "Worker accepting connections"
    );
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                if let Err(e) = stream.set_nodelay(true) {
                    warn!(error = %e, "Failed to set TCP_NODELAY on client socket");
                }
                tokio_uring::spawn(connection::serve(stream, peer, Rc::clone(&ctx)));
            }
            Err(e) => {
                warn!(error = %e, worker_id, "Failed to accept connection");
                // Usually EMFILE or ENFILE: back off instead of spinning.
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }
}
