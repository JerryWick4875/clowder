//! In-memory Codex frame transport for deterministic adapter tests.
//!
//! The fake transport is a system-boundary double only: tests script the
//! upstream protocol and inspect what stayed on the adapter side. It never
//! mocks the production parser, id binding or fail-closed request handling.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::adapter::AdapterFuture;

use super::types::{CodexClientError, CodexTransport};

type Responder = Box<dyn Fn(&Value, &FakeHandle) + Send + Sync>;

struct FakeInner {
    state: Mutex<FakeState>,
    ready: Condvar,
    exited: AtomicBool,
    responder: Option<Responder>,
}

#[derive(Default)]
struct FakeState {
    sent: Vec<Value>,
    inbound: VecDeque<Value>,
    closed: bool,
}

/// Test-side handle for injecting inbound frames and observing outbound ones.
#[derive(Clone)]
pub struct FakeHandle {
    inner: Arc<FakeInner>,
}

impl std::fmt::Debug for FakeHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeHandle")
            .field("sent_count", &self.sent_frames().len())
            .finish()
    }
}

impl FakeHandle {
    pub fn push_inbound(&self, frame: Value) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.inbound.push_back(frame);
        self.inner.ready.notify_all();
    }

    pub fn sent_frames(&self) -> Vec<Value> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .sent
            .clone()
    }

    /// Wait until a predicate matches the current outbound frames.
    pub fn wait_for_sent(&self, timeout: Duration, predicate: impl Fn(&[Value]) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if predicate(&state.sent) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .inner
                .ready
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
    }

    /// Simulate an abruptly exited upstream process: EOF with no clean close.
    pub fn simulate_exit(&self) {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
            state.inbound.clear();
        }
        self.inner.exited.store(true, Ordering::SeqCst);
        self.inner.ready.notify_all();
    }
}

/// In-memory transport with optional scripted responder.
pub struct FakeTransport {
    inner: Arc<FakeInner>,
    handle: FakeHandle,
}

impl std::fmt::Debug for FakeTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FakeTransport").finish()
    }
}

impl FakeTransport {
    pub fn new() -> (Arc<Self>, FakeHandle) {
        Self::with_responder(|_, _| {})
    }

    /// Build a transport whose responder sees every outbound frame after it is
    /// recorded and may call `handle.push_inbound(...)` to script replies.
    pub fn with_responder(
        responder: impl Fn(&Value, &FakeHandle) + Send + Sync + 'static,
    ) -> (Arc<Self>, FakeHandle) {
        let inner = Arc::new(FakeInner {
            state: Mutex::new(FakeState::default()),
            ready: Condvar::new(),
            exited: AtomicBool::new(false),
            responder: Some(Box::new(responder)),
        });
        let handle = FakeHandle {
            inner: Arc::clone(&inner),
        };
        (
            Arc::new(Self {
                inner,
                handle: handle.clone(),
            }),
            handle,
        )
    }

    fn responder(&self) -> Option<&Responder> {
        self.inner.responder.as_ref()
    }
}

impl CodexTransport for FakeTransport {
    fn send(&self, frame: Value) -> Result<(), CodexClientError> {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                return Err(CodexClientError::Closed);
            }
            state.sent.push(frame.clone());
        }
        self.inner.ready.notify_all();
        if let Some(responder) = self.responder() {
            responder(&frame, &self.handle);
        }
        Ok(())
    }

    fn recv(&self) -> Result<Option<Value>, CodexClientError> {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(frame) = state.inbound.pop_front() {
                return Ok(Some(frame));
            }
            if state.closed {
                return Ok(None);
            }
            state = self
                .inner
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn is_exited(&self) -> bool {
        self.inner.exited.load(Ordering::SeqCst)
    }

    fn shutdown<'a>(&'a self) -> AdapterFuture<'a, ()> {
        Box::pin(async move {
            self.stop_blocking();
        })
    }

    fn stop_blocking(&self) {
        {
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
        }
        self.inner.exited.store(true, Ordering::SeqCst);
        self.inner.ready.notify_all();
    }
}
