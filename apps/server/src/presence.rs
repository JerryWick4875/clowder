use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

use tokio::sync::broadcast;

/// Highest connection generation that can be persisted in the SQLite
/// `target_connection_generation` INTEGER column.
const MAX_PERSISTED_GENERATION: u64 = i64::MAX as u64;

/// Returned when a persisted connection-generation floor cannot be advanced
/// safely without overflowing or wrapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GenerationFloorError {
    floor: u64,
}

impl fmt::Display for GenerationFloorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "persisted connection generation floor {} cannot be safely incremented",
            self.floor
        )
    }
}

impl std::error::Error for GenerationFloorError {}

/// Broadcast events that keep browser sockets and daemon sockets coherent.
///
/// `Replaced` names the *previous* connection generation so only the older
/// socket closes; the newer socket's registration remains authoritative.
#[derive(Clone, Debug)]
pub enum EnvironmentEvent {
    Changed,
    Revoked(String),
    Replaced {
        environment_id: String,
        generation: u64,
    },
}

struct PresenceState {
    active: HashMap<String, u64>,
    next_generation: u64,
}

/// Tracks the single current active daemon connection for each environment.
pub struct Presence {
    state: Mutex<PresenceState>,
    events: broadcast::Sender<EnvironmentEvent>,
}

impl Default for Presence {
    fn default() -> Self {
        Self::new()
    }
}

impl Presence {
    pub fn new() -> Self {
        Self::with_next_generation(1)
    }

    /// Build a Presence whose first issued connection generation is
    /// `floor + 1`. An empty database uses `floor = 0`, preserving `new()`'s
    /// generation-1 start while a restarted server never reuses a persisted
    /// delegation target generation.
    pub fn with_initial_floor(floor: u64) -> Result<Self, GenerationFloorError> {
        let next_generation = floor
            .checked_add(1)
            .filter(|generation| *generation <= MAX_PERSISTED_GENERATION)
            .ok_or(GenerationFloorError { floor })?;
        Ok(Self::with_next_generation(next_generation))
    }

    fn with_next_generation(next_generation: u64) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            state: Mutex::new(PresenceState {
                active: HashMap::new(),
                next_generation,
            }),
            events,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EnvironmentEvent> {
        self.events.subscribe()
    }

    /// Register a newly connected daemon socket and return its generation.
    ///
    /// If an older connection for the same environment is still present, it is
    /// told to close but the environment stays online under the new generation.
    pub fn register(&self, environment_id: &str) -> u64 {
        let (generation, previous) = {
            let mut state = match self.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let generation = state.next_generation;
            assert!(
                generation <= MAX_PERSISTED_GENERATION,
                "connection generation space exhausted"
            );
            state.next_generation = generation + 1;
            let previous = state.active.insert(environment_id.to_owned(), generation);
            (generation, previous)
        };
        if let Some(previous) = previous {
            let _ = self.events.send(EnvironmentEvent::Replaced {
                environment_id: environment_id.to_owned(),
                generation: previous,
            });
        }
        let _ = self.events.send(EnvironmentEvent::Changed);
        generation
    }

    /// Remove the active connection only when `generation` is still current.
    pub fn release(&self, environment_id: &str, generation: u64) -> bool {
        let removed = {
            let mut state = match self.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            if state.active.get(environment_id) == Some(&generation) {
                state.active.remove(environment_id);
                true
            } else {
                false
            }
        };
        if removed {
            let _ = self.events.send(EnvironmentEvent::Changed);
        }
        removed
    }

    /// Revoke an environment: drop any active connection and notify daemon/browser sockets.
    pub fn revoke(&self, environment_id: &str) {
        let removed = {
            let mut state = match self.state.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            state.active.remove(environment_id).is_some()
        };
        let _ = removed;
        let _ = self
            .events
            .send(EnvironmentEvent::Revoked(environment_id.to_owned()));
        let _ = self.events.send(EnvironmentEvent::Changed);
    }

    pub fn is_online(&self, environment_id: &str) -> bool {
        let state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.active.contains_key(environment_id)
    }

    pub fn current_generation(&self, environment_id: &str) -> Option<u64> {
        let state = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        state.active.get(environment_id).copied()
    }

    /// Notify browser sockets that directory or invitation data changed.
    pub fn notify_changed(&self) {
        let _ = self.events.send(EnvironmentEvent::Changed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_generation_starts_above_persisted_floor_and_rejects_overflow() {
        let empty = Presence::with_initial_floor(0).unwrap();
        assert_eq!(empty.register("env_floor"), 1);
        assert_eq!(empty.register("env_floor"), 2);

        let default = Presence::new();
        assert_eq!(default.register("env_default"), 1);

        let floored = Presence::with_initial_floor(2).unwrap();
        assert_eq!(floored.register("env_floored"), 3);
        assert_eq!(floored.register("env_floored"), 4);
        assert_eq!(floored.current_generation("env_floored"), Some(4));

        assert!(Presence::with_initial_floor(u64::MAX).is_err());
        assert!(Presence::with_initial_floor(i64::MAX as u64).is_err());

        // The largest representable floor can issue i64::MAX once and then
        // fails closed instead of wrapping or reusing the generation.
        let at_limit = Presence::with_initial_floor(i64::MAX as u64 - 1).unwrap();
        assert_eq!(at_limit.register("env_limit"), i64::MAX as u64);
        let overflow = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            at_limit.register("env_limit")
        }));
        assert!(overflow.is_err());
        assert_eq!(
            at_limit.current_generation("env_limit"),
            Some(i64::MAX as u64)
        );
    }
}
