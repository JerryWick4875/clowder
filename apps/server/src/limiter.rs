use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Outcome of checking a login attempt against the per-source limiter.
#[derive(Debug, PartialEq, Eq)]
pub enum RateLimitDecision {
    Allowed,
    Limited { retry_after_secs: u64 },
}

struct AttemptEntry {
    window_start: Instant,
    attempts: u32,
}

struct LimiterState {
    entries: HashMap<IpAddr, AttemptEntry>,
}

/// Bounded in-memory fixed-window limiter for online password guessing.
pub struct LoginRateLimiter {
    state: Mutex<LimiterState>,
    limit: u32,
    window: Duration,
    max_entries: usize,
}

impl LoginRateLimiter {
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

    /// Record an attempt from `ip`. Expired windows are pruned and total entries
    /// stay bounded so rotating addresses cannot grow memory without limit.
    pub fn try_acquire(&self, ip: IpAddr) -> RateLimitDecision {
        let now = Instant::now();
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        state
            .entries
            .retain(|_, entry| now.duration_since(entry.window_start) < self.window);

        if let Some(entry) = state.entries.get_mut(&ip) {
            if entry.attempts >= self.limit {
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
                .map(|(ip, _)| *ip)
        {
            state.entries.remove(&oldest);
        }
        state.entries.insert(
            ip,
            AttemptEntry {
                window_start: now,
                attempts: 1,
            },
        );
        RateLimitDecision::Allowed
    }

    /// Clear the window for a source after successful authentication.
    pub fn reset(&self, ip: IpAddr) {
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.entries.remove(&ip);
    }

    #[cfg(test)]
    fn entry_count(&self) -> usize {
        self.state.lock().unwrap().entries.len()
    }
}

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
