use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use parking_lot::Mutex;

use crate::core::BackendId;

/// Circuit breaker states.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum CircuitState {
    /// Normal operation — requests flow through.
    Closed = 0,
    /// Backend is down — requests are immediately rejected (503).
    /// No connection attempt is made, saving the TCP connect timeout budget.
    Open = 1,
    /// Trial state — one probe request is allowed through.
    /// Success → Closed, Failure → Open.
    HalfOpen = 2,
}

impl From<u8> for CircuitState {
    fn from(v: u8) -> Self {
        match v {
            0 => CircuitState::Closed,
            1 => CircuitState::Open,
            2 => CircuitState::HalfOpen,
            _ => CircuitState::Closed,
        }
    }
}

/// Per-backend circuit breaker with atomic state.
#[derive(Debug)]
pub struct CircuitBreaker {
    state: AtomicU8,
    consecutive_failures: AtomicU32,
    last_failure_time: Mutex<Option<Instant>>,
    /// How long to stay Open before transitioning to HalfOpen.
    open_duration: Duration,
}

impl CircuitBreaker {
    pub fn new(open_duration: Duration) -> Self {
        Self {
            state: AtomicU8::new(CircuitState::Closed as u8),
            consecutive_failures: AtomicU32::new(0),
            last_failure_time: Mutex::new(None),
            open_duration,
        }
    }

    pub fn state(&self) -> CircuitState {
        let raw = self.state.load(Ordering::Acquire);
        let state = CircuitState::from(raw);

        // Auto-transition Open → HalfOpen after open_duration
        if state == CircuitState::Open {
            if let Some(last_fail) = *self.last_failure_time.lock() {
                if last_fail.elapsed() >= self.open_duration {
                    self.state
                        .store(CircuitState::HalfOpen as u8, Ordering::Release);
                    return CircuitState::HalfOpen;
                }
            }
        }

        state
    }

    /// Record a successful request. Resets the circuit to Closed.
    pub fn record_success(&self) {
        self.consecutive_failures.store(0, Ordering::Relaxed);
        self.state
            .store(CircuitState::Closed as u8, Ordering::Release);
    }

    /// Record a failure. Returns the new consecutive failure count.
    /// Transitions to Open if threshold is reached.
    pub fn record_failure(&self, threshold: u32) -> u32 {
        let count = self.consecutive_failures.fetch_add(1, Ordering::Relaxed) + 1;
        *self.last_failure_time.lock() = Some(Instant::now());

        if count >= threshold {
            self.state
                .store(CircuitState::Open as u8, Ordering::Release);
        }

        count
    }

    /// Check if a request should be allowed through.
    pub fn allow_request(&self) -> bool {
        match self.state() {
            CircuitState::Closed => true,
            CircuitState::HalfOpen => true, // Allow probe request
            CircuitState::Open => false,    // Immediately reject
        }
    }
}

/// Manages circuit breakers for all backends.
/// Uses DashMap for lock-free concurrent access.
pub struct CircuitBreakerManager {
    breakers: DashMap<BackendId, CircuitBreaker>,
    open_duration: Duration,
}

impl CircuitBreakerManager {
    pub fn new() -> Self {
        Self {
            breakers: DashMap::new(),
            open_duration: Duration::from_secs(30),
        }
    }

    pub fn with_open_duration(open_duration: Duration) -> Self {
        Self {
            breakers: DashMap::new(),
            open_duration,
        }
    }

    /// Get or create a circuit breaker for a backend.
    fn get_or_create(&self, backend_id: BackendId) -> dashmap::mapref::one::Ref<'_, BackendId, CircuitBreaker> {
        if !self.breakers.contains_key(&backend_id) {
            self.breakers
                .entry(backend_id)
                .or_insert_with(|| CircuitBreaker::new(self.open_duration));
        }
        self.breakers.get(&backend_id).unwrap()
    }

    pub fn allow_request(&self, backend_id: BackendId) -> bool {
        self.get_or_create(backend_id).allow_request()
    }

    pub fn record_success(&self, backend_id: BackendId) {
        self.get_or_create(backend_id).record_success();
    }

    pub fn record_failure(&self, backend_id: BackendId, threshold: u32) -> u32 {
        self.get_or_create(backend_id).record_failure(threshold)
    }

    pub fn state(&self, backend_id: BackendId) -> CircuitState {
        self.get_or_create(backend_id).state()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;

    #[test]
    fn test_circuit_breaker_starts_closed() {
        let cb = CircuitBreaker::new(Duration::from_secs(30));
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.allow_request());
    }

    #[test]
    fn test_circuit_opens_after_threshold() {
        let cb = CircuitBreaker::new(Duration::from_secs(30));

        // 4 failures (threshold = 5) → still closed
        for _ in 0..4 {
            cb.record_failure(5);
        }
        assert_eq!(cb.state(), CircuitState::Closed);
        assert!(cb.allow_request());

        // 5th failure → Open
        cb.record_failure(5);
        assert_eq!(cb.state(), CircuitState::Open);
        assert!(!cb.allow_request());
    }

    #[test]
    fn test_circuit_half_open_after_timeout() {
        let cb = CircuitBreaker::new(Duration::from_millis(50));

        // Trip the breaker
        for _ in 0..5 {
            cb.record_failure(5);
        }
        assert_eq!(cb.state(), CircuitState::Open);

        // Wait for open_duration
        sleep(Duration::from_millis(60));

        // Should auto-transition to HalfOpen
        assert_eq!(cb.state(), CircuitState::HalfOpen);
        assert!(cb.allow_request()); // probe allowed
    }

    #[test]
    fn test_circuit_closes_on_success() {
        let cb = CircuitBreaker::new(Duration::from_millis(10));

        // Trip the breaker
        for _ in 0..5 {
            cb.record_failure(5);
        }
        assert_eq!(cb.state(), CircuitState::Open);

        // Wait for half-open
        sleep(Duration::from_millis(15));
        assert_eq!(cb.state(), CircuitState::HalfOpen);

        // Success → Closed
        cb.record_success();
        assert_eq!(cb.state(), CircuitState::Closed);
        assert_eq!(cb.consecutive_failures.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_circuit_reopens_on_half_open_failure() {
        let cb = CircuitBreaker::new(Duration::from_millis(10));

        // Trip the breaker
        for _ in 0..5 {
            cb.record_failure(5);
        }

        // Wait for half-open
        sleep(Duration::from_millis(15));
        assert_eq!(cb.state(), CircuitState::HalfOpen);

        // Failure in half-open → back to Open
        cb.record_failure(1); // threshold of 1 since we're in half-open
        assert_eq!(cb.state(), CircuitState::Open);
    }

    #[test]
    fn test_circuit_breaker_manager() {
        let mgr = CircuitBreakerManager::with_open_duration(Duration::from_secs(30));

        // Backend 0: healthy
        assert!(mgr.allow_request(0));
        mgr.record_success(0);
        assert_eq!(mgr.state(0), CircuitState::Closed);

        // Backend 1: trip it
        for _ in 0..5 {
            mgr.record_failure(1, 5);
        }
        assert!(!mgr.allow_request(1));
        assert_eq!(mgr.state(1), CircuitState::Open);

        // Backend 0 still works
        assert!(mgr.allow_request(0));
    }
}
