use std::net::SocketAddr;
use std::sync::Arc;
use std::thread;

use socket2::{Domain, Protocol, Socket, Type, TcpKeepalive};
use tracing::{info, error};
use tokio::net::TcpListener;

/// Create a TCP socket with performance-optimized options and SO_REUSEPORT.
///
/// Each worker thread creates its own socket bound to the same address.
/// The kernel distributes incoming SYN packets across all listeners
/// with zero userspace contention — this is the key to scaling to 100k+ connections.
pub fn create_reuseport_listener(addr: SocketAddr) -> std::io::Result<std::net::TcpListener> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };

    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;

    // --- Critical performance options ---

    // SO_REUSEPORT: Allow multiple threads to bind to the same port.
    // Kernel-space load distribution — no userspace lock contention.
    socket.set_reuse_port(true)?;
    socket.set_reuse_address(true)?;

    // TCP_NODELAY: Disable Nagle's algorithm — send packets immediately.
    // Critical for sub-millisecond P99 latency.
    socket.set_nodelay(true)?;

    // SO_RCVBUF / SO_SNDBUF: Increase socket buffer sizes.
    // 256KB is a good balance between memory and throughput.
    socket.set_recv_buffer_size(256 * 1024)?;
    socket.set_send_buffer_size(256 * 1024)?;

    // TCP Keep-Alive: Detect dead connections.
    // 30s idle, 5s probe interval, 3 probes.
    let keepalive = TcpKeepalive::new()
        .with_time(std::time::Duration::from_secs(30))
        .with_interval(std::time::Duration::from_secs(5));
    socket.set_tcp_keepalive(&keepalive)?;

    // Set non-blocking before converting to tokio TcpListener
    socket.set_nonblocking(true)?;

    // Bind and listen with a large backlog for burst handling
    socket.bind(&addr.into())?;
    socket.listen(4096)?;

    Ok(socket.into())
}

/// Spawn worker threads, one per CPU core, each pinned to a specific core.
///
/// Each thread runs its own Tokio runtime and creates its own SO_REUSEPORT
/// listener on the same address. The kernel distributes connections across
/// threads without any userspace synchronization.
///
/// `worker_fn` receives the worker_id and a TcpListener, and returns a Future
/// that drives the accept loop. The future is awaited inside the per-thread
/// Tokio runtime — callers must NOT create their own runtime.
pub fn spawn_worker_threads<F, Fut>(
    addr: SocketAddr,
    num_workers: usize,
    worker_fn: F,
) -> Vec<thread::JoinHandle<()>>
where
    F: Fn(usize, TcpListener) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let worker_fn = Arc::new(worker_fn);

    // Get available CPU core IDs for pinning
    let core_ids = core_affinity::get_core_ids().unwrap_or_default();

    (0..num_workers)
        .map(|worker_id| {
            let worker_fn = Arc::clone(&worker_fn);
            let core_id = core_ids.get(worker_id).copied();

            thread::Builder::new()
                .name(format!("hertz-worker-{}", worker_id))
                .spawn(move || {
                    // Pin this thread to a specific CPU core
                    if let Some(core_id) = core_id {
                        if core_affinity::set_for_current(core_id) {
                            info!(
                                worker_id,
                                core = ?core_id,
                                "Worker thread pinned to CPU core"
                            );
                        }
                    }

                    // Create per-thread SO_REUSEPORT socket
                    let std_listener = match create_reuseport_listener(addr) {
                        Ok(l) => l,
                        Err(e) => {
                            error!(worker_id, error = %e, "Failed to create listener");
                            return;
                        }
                    };

                    // Create per-thread Tokio runtime
                    // Single-threaded (current_thread) per OS thread = thread-per-core model
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("Failed to create Tokio runtime");

                    rt.block_on(async move {
                        let listener = TcpListener::from_std(std_listener)
                            .expect("Failed to convert to Tokio TcpListener");

                        info!(worker_id, addr = %addr, "Worker thread accepting connections");
                        worker_fn(worker_id, listener).await;
                    });
                })
                .expect("Failed to spawn worker thread")
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[test]
    fn test_create_reuseport_listener() {
        // Use port 0 to let OS assign an available port
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let listener = create_reuseport_listener(addr);
        assert!(listener.is_ok(), "Failed to create SO_REUSEPORT listener");

        let listener = listener.unwrap();
        let local_addr = listener.local_addr().unwrap();
        assert_ne!(local_addr.port(), 0, "Port should be assigned by OS");
    }

    #[test]
    fn test_multiple_reuseport_listeners_same_port() {
        // First listener on port 0 to get an available port
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let listener1 = create_reuseport_listener(addr).unwrap();
        let bound_addr = listener1.local_addr().unwrap();

        // Second listener on the SAME port — should succeed with SO_REUSEPORT
        let listener2 = create_reuseport_listener(bound_addr);
        assert!(
            listener2.is_ok(),
            "SO_REUSEPORT should allow multiple listeners on same port"
        );
    }
}
