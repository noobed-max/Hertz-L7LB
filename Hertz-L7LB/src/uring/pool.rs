//! Per-worker pools for the io_uring engine: backend connections and relay buffers.
//!
//! Each worker thread owns its pools outright (`RefCell` inside an `Rc`), so taking or returning
//! a connection or buffer is a plain vector push/pop: no locks and no atomics on the hot path.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::rc::Rc;
use std::time::Duration;
use std::time::Instant;

use tokio::sync::Notify;
use tokio_uring::net::TcpStream;

/// Caps how many connections one worker keeps open to each backend (idle and in use).
///
/// Without a cap, a burst of concurrent requests makes the proxy open thousands of backend
/// connections at once, overflowing the backend's accept queue: SYNs are dropped and connects
/// time out. With the cap, excess requests wait for a connection to be returned instead.
pub struct BackendLimiter {
    open: RefCell<HashMap<SocketAddr, usize>>,
    max_per_backend: usize,
    freed: Notify,
}

impl BackendLimiter {
    pub fn new(max_per_backend: usize) -> Self {
        Self {
            open: RefCell::new(HashMap::new()),
            max_per_backend: max_per_backend.max(1),
            freed: Notify::new(),
        }
    }

    /// Reserves a slot for a new connection to `addr`, if under the cap.
    fn try_reserve(&self, addr: SocketAddr) -> bool {
        let mut open = self.open.borrow_mut();
        let count = open.entry(addr).or_insert(0);
        if *count < self.max_per_backend {
            *count += 1;
            true
        } else {
            false
        }
    }

    fn release(&self, addr: SocketAddr) {
        if let Some(count) = self.open.borrow_mut().get_mut(&addr) {
            *count = count.saturating_sub(1);
        }
        self.freed.notify_one();
    }

    /// Wakes one waiter because a connection became idle (it can take it from the pool).
    fn notify_idle(&self) {
        self.freed.notify_one();
    }
}

/// An open connection to a backend. Dropping it closes the socket and frees its limiter slot.
pub struct Upstream {
    stream: TcpStream,
    addr: SocketAddr,
    limiter: Rc<BackendLimiter>,
}

impl Upstream {
    pub fn stream(&self) -> &TcpStream {
        &self.stream
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.limiter.release(self.addr);
    }
}

/// Idle keep-alive connections to backends, most recently used first.
pub struct UpstreamPool {
    idle: HashMap<SocketAddr, Vec<IdleUpstream>>,
    max_idle_per_backend: usize,
    max_idle_age: Duration,
}

struct IdleUpstream {
    upstream: Upstream,
    parked_at: Instant,
}

impl UpstreamPool {
    pub fn new(max_idle_per_backend: usize, max_idle_age: Duration) -> Self {
        Self {
            idle: HashMap::new(),
            max_idle_per_backend,
            max_idle_age,
        }
    }

    /// Takes the most recently parked connection to `addr` that is younger than the max age.
    ///
    /// LIFO reuse keeps a small set of connections hot (warm congestion windows, fewer idle
    /// sockets for the backend to time out). A connection the backend closed while idle is
    /// detected on first use, and the engine retries idempotent requests on a fresh one.
    pub fn take(&mut self, addr: SocketAddr) -> Option<Upstream> {
        let list = self.idle.get_mut(&addr)?;
        while let Some(idle) = list.pop() {
            if idle.parked_at.elapsed() < self.max_idle_age {
                return Some(idle.upstream);
            }
            // Expired: dropping it closes the socket and frees its slot.
        }
        None
    }

    /// Parks a connection whose last response was fully read and allows keep-alive.
    pub fn put(&mut self, upstream: Upstream) {
        let limiter = Rc::clone(&upstream.limiter);
        let list = self.idle.entry(upstream.addr).or_default();
        if list.len() < self.max_idle_per_backend {
            list.push(IdleUpstream {
                upstream,
                parked_at: Instant::now(),
            });
            limiter.notify_idle();
        }
        // Otherwise `upstream` is dropped here, which frees its slot.
    }
}

/// Returns a connection to `addr`: an idle pooled one if available, otherwise a new one if the
/// per-backend cap allows, otherwise waits (up to `wait_limit`) for one to be returned or closed.
///
/// The boolean is true when the connection was reused from the pool.
pub async fn acquire(
    pool: &RefCell<UpstreamPool>,
    limiter: &Rc<BackendLimiter>,
    addr: SocketAddr,
    force_new: bool,
    connect_timeout: Duration,
    wait_limit: Duration,
) -> io::Result<(Upstream, bool)> {
    let deadline = tokio::time::Instant::now() + wait_limit;
    loop {
        if !force_new {
            let pooled = pool.borrow_mut().take(addr);
            if let Some(upstream) = pooled {
                return Ok((upstream, true));
            }
        }
        if limiter.try_reserve(addr) {
            // The guard frees the reserved slot if connecting fails.
            let mut reservation = Reservation {
                limiter,
                addr,
                armed: true,
            };
            let stream = connect(addr, connect_timeout).await?;
            reservation.armed = false; // the slot now belongs to the returned `Upstream`
            return Ok((
                Upstream {
                    stream,
                    addr,
                    limiter: Rc::clone(limiter),
                },
                false,
            ));
        }
        // At the cap: wait for a connection to come back. Single-threaded, so nothing can run
        // between the checks above and registering interest here.
        if tokio::time::timeout_at(deadline, limiter.freed.notified())
            .await
            .is_err()
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "waited too long for a backend connection",
            ));
        }
    }
}

struct Reservation<'a> {
    limiter: &'a BackendLimiter,
    addr: SocketAddr,
    armed: bool,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.limiter.release(self.addr);
        }
    }
}

/// Opens a new connection to a backend with `TCP_NODELAY` set.
async fn connect(addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "backend connect timed out"))??;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// Reusable fixed-capacity byte buffers.
pub struct BufferPool {
    free: Vec<Vec<u8>>,
    capacity: usize,
    max_free: usize,
}

impl BufferPool {
    pub fn new(capacity: usize, max_free: usize) -> Self {
        Self {
            free: Vec::new(),
            capacity,
            max_free,
        }
    }

    /// Returns an empty buffer with the pool's capacity.
    pub fn take(&mut self) -> Vec<u8> {
        self.free
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(self.capacity))
    }

    /// Returns a buffer for reuse. Buffers that grew or shrank are dropped instead.
    pub fn give(&mut self, mut buf: Vec<u8>) {
        if buf.capacity() == self.capacity && self.free.len() < self.max_free {
            buf.clear();
            self.free.push(buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffer_pool_reuses_and_bounds_buffers() {
        let mut pool = BufferPool::new(64, 1);
        let mut a = pool.take();
        a.extend_from_slice(b"data");
        let ptr = a.as_ptr();
        pool.give(a);
        let b = pool.take();
        assert_eq!(b.as_ptr(), ptr, "buffer is reused");
        assert!(b.is_empty(), "reused buffer is cleared");
        pool.give(b);
        pool.give(Vec::with_capacity(64)); // over max_free: dropped
        pool.give(Vec::with_capacity(10)); // wrong capacity: dropped
        assert_eq!(pool.free.len(), 1);
    }

    #[test]
    fn limiter_caps_open_connections_per_backend() {
        let limiter = BackendLimiter::new(2);
        let a: SocketAddr = "127.0.0.1:1".parse().expect("addr");
        let b: SocketAddr = "127.0.0.1:2".parse().expect("addr");
        assert!(limiter.try_reserve(a));
        assert!(limiter.try_reserve(a));
        assert!(
            !limiter.try_reserve(a),
            "third connection to the same backend must wait"
        );
        assert!(limiter.try_reserve(b), "other backends are independent");
        limiter.release(a);
        assert!(limiter.try_reserve(a), "a released slot can be reused");
    }
}
