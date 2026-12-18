use super::config::CircuitBreakerConfig;
use super::metrics::{record_failure, record_state, record_success_rate};
use super::state::CircuitState;
use super::types::{CircuitBreakerEvent, CircuitResult};
use parking_lot::Mutex;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

pub(crate) fn log_event(
    name: &str,
    event: CircuitBreakerEvent,
    from_state: Option<CircuitState>,
    to_state: Option<CircuitState>,
    details: &str,
) {
    match event {
        CircuitBreakerEvent::StateTransition => {
            info!(
                circuit_breaker = %name,
                event = %event,
                from_state = ?from_state,
                to_state = ?to_state,
                details = %details,
                "Circuit breaker state transition"
            );
        }
        CircuitBreakerEvent::RequestRejected => {
            warn!(
                circuit_breaker = %name,
                event = %event,
                state = ?from_state,
                details = %details,
                "Circuit breaker request rejected"
            );
        }
        CircuitBreakerEvent::RequestSuccess => {
            debug!(
                circuit_breaker = %name,
                event = %event,
                state = ?from_state,
                details = %details,
                "Circuit breaker request succeeded"
            );
        }
        CircuitBreakerEvent::RequestFailure => {
            warn!(
                circuit_breaker = %name,
                event = %event,
                state = ?from_state,
                details = %details,
                "Circuit breaker request failed"
            );
        }
        CircuitBreakerEvent::CooldownElapsed => {
            info!(
                circuit_breaker = %name,
                event = %event,
                from_state = ?from_state,
                to_state = ?to_state,
                "Circuit breaker cooldown elapsed"
            );
        }
    }
}

struct BreakerState {
    state: CircuitState,
    failure_count: u64,
    success_count: u64,
    half_open_in_flight: u32,
    last_state_change: Instant,
    generation: u64,
}

enum Admission {
    Closed {
        generation: u64,
    },
    HalfOpen {
        generation: u64,
    },
    Rejected {
        reason: String,
        retry_after: Duration,
    },
}

struct HalfOpenInFlightGuard<'a> {
    state: &'a Mutex<BreakerState>,
    generation: u64,
}

impl Drop for HalfOpenInFlightGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.state.lock();
        if st.generation == self.generation {
            st.half_open_in_flight = st.half_open_in_flight.saturating_sub(1);
        }
    }
}

pub struct CircuitBreaker {
    config: CircuitBreakerConfig,
    state: Mutex<BreakerState>,
    name: String,
}

impl CircuitBreaker {
    pub fn new(name: String, config: CircuitBreakerConfig) -> Self {
        record_state(&name, CircuitState::Closed);
        debug!(
            circuit_breaker = %name,
            failure_threshold = config.failure_threshold,
            success_threshold = config.success_threshold,
            cooldown_secs = config.cooldown_duration.as_secs(),
            half_open_max_calls = config.half_open_max_calls,
            "Circuit breaker created"
        );
        Self {
            config,
            state: Mutex::new(BreakerState {
                state: CircuitState::Closed,
                failure_count: 0,
                success_count: 0,
                half_open_in_flight: 0,
                last_state_change: Instant::now(),
                generation: 0,
            }),
            name,
        }
    }

    #[must_use]
    pub fn state(&self) -> CircuitState {
        self.state.lock().state
    }

    #[must_use]
    pub fn failure_count(&self) -> u64 {
        self.state.lock().failure_count
    }

    #[must_use]
    pub fn success_count(&self) -> u64 {
        self.state.lock().success_count
    }

    #[must_use]
    pub fn half_open_in_flight(&self) -> u32 {
        self.state.lock().half_open_in_flight
    }

    #[must_use]
    pub fn time_since_last_state_change(&self) -> Duration {
        self.state.lock().last_state_change.elapsed()
    }

    pub async fn execute<F, T, Fut>(&self, request_fn: F) -> CircuitResult<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, String>>,
    {
        self.execute_with_classifier(request_fn, |_| None).await
    }

    fn try_admit(&self) -> Admission {
        let mut transition_to_half_open = false;
        let admission = {
            let mut st = self.state.lock();
            if st.state == CircuitState::Open
                && st.last_state_change.elapsed() >= self.config.cooldown_duration
            {
                st.state = CircuitState::HalfOpen;
                st.last_state_change = Instant::now();
                st.failure_count = 0;
                st.success_count = 0;
                st.half_open_in_flight = 0;
                st.generation = st.generation.wrapping_add(1);
                transition_to_half_open = true;
            }
            match st.state {
                CircuitState::Open => {
                    let elapsed = st.last_state_change.elapsed();
                    let retry_after = self.config.cooldown_duration.saturating_sub(elapsed);
                    Admission::Rejected {
                        reason: "断路器打开".to_string(),
                        retry_after,
                    }
                }
                CircuitState::HalfOpen => {
                    let max_calls = self.config.half_open_max_calls.max(1);
                    if st.half_open_in_flight >= max_calls {
                        Admission::Rejected {
                            reason: "断路器半开探测并发超限".to_string(),
                            retry_after: Duration::from_millis(50),
                        }
                    } else {
                        st.half_open_in_flight += 1;
                        Admission::HalfOpen {
                            generation: st.generation,
                        }
                    }
                }
                CircuitState::Closed => Admission::Closed {
                    generation: st.generation,
                },
            }
        };

        if transition_to_half_open {
            record_state(&self.name, CircuitState::HalfOpen);
            log_event(
                &self.name,
                CircuitBreakerEvent::CooldownElapsed,
                Some(CircuitState::Open),
                Some(CircuitState::HalfOpen),
                "Cooldown period elapsed, transitioning to half-open",
            );
        }
        if let Admission::Rejected {
            ref reason,
            retry_after,
        } = admission
        {
            let from_state = if reason.contains("半开") {
                CircuitState::HalfOpen
            } else {
                CircuitState::Open
            };
            log_event(
                &self.name,
                CircuitBreakerEvent::RequestRejected,
                Some(from_state),
                None,
                &format!("{reason}, retry after {retry_after:?}"),
            );
        }
        admission
    }

    pub async fn execute_with_classifier<F, T, Fut, C>(
        &self,
        request_fn: F,
        classify_err: C,
    ) -> CircuitResult<T>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, String>>,
        C: FnOnce(&T) -> Option<String>,
    {
        match self.try_admit() {
            Admission::Rejected {
                reason,
                retry_after,
            } => CircuitResult::Rejected {
                reason,
                retry_after,
            },
            Admission::HalfOpen { generation } => {
                let guard = HalfOpenInFlightGuard {
                    state: &self.state,
                    generation,
                };
                let result = request_fn().await;
                drop(guard);
                self.handle_outcome(result, classify_err, Some(generation))
            }
            Admission::Closed { generation } => {
                let result = request_fn().await;
                self.handle_outcome(result, classify_err, Some(generation))
            }
        }
    }

    /// Explicitly records an external failure (such as an outer timeout cancellation).
    pub fn record_failure(&self, error: &str) {
        self.settle_failure(error, None);
    }

    /// Explicitly records an external success.
    pub fn record_success(&self) {
        self.settle_success(None);
    }

    fn settle_success(&self, expected_generation: Option<u64>) {
        enum SuccessAction {
            Ignore,
            Closed,
            HalfOpenProgress {
                successes: u64,
                total_requests: u64,
                closed_now: bool,
            },
        }

        let action = {
            let mut st = self.state.lock();
            if let Some(expected) = expected_generation
                && st.generation != expected
            {
                SuccessAction::Ignore
            } else {
                match st.state {
                    CircuitState::Open => SuccessAction::Ignore,
                    CircuitState::Closed => {
                        st.failure_count = 0;
                        SuccessAction::Closed
                    }
                    CircuitState::HalfOpen => {
                        st.success_count = st.success_count.saturating_add(1);
                        let successes = st.success_count;
                        let total_requests = successes.saturating_add(st.failure_count);
                        let closed_now = successes >= self.config.success_threshold;
                        if closed_now {
                            st.state = CircuitState::Closed;
                            st.last_state_change = Instant::now();
                            st.failure_count = 0;
                            st.success_count = 0;
                            st.half_open_in_flight = 0;
                            st.generation = st.generation.wrapping_add(1);
                        }
                        SuccessAction::HalfOpenProgress {
                            successes,
                            total_requests,
                            closed_now,
                        }
                    }
                }
            }
        };

        match action {
            SuccessAction::Ignore => {}
            SuccessAction::Closed => {
                log_event(
                    &self.name,
                    CircuitBreakerEvent::RequestSuccess,
                    Some(CircuitState::Closed),
                    None,
                    "Request succeeded",
                );
            }
            SuccessAction::HalfOpenProgress {
                successes,
                total_requests,
                closed_now,
            } => {
                record_success_rate(&self.name, successes, total_requests);
                log_event(
                    &self.name,
                    CircuitBreakerEvent::RequestSuccess,
                    Some(CircuitState::HalfOpen),
                    None,
                    &format!(
                        "Test request succeeded ({}/{})",
                        successes, self.config.success_threshold
                    ),
                );
                if closed_now {
                    record_state(&self.name, CircuitState::Closed);
                    log_event(
                        &self.name,
                        CircuitBreakerEvent::StateTransition,
                        Some(CircuitState::HalfOpen),
                        Some(CircuitState::Closed),
                        &format!("Success threshold ({successes}) reached"),
                    );
                }
            }
        }
    }

    fn settle_failure(&self, error: &str, expected_generation: Option<u64>) {
        enum FailureAction {
            Ignore,
            OpenOnly,
            HalfOpenReopen,
            ClosedFailure { failures: u64, opened_now: bool },
        }

        let action = {
            let mut st = self.state.lock();
            if let Some(expected) = expected_generation
                && st.generation != expected
            {
                FailureAction::Ignore
            } else {
                match st.state {
                    CircuitState::Open => FailureAction::OpenOnly,
                    CircuitState::HalfOpen => {
                        st.state = CircuitState::Open;
                        st.last_state_change = Instant::now();
                        st.failure_count = 0;
                        st.success_count = 0;
                        st.half_open_in_flight = 0;
                        st.generation = st.generation.wrapping_add(1);
                        FailureAction::HalfOpenReopen
                    }
                    CircuitState::Closed => {
                        st.failure_count = st.failure_count.saturating_add(1);
                        let failures = st.failure_count;
                        let opened_now = failures >= self.config.failure_threshold;
                        if opened_now {
                            st.state = CircuitState::Open;
                            st.last_state_change = Instant::now();
                            st.failure_count = 0;
                            st.success_count = 0;
                            st.half_open_in_flight = 0;
                            st.generation = st.generation.wrapping_add(1);
                        }
                        FailureAction::ClosedFailure {
                            failures,
                            opened_now,
                        }
                    }
                }
            }
        };

        match action {
            FailureAction::Ignore => {}
            FailureAction::OpenOnly => {
                record_failure(&self.name, error);
            }
            FailureAction::HalfOpenReopen => {
                record_failure(&self.name, error);
                log_event(
                    &self.name,
                    CircuitBreakerEvent::RequestFailure,
                    Some(CircuitState::HalfOpen),
                    None,
                    &format!("Test request failed: {error}"),
                );
                record_state(&self.name, CircuitState::Open);
                log_event(
                    &self.name,
                    CircuitBreakerEvent::StateTransition,
                    Some(CircuitState::HalfOpen),
                    Some(CircuitState::Open),
                    "Test request failed, reopening circuit",
                );
            }
            FailureAction::ClosedFailure {
                failures,
                opened_now,
            } => {
                record_failure(&self.name, error);
                log_event(
                    &self.name,
                    CircuitBreakerEvent::RequestFailure,
                    Some(CircuitState::Closed),
                    None,
                    &format!(
                        "Request failed ({}/{})",
                        failures, self.config.failure_threshold
                    ),
                );
                if opened_now {
                    record_state(&self.name, CircuitState::Open);
                    log_event(
                        &self.name,
                        CircuitBreakerEvent::StateTransition,
                        Some(CircuitState::Closed),
                        Some(CircuitState::Open),
                        &format!("Failure threshold ({failures}) reached"),
                    );
                }
            }
        }
    }

    fn handle_outcome<T, C>(
        &self,
        result: Result<T, String>,
        classify_err: C,
        expected_generation: Option<u64>,
    ) -> CircuitResult<T>
    where
        C: FnOnce(&T) -> Option<String>,
    {
        match result {
            Ok(value) => {
                if let Some(error) = classify_err(&value) {
                    self.settle_failure(&error, expected_generation);
                } else {
                    self.settle_success(expected_generation);
                }
                CircuitResult::Success(value)
            }
            Err(error) => {
                self.settle_failure(&error, expected_generation);
                CircuitResult::Failure { error }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn open_cooldown_cas_admits_probe_and_caps_half_open_concurrency() {
        let cb = Arc::new(CircuitBreaker::new(
            "channel:ch-1".to_string(),
            CircuitBreakerConfig {
                failure_threshold: 2,
                success_threshold: 2,
                cooldown_duration: Duration::from_millis(20),
                half_open_max_calls: 2,
            },
        ));
        cb.record_failure("upstream timeout");
        assert_eq!(cb.state(), CircuitState::Closed);
        cb.record_failure("upstream timeout");
        assert_eq!(cb.state(), CircuitState::Open);

        tokio::time::sleep(Duration::from_millis(30)).await;

        let barrier = Arc::new(tokio::sync::Notify::new());
        let b1 = Arc::clone(&barrier);
        let cb1 = Arc::clone(&cb);
        let h1 = tokio::spawn(async move {
            cb1.execute(|| async move {
                b1.notified().await;
                Ok::<_, String>(1_u32)
            })
            .await
        });
        let b2 = Arc::clone(&barrier);
        let cb2 = Arc::clone(&cb);
        let h2 = tokio::spawn(async move {
            cb2.execute(|| async move {
                b2.notified().await;
                Ok::<_, String>(2_u32)
            })
            .await
        });

        while cb.half_open_in_flight() < 2 {
            tokio::task::yield_now().await;
        }
        assert_eq!(cb.state(), CircuitState::HalfOpen);

        // Third concurrent request in HalfOpen must be rejected immediately.
        let third = cb.execute(|| async { Ok::<_, String>(3_u32) }).await;
        assert!(matches!(third, CircuitResult::Rejected { .. }));

        barrier.notify_waiters();
        assert!(matches!(h1.await.expect("h1"), CircuitResult::Success(1)));
        assert!(matches!(h2.await.expect("h2"), CircuitResult::Success(2)));
        assert_eq!(cb.state(), CircuitState::Closed);
        assert_eq!(cb.half_open_in_flight(), 0);
    }

    #[tokio::test]
    async fn classified_5xx_response_trips_breaker_and_cancelled_probe_releases_slot() {
        let cb = CircuitBreaker::new(
            "channel:ch-503".to_string(),
            CircuitBreakerConfig {
                failure_threshold: 1,
                success_threshold: 1,
                cooldown_duration: Duration::from_millis(10),
                half_open_max_calls: 1,
            },
        );
        let out = cb
            .execute_with_classifier(
                || async { Ok::<u16, String>(503) },
                |status| (*status >= 500).then(|| format!("HTTP status {status}")),
            )
            .await;
        assert!(matches!(out, CircuitResult::Success(503)));
        assert_eq!(cb.state(), CircuitState::Open);

        tokio::time::sleep(Duration::from_millis(20)).await;
        // Simulate outer timeout cancelling HalfOpen probe mid-flight.
        let timed_out = tokio::time::timeout(
            Duration::from_millis(10),
            cb.execute(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                Ok::<u16, String>(200)
            }),
        )
        .await;
        assert!(timed_out.is_err());
        assert_eq!(
            cb.half_open_in_flight(),
            0,
            "dropped HalfOpen future must release in-flight slot"
        );
        cb.record_failure("upstream timeout");
        assert_eq!(cb.state(), CircuitState::Open);
    }

    #[tokio::test]
    async fn concurrent_half_open_storm_strictly_caps_in_flight_and_ignores_stale_generation() {
        let cb = Arc::new(CircuitBreaker::new(
            "channel:ch-storm".to_string(),
            CircuitBreakerConfig {
                failure_threshold: 1,
                success_threshold: 2,
                cooldown_duration: Duration::from_millis(15),
                half_open_max_calls: 2,
            },
        ));
        cb.record_failure("trip");
        assert_eq!(cb.state(), CircuitState::Open);
        tokio::time::sleep(Duration::from_millis(25)).await;

        let active = Arc::new(AtomicUsize::new(0));
        let max_seen = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..16 {
            let cb_c = Arc::clone(&cb);
            let active_c = Arc::clone(&active);
            let max_c = Arc::clone(&max_seen);
            handles.push(tokio::spawn(async move {
                cb_c.execute(|| async move {
                    let cur = active_c.fetch_add(1, Ordering::SeqCst) + 1;
                    max_c.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    active_c.fetch_sub(1, Ordering::SeqCst);
                    Ok::<_, String>(())
                })
                .await
            }));
        }
        let mut admitted = 0usize;
        for h in handles {
            if matches!(h.await.expect("join"), CircuitResult::Success(())) {
                admitted += 1;
            }
        }
        assert_eq!(admitted, 2);
        assert!(max_seen.load(Ordering::SeqCst) <= 2);
        assert_eq!(cb.state(), CircuitState::Closed);
    }
}
