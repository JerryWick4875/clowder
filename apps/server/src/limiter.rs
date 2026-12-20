use std::collections::HashMap;
use std::hash::Hash;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Outcome of checking an attempt against a fixed-window limiter.
#[derive(Debug, PartialEq, Eq)]
pub enum RateLimitDecision {
    Allowed,
    Limited { retry_after_secs: u64 },
}

struct AttemptEntry {
    window_start: Instant,
    attempts: u32,
}

struct LimiterState<K> {
    entries: HashMap<K, AttemptEntry>,
}

/// Bounded in-memory fixed-window limiter for authentication operations.
pub struct RateLimiter<K> {
    state: Mutex<LimiterState<K>>,
    limit: u32,
    window: Duration,
    max_entries: usize,
}

impl<K: Copy + Eq + Hash> RateLimiter<K> {
    pub fn new(limit: u32, window: Duration, max_entries: usize) -> Self {
        Self {
            state: Mutex::new(LimiterState {
                entries: HashMap::new(),
            }),
            limit: limit.max(1),
            window,
            max_entries: max_entries.max(1),
        }
    }

    /// Record an attempt using the limiter's default threshold.
    pub fn try_acquire(&self, key: K) -> RateLimitDecision {
        self.try_acquire_with_limit(key, self.limit)
    }

    /// Record an attempt with an operation-specific threshold. Expired windows
    /// are pruned and total entries stay bounded.
    pub fn try_acquire_with_limit(&self, key: K, limit: u32) -> RateLimitDecision {
        let limit = limit.max(1);
        let now = Instant::now();
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        state
            .entries
            .retain(|_, entry| now.duration_since(entry.window_start) < self.window);

        if let Some(entry) = state.entries.get_mut(&key) {
            if entry.attempts >= limit {
                let elapsed = now.duration_since(entry.window_start);
                let remaining = self.window.saturating_sub(elapsed);
                let retry_after_secs = remaining.as_secs().max(1);
                return RateLimitDecision::Limited { retry_after_secs };
            }
            entry.attempts = entry.attempts.saturating_add(1);
            return RateLimitDecision::Allowed;
        }

        if state.entries.len() >= self.max_entries
            && let Some(oldest) = state
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.window_start)
                .map(|(key, _)| *key)
        {
            state.entries.remove(&oldest);
        }
        state.entries.insert(
            key,
            AttemptEntry {
                window_start: now,
                attempts: 1,
            },
        );
        RateLimitDecision::Allowed
    }

    /// Clear the window for a key after successful authentication.
    pub fn reset(&self, key: K) {
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.entries.remove(&key);
    }

    #[cfg(test)]
    fn entry_count(&self) -> usize {
        self.state.lock().unwrap().entries.len()
    }
}

pub type LoginRateLimiter = RateLimiter<IpAddr>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn limiter_blocks_after_limit_and_resets_after_success() {
        let limiter = LoginRateLimiter::new(2, Duration::from_secs(60), 8);
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
        assert_eq!(limiter.try_acquire(ip), RateLimitDecision::Allowed);
        assert_eq!(limiter.try_acquire(ip), RateLimitDecision::Allowed);
        assert!(matches!(
            limiter.try_acquire(ip),
            RateLimitDecision::Limited { retry_after_secs } if retry_after_secs > 0
        ));
        limiter.reset(ip);
        assert_eq!(limiter.try_acquire(ip), RateLimitDecision::Allowed);
    }

    #[test]
    fn limiter_memory_is_bounded_when_many_addresses_attempt() {
        let limiter = LoginRateLimiter::new(3, Duration::from_secs(60), 4);
        for index in 0..100u8 {
            let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, index));
            assert_eq!(limiter.try_acquire(ip), RateLimitDecision::Allowed);
            assert!(limiter.entry_count() <= 4);
        }
        assert_eq!(limiter.entry_count(), 4);
    }
}
