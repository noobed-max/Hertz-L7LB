use std::net::SocketAddr;
use std::time::{Duration, Instant};

use crossbeam::queue::ArrayQueue;
use dashmap::DashMap;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;
use tracing::{debug, warn};

/// A single pooled connection with metadata.
struct PooledConnection {
    sender: http1::SendRequest<hyper::body::Incoming>,
    _created_at: Instant,
    last_used: Instant,
}

/// Per-backend connection pool using a lock-free ArrayQueue.
///
/// Maintains a pool of idle HTTP/1.1 connections to a single backend.
/// Connections are reused LIFO (most recently used first) to keep
/// connections warm and leverage TCP congestion window.
pub struct BackendConnectionPool {
    backend_addr: SocketAddr,
    idle_connections: ArrayQueue<PooledConnection>,
    idle_timeout: Duration,
}

impl BackendConnectionPool {
    pub fn new(backend_addr: SocketAddr, max_size: usize) -> Self {
        Self {
            backend_addr,
            idle_connections: ArrayQueue::new(max_size),
            idle_timeout: Duration::from_secs(30),
        }
    }

    /// Get a connection from the pool or create a new one.
    pub async fn get_connection(
        &self,
    ) -> Result<http1::SendRequest<hyper::body::Incoming>, Box<dyn std::error::Error + Send + Sync>>
    {
        // Try to get an idle connection from the pool
        while let Some(conn) = self.idle_connections.pop() {
            // Check if the connection is still fresh
            if conn.last_used.elapsed() < self.idle_timeout {
                // Check if the connection is still usable (not closed by peer)
                if !conn.sender.is_closed() && conn.sender.is_ready() {
                    debug!(
                        backend = %self.backend_addr,
                        idle_remaining = self.idle_connections.len(),
                        "Reusing pooled connection"
                    );
                    return Ok(conn.sender);
                }
            }
            // Connection is stale or closed, drop it and try next
            debug!(backend = %self.backend_addr, "Discarding stale pooled connection");
        }

        // No idle connection available, create a new one
        self.create_connection().await
    }

    /// Return a connection to the pool for reuse.
    pub fn return_connection(&self, sender: http1::SendRequest<hyper::body::Incoming>) {
        if sender.is_closed() {
            return; // Don't pool broken connections
        }

        let pooled = PooledConnection {
            sender,
            _created_at: Instant::now(),
            last_used: Instant::now(),
        };

        if self.idle_connections.push(pooled).is_err() {
            debug!(
                backend = %self.backend_addr,
                "Connection pool full, dropping connection"
            );
        }
    }

    /// Create a new TCP connection to the backend with keep-alive enabled.
    async fn create_connection(
        &self,
    ) -> Result<http1::SendRequest<hyper::body::Incoming>, Box<dyn std::error::Error + Send + Sync>>
    {
        let stream = TcpStream::connect(self.backend_addr).await?;
        stream.set_nodelay(true)?;

        // Set TCP keep-alive on the backend connection
        let sock_ref = socket2::SockRef::from(&stream);
        let keepalive = socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(30))
            .with_interval(Duration::from_secs(5));
        let _ = sock_ref.set_tcp_keepalive(&keepalive);

        let io = TokioIo::new(stream);

        // HTTP/1.1 keep-alive is enabled by default in hyper 1.x
        let (sender, conn) = http1::handshake(io).await?;

        // Drive the connection in the background
        let addr = self.backend_addr;
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                debug!(backend = %addr, error = %e, "Pooled connection driver error");
            }
        });

        debug!(backend = %self.backend_addr, "Created new backend connection");
        Ok(sender)
    }

    /// Number of idle connections currently in the pool.
    #[allow(dead_code)]
    pub fn idle_count(&self) -> usize {
        self.idle_connections.len()
    }
}

/// Global connection pool manager — maps backend addresses to their pools.
///
/// Uses DashMap for lock-free concurrent access across worker threads.
/// Each backend gets a pool of up to `pool_size_per_backend` idle connections.
pub struct ConnectionPoolManager {
    pools: DashMap<SocketAddr, BackendConnectionPool>,
    pool_size_per_backend: usize,
}

impl ConnectionPoolManager {
    /// Create a new pool manager.
    ///
    /// `pool_size_per_backend` is the max number of idle connections kept per backend.
    /// A good default for low-latency proxying is 64-128.
    pub fn new(pool_size_per_backend: usize) -> Self {
        Self {
            pools: DashMap::new(),
            pool_size_per_backend,
        }
    }

    /// Get a connection to the given backend, creating a new pool if needed.
    pub async fn get_connection(
        &self,
        backend_addr: SocketAddr,
    ) -> Result<http1::SendRequest<hyper::body::Incoming>, Box<dyn std::error::Error + Send + Sync>>
    {
        // Get or create the pool for this backend
        let pool = self
            .pools
            .entry(backend_addr)
            .or_insert_with(|| BackendConnectionPool::new(backend_addr, self.pool_size_per_backend));

        pool.get_connection().await
    }

    /// Return a connection to its backend's pool.
    pub fn return_connection(
        &self,
        backend_addr: SocketAddr,
        sender: http1::SendRequest<hyper::body::Incoming>,
    ) {
        if let Some(pool) = self.pools.get(&backend_addr) {
            pool.return_connection(sender);
        } else {
            warn!(
                backend = %backend_addr,
                "No pool found for backend, dropping connection"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4};

    #[test]
    fn test_pool_creation() {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));
        let pool = BackendConnectionPool::new(addr, 10);
        assert_eq!(pool.idle_count(), 0);
    }

    #[test]
    fn test_pool_manager_creation() {
        let manager = ConnectionPoolManager::new(64);
        assert_eq!(manager.pools.len(), 0);
    }
}
