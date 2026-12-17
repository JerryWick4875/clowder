use std::collections::HashMap;
use std::sync::Mutex;

use tokio::sync::broadcast;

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
        let (events, _) = broadcast::channel(256);
        Self {
            state: Mutex::new(PresenceState {
                active: HashMap::new(),
                next_generation: 1,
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
            state.next_generation = state.next_generation.saturating_add(1);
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
