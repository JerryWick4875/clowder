//! Private Codex 0.179.0 two-phase interrupt state machine (#109).
//!
//! ACK only proves the app-server accepted `turn/interrupt`. The turn stays in
//! `InterruptRequested` until a four-tuple-matched `turn/completed(status=
//! "interrupted")` enters `InterruptedObserved -> Cleaning`. Natural
//! `completed`/`failed` wins monotonically while `Running`/`InterruptRequested`.
//! Only authoritative interrupted completion with a verified clean descendant
//! tree may produce `Terminal(interrupted)`. Every timeout, transport error,
//! malformed ACK or residual process fails closed to `NeedsVerification` /
//! `TurnStatus::Incomplete`, and the old adapter is permanently retired.
//!
//! All diagnostics are static categories; native IDs, raw frames, stderr,
//! commands, paths and credentials never leave this module.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::broadcast;

use crate::opencode::AdapterError;

use super::types::CodexTransport;
use super::valid_opaque_id;

static NEXT_ADAPTER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_TURN_GENERATION: AtomicU64 = AtomicU64::new(1);

const WAKE_CAPACITY: usize = 64;
const SCAN_POLL: Duration = Duration::from_millis(10);

#[derive(Clone, Debug)]
pub(super) struct InterruptTimeouts {
    /// Bounded wait for a matching `turn/completed` after the ACK arrived.
    pub post_ack: Duration,
    /// Bounded SIGTERM grace for owned descendants.
    pub term_wait: Duration,
    /// Bounded SIGKILL/reap grace for owned descendants.
    pub kill_wait: Duration,
    /// Bounded final rescan window used by `second_boundary_cleanup` (never
    /// unbounded).
    pub rescan_wait: Duration,
}

impl Default for InterruptTimeouts {
    fn default() -> Self {
        Self {
            post_ack: Duration::from_secs(5),
            term_wait: Duration::from_secs(1),
            kill_wait: Duration::from_secs(1),
            rescan_wait: Duration::from_millis(250),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CleanupTrigger {
    /// Authoritative matching `turn/completed(status="interrupted")`.
    AuthoritativeInterrupted,
    /// First wait (JSON-RPC ACK) timed out.
    AckTimeout,
    /// ACK transport closed, write failed or response was malformed.
    TransportFailed,
    /// ACK arrived, but no matching `turn/completed` arrived before deadline.
    PostAckTimeout,
}

impl CleanupTrigger {
    fn diagnostic(self) -> InterruptDiagnostic {
        match self {
            Self::AuthoritativeInterrupted => InterruptDiagnostic::ProcessResidual,
            Self::AckTimeout | Self::PostAckTimeout => InterruptDiagnostic::InterruptTimeout,
            Self::TransportFailed => InterruptDiagnostic::TransportFailed,
        }
    }
}

/// Private interruption diagnostic. `code()` is the only string allowed into
/// private errors/evidence; it never carries native IDs or raw payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InterruptDiagnostic {
    InterruptTimeout,
    TransportFailed,
    ProcessResidual,
    SnapshotUnavailable,
    Conflict,
}

impl InterruptDiagnostic {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::InterruptTimeout => "interrupt_timeout",
            Self::TransportFailed => "transport_failed",
            Self::ProcessResidual => "process_residual",
            Self::SnapshotUnavailable => "snapshot_unavailable",
            Self::Conflict => "conflict",
        }
    }
}

/// Private outcome projected at the frozen `CodexTurn` seam. `NeedsVerification`
/// maps to the existing public verification reason whitelist and
/// `TurnStatus::Incomplete`; it never emits `ExecutionInterrupted`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InterruptOutcome {
    TerminalInterrupted,
    NeedsVerification(InterruptDiagnostic),
}

impl InterruptOutcome {
    pub(super) fn public_verification_reason(self) -> Option<&'static str> {
        match self {
            Self::TerminalInterrupted => None,
            Self::NeedsVerification(_) => Some("snapshot_unavailable"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InterruptGate {
    AcceptedNew { generation: u64 },
    DuplicateAccepted,
    NotActive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AckFailureDecision {
    /// This caller claimed the bounded cleaning and must run it.
    RunCleanup,
    /// A natural completed/failed or terminal outcome already settled the
    /// turn; no cleanup/error is needed from this late ACK failure.
    NaturalSettled,
    /// Another task claimed the bounded cleaning; wait for its private outcome
    /// so late ACK failures stay consistent with the settled turn.
    WaitCleanup,
    /// No matching in-flight interrupt request remains.
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TransportFailureDecision {
    /// This caller claimed the bounded cleaning and must run it.
    RunCleanup,
    /// Another task already claimed the bounded cleaning; wait for its outcome.
    WaitCleanup,
    /// The active turn is not in an interrupt cleanup state; preserve the
    /// original non-interrupt fail-closed stream handling.
    NotInterruptRequested,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnDirective {
    /// Keep polling notifications; no interrupt deadline is pending.
    Continue,
    /// Wait for notifications/coordinator wake; optional post-ACK deadline.
    Wait(Option<Instant>),
    /// This turn claimed the bounded cleanup and must run it asynchronously.
    RunCleanup,
    /// Another task is running the cleanup; wait for its coordinator wake.
    WaitCleanup,
    /// A terminal outcome is ready to project exactly once.
    Settled(InterruptOutcome),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Running,
    InterruptRequested {
        ack_received: bool,
        deadline: Option<Instant>,
    },
    InterruptedObserved,
    Cleaning(CleanupTrigger),
    NaturalTerminal,
    TerminalInterrupted,
    NeedsVerification(InterruptDiagnostic),
}

impl Phase {
    fn is_terminal_like(self) -> bool {
        matches!(
            self,
            Self::NaturalTerminal | Self::TerminalInterrupted | Self::NeedsVerification(_)
        )
    }
}

struct ActiveTurn {
    generation: u64,
    adapter_id: u64,
    session_id: String,
    turn_handle: String,
    phase: Phase,
    cleanup_claimed: bool,
    outcome_delivered: bool,
}

struct CoordinatorInner {
    retired: bool,
    active: Option<ActiveTurn>,
    timeouts: InterruptTimeouts,
    /// Test-only signal exemption; production is always empty. A skipped pid
    /// (and its independent pgid) stays alive so residual handling can be
    /// verified deterministically with real controlled processes.
    skip_signal_pids: HashSet<u32>,
    leader: Option<ProcessIdentity>,
    /// Controlled per-session root(s); descendants inherit controlled
    /// HOME/CODEX_HOME/TMPDIR/XDG paths below this root even after re-parent.
    owned_roots: Vec<PathBuf>,
}

/// Private coordinator for adapter identity, monotonic per-turn generations
/// and the two-phase interrupt state machine.
pub(super) struct InterruptCoordinator {
    inner: Mutex<CoordinatorInner>,
    wake: broadcast::Sender<()>,
    transport: Arc<dyn CodexTransport>,
    adapter_id: u64,
}

impl std::fmt::Debug for InterruptCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let inner = self.lock();
        f.debug_struct("InterruptCoordinator")
            .field("adapter_id", &self.adapter_id)
            .field("retired", &inner.retired)
            .field("has_active_turn", &inner.active.is_some())
            .finish()
    }
}

impl InterruptCoordinator {
    pub(super) fn new(transport: Arc<dyn CodexTransport>, owned_root: PathBuf) -> Self {
        let adapter_id = NEXT_ADAPTER_ID.fetch_add(1, Ordering::SeqCst);
        let leader = transport.pid().and_then(read_process_identity);
        let (wake, _) = broadcast::channel(WAKE_CAPACITY);
        Self {
            inner: Mutex::new(CoordinatorInner {
                retired: false,
                active: None,
                timeouts: InterruptTimeouts::default(),
                skip_signal_pids: HashSet::new(),
                leader,
                owned_roots: vec![owned_root],
            }),
            wake,
            transport,
            adapter_id,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CoordinatorInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn notify(&self) {
        let _ = self.wake.send(());
    }

    pub(super) fn subscribe(&self) -> broadcast::Receiver<()> {
        self.wake.subscribe()
    }

    pub(super) fn configure_test_seams(
        &self,
        post_ack_ms: u64,
        term_wait_ms: u64,
        kill_wait_ms: u64,
        rescan_ms: u64,
        skipped_pids: &[u32],
    ) {
        let mut inner = self.lock();
        inner.timeouts = InterruptTimeouts {
            post_ack: Duration::from_millis(post_ack_ms.max(1)),
            term_wait: Duration::from_millis(term_wait_ms.max(1)),
            kill_wait: Duration::from_millis(kill_wait_ms.max(1)),
            rescan_wait: Duration::from_millis(rescan_ms.max(1)),
        };
        inner.skip_signal_pids = skipped_pids.iter().copied().collect();
    }

    pub(super) fn mark_retired(&self) {
        self.lock().retired = true;
        self.notify();
    }

    /// Bind the confirmed native turn id after `turn/start` returned its id.
    /// Every accepted turn receives a fresh monotonic generation.
    pub(super) fn bind_turn(
        &self,
        session_id: &str,
        turn_handle: &str,
    ) -> Result<u64, AdapterError> {
        if !valid_opaque_id(session_id) || !valid_opaque_id(turn_handle) {
            return Err(AdapterError::Protocol(
                "codex interrupt binding id is invalid".into(),
            ));
        }
        let mut inner = self.lock();
        if inner.retired {
            return Err(AdapterError::Unknown(
                "codex adapter was stopped after fail-closed cleanup".into(),
            ));
        }
        if let Some(active) = inner.active.as_ref()
            && !active.phase.is_terminal_like()
        {
            return Err(AdapterError::Unsupported(
                "codex active-turn steer is unsupported (supports_steer=false)".into(),
            ));
        }
        let generation = NEXT_TURN_GENERATION.fetch_add(1, Ordering::SeqCst);
        inner.active = Some(ActiveTurn {
            generation,
            adapter_id: self.adapter_id,
            session_id: session_id.to_owned(),
            turn_handle: turn_handle.to_owned(),
            phase: Phase::Running,
            cleanup_claimed: false,
            outcome_delivered: false,
        });
        self.notify();
        Ok(generation)
    }

    pub(super) fn release_turn(&self, generation: u64, session_id: &str, turn_handle: &str) {
        let mut inner = self.lock();
        let matches = inner.active.as_ref().is_some_and(|active| {
            active.generation == generation
                && active.adapter_id == self.adapter_id
                && active.session_id == session_id
                && active.turn_handle == turn_handle
        });
        if matches {
            inner.active = None;
            self.notify();
        }
    }

    /// Private interrupt gate. The frozen `AgentAdapter::interrupt` signature
    /// carries no generation: stale handles and generations simply do not
    /// match the single active binding and return `NotActive` (`Ok(false)`),
    /// with zero upstream request and no effect on a newer turn/adapter.
    pub(super) fn gate_interrupt(&self, session_id: &str, turn_handle: &str) -> InterruptGate {
        let mut inner = self.lock();
        if inner.retired {
            return InterruptGate::NotActive;
        }
        let Some(active) = inner.active.as_mut() else {
            return InterruptGate::NotActive;
        };
        if active.adapter_id != self.adapter_id
            || active.session_id != session_id
            || active.turn_handle != turn_handle
        {
            return InterruptGate::NotActive;
        }
        match active.phase {
            Phase::Running => {
                active.phase = Phase::InterruptRequested {
                    ack_received: false,
                    deadline: None,
                };
                let generation = active.generation;
                self.notify();
                InterruptGate::AcceptedNew { generation }
            }
            Phase::InterruptRequested { .. } | Phase::InterruptedObserved | Phase::Cleaning(_) => {
                InterruptGate::DuplicateAccepted
            }
            Phase::NaturalTerminal | Phase::TerminalInterrupted | Phase::NeedsVerification(_) => {
                InterruptGate::NotActive
            }
        }
    }

    /// First ACK wait succeeded with `result` a JSON object. Record the private
    /// `ack_received` flag and arm the bounded post-ACK deadline; stay in
    /// `InterruptRequested` until an authoritative matching interrupted
    /// completion arrives.
    pub(super) fn ack_received(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
    ) -> bool {
        let mut inner = self.lock();
        let post_ack = inner.timeouts.post_ack;
        let Some(active) = matching_active_mut(
            &mut inner,
            &self.adapter_id,
            generation,
            session_id,
            turn_handle,
        ) else {
            return false;
        };
        match active.phase {
            Phase::InterruptRequested {
                ack_received: false,
                ..
            } => {
                active.phase = Phase::InterruptRequested {
                    ack_received: true,
                    deadline: Some(Instant::now() + post_ack),
                };
                self.notify();
                true
            }
            _ => false,
        }
    }

    /// ACK timeout/transport failure/malformed response. Natural terminal wins
    /// if it already arrived; an authoritative interrupted completion already
    /// observed takes over the same bounded cleaning; otherwise transition
    /// `InterruptRequested -> Cleaning` and let this caller run the cleanup.
    pub(super) fn begin_ack_failure_cleanup(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
        trigger: CleanupTrigger,
    ) -> AckFailureDecision {
        let mut inner = self.lock();
        let Some(active) = matching_active_mut(
            &mut inner,
            &self.adapter_id,
            generation,
            session_id,
            turn_handle,
        ) else {
            return AckFailureDecision::Unavailable;
        };
        match active.phase {
            Phase::InterruptRequested { .. } => {
                active.phase = Phase::Cleaning(trigger);
                active.cleanup_claimed = true;
                active.outcome_delivered = false;
                self.notify();
                AckFailureDecision::RunCleanup
            }
            Phase::InterruptedObserved => {
                // An authoritative interrupted completion already arrived; a
                // late ACK failure shares the same private cleaning path.
                active.phase = Phase::Cleaning(CleanupTrigger::AuthoritativeInterrupted);
                active.cleanup_claimed = true;
                active.outcome_delivered = false;
                self.notify();
                AckFailureDecision::RunCleanup
            }
            Phase::Cleaning(_) => {
                if active.cleanup_claimed {
                    AckFailureDecision::WaitCleanup
                } else {
                    active.cleanup_claimed = true;
                    active.outcome_delivered = false;
                    self.notify();
                    AckFailureDecision::RunCleanup
                }
            }
            Phase::NaturalTerminal | Phase::TerminalInterrupted => {
                AckFailureDecision::NaturalSettled
            }
            Phase::NeedsVerification(_) => AckFailureDecision::WaitCleanup,
            Phase::Running => AckFailureDecision::Unavailable,
        }
    }

    /// Notifications stream `Closed`/`Lagged` while this turn is in
    /// `InterruptRequested` must enter the same bounded coordinator cleanup
    /// instead of the non-interrupt transport fail-closed shortcut (#109).
    pub(super) fn begin_transport_failure_cleanup(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
    ) -> TransportFailureDecision {
        let mut inner = self.lock();
        let Some(active) = matching_active_mut(
            &mut inner,
            &self.adapter_id,
            generation,
            session_id,
            turn_handle,
        ) else {
            return TransportFailureDecision::NotInterruptRequested;
        };
        match active.phase {
            Phase::InterruptRequested { .. } => {
                active.phase = Phase::Cleaning(CleanupTrigger::TransportFailed);
                active.cleanup_claimed = true;
                active.outcome_delivered = false;
                self.notify();
                TransportFailureDecision::RunCleanup
            }
            Phase::Cleaning(_) => {
                if active.cleanup_claimed {
                    TransportFailureDecision::WaitCleanup
                } else {
                    active.cleanup_claimed = true;
                    active.outcome_delivered = false;
                    self.notify();
                    TransportFailureDecision::RunCleanup
                }
            }
            _ => TransportFailureDecision::NotInterruptRequested,
        }
    }

    /// `turn_deadline` elapsed while this turn is in `InterruptRequested` (or
    /// already cleaning). Route through the bounded coordinator cleanup instead
    /// of the non-interrupt fail-closed shortcut so descendant cleanup and
    /// outcome settlement are never skipped (#183).
    pub(super) fn begin_turn_timeout_cleanup(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
    ) -> TransportFailureDecision {
        let mut inner = self.lock();
        let Some(active) = matching_active_mut(
            &mut inner,
            &self.adapter_id,
            generation,
            session_id,
            turn_handle,
        ) else {
            return TransportFailureDecision::NotInterruptRequested;
        };
        match active.phase {
            Phase::InterruptRequested { .. } => {
                active.phase = Phase::Cleaning(CleanupTrigger::PostAckTimeout);
                active.cleanup_claimed = true;
                active.outcome_delivered = false;
                self.notify();
                TransportFailureDecision::RunCleanup
            }
            Phase::Cleaning(_) => {
                if active.cleanup_claimed {
                    TransportFailureDecision::WaitCleanup
                } else {
                    active.cleanup_claimed = true;
                    active.outcome_delivered = false;
                    self.notify();
                    TransportFailureDecision::RunCleanup
                }
            }
            _ => TransportFailureDecision::NotInterruptRequested,
        }
    }

    /// Wait until a claimed private cleanup settles, bounded by the configured
    /// cleanup timeouts plus a small scheduler margin.
    pub(super) async fn wait_for_cleanup_outcome(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
    ) -> Option<InterruptOutcome> {
        let mut wake = self.subscribe();
        let deadline = {
            let inner = self.lock();
            Instant::now()
                + inner.timeouts.post_ack
                + inner.timeouts.term_wait
                + inner.timeouts.kill_wait
                + inner.timeouts.rescan_wait
                + Duration::from_millis(500)
        };
        loop {
            {
                let inner = self.lock();
                let active = inner.active.as_ref()?;
                if active.adapter_id != self.adapter_id
                    || active.generation != generation
                    || active.session_id != session_id
                    || active.turn_handle != turn_handle
                {
                    return None;
                }
                match active.phase {
                    Phase::Cleaning(_) | Phase::InterruptedObserved => {}
                    Phase::TerminalInterrupted => {
                        return Some(InterruptOutcome::TerminalInterrupted);
                    }
                    Phase::NeedsVerification(diagnostic) => {
                        return Some(InterruptOutcome::NeedsVerification(diagnostic));
                    }
                    Phase::NaturalTerminal | Phase::Running | Phase::InterruptRequested { .. } => {
                        return None;
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            match tokio::time::timeout(deadline.saturating_duration_since(now), wake.recv()).await {
                Ok(Ok(())) | Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return None,
            }
        }
    }

    /// Natural `completed`/`failed` wins monotonically only while `Running` or
    /// `InterruptRequested`; later/late notifications cannot overwrite it.
    pub(super) fn note_natural_terminal(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
    ) -> bool {
        let mut inner = self.lock();
        let Some(active) = matching_active_mut(
            &mut inner,
            &self.adapter_id,
            generation,
            session_id,
            turn_handle,
        ) else {
            return false;
        };
        match active.phase {
            Phase::Running | Phase::InterruptRequested { .. } => {
                active.phase = Phase::NaturalTerminal;
                self.notify();
                true
            }
            _ => false,
        }
    }

    /// Matching four-tuple `turn/completed(status="interrupted")` enters
    /// `InterruptedObserved` only. The async `Cleaning` transition happens on
    /// the turn's next_event poll; never directly emit a terminal here.
    pub(super) fn note_interrupted_observed(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
    ) -> bool {
        let mut inner = self.lock();
        let Some(active) = matching_active_mut(
            &mut inner,
            &self.adapter_id,
            generation,
            session_id,
            turn_handle,
        ) else {
            return false;
        };
        match active.phase {
            Phase::Running | Phase::InterruptRequested { .. } => {
                active.phase = Phase::InterruptedObserved;
                self.notify();
                true
            }
            _ => false,
        }
    }

    pub(super) fn turn_directive(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
    ) -> TurnDirective {
        let mut inner = self.lock();
        let Some(active) = matching_active_mut(
            &mut inner,
            &self.adapter_id,
            generation,
            session_id,
            turn_handle,
        ) else {
            return TurnDirective::Continue;
        };
        match active.phase {
            Phase::InterruptedObserved => {
                // Explicit asynchronous observation -> cleaning transition.
                active.phase = Phase::Cleaning(CleanupTrigger::AuthoritativeInterrupted);
                active.cleanup_claimed = true;
                self.notify();
                TurnDirective::RunCleanup
            }
            Phase::Cleaning(_) => {
                if !active.cleanup_claimed {
                    active.cleanup_claimed = true;
                    self.notify();
                    TurnDirective::RunCleanup
                } else {
                    TurnDirective::WaitCleanup
                }
            }
            Phase::InterruptRequested {
                ack_received: true,
                deadline: Some(deadline),
            } if Instant::now() >= deadline => {
                active.phase = Phase::Cleaning(CleanupTrigger::PostAckTimeout);
                active.cleanup_claimed = true;
                active.outcome_delivered = false;
                self.notify();
                TurnDirective::RunCleanup
            }
            Phase::InterruptRequested {
                ack_received: true,
                deadline,
            } => TurnDirective::Wait(deadline),
            Phase::InterruptRequested {
                ack_received: false,
                ..
            } => TurnDirective::Wait(None),
            Phase::NaturalTerminal => TurnDirective::Continue,
            Phase::TerminalInterrupted => {
                if active.outcome_delivered {
                    TurnDirective::Wait(None)
                } else {
                    active.outcome_delivered = true;
                    TurnDirective::Settled(InterruptOutcome::TerminalInterrupted)
                }
            }
            Phase::NeedsVerification(diagnostic) => {
                if active.outcome_delivered {
                    TurnDirective::Wait(None)
                } else {
                    active.outcome_delivered = true;
                    TurnDirective::Settled(InterruptOutcome::NeedsVerification(diagnostic))
                }
            }
            Phase::Running => TurnDirective::Continue,
        }
    }

    pub(super) fn is_cleaning_or_settled(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
    ) -> bool {
        let inner = self.lock();
        inner.active.as_ref().is_some_and(|active| {
            active.adapter_id == self.adapter_id
                && active.generation == generation
                && active.session_id == session_id
                && active.turn_handle == turn_handle
                && matches!(
                    active.phase,
                    Phase::InterruptedObserved
                        | Phase::Cleaning(_)
                        | Phase::NaturalTerminal
                        | Phase::TerminalInterrupted
                        | Phase::NeedsVerification(_)
                )
        })
    }

    /// Execute the bounded cleanup claimed by this caller and settle the
    /// private outcome. Must be called without holding the coordinator lock.
    pub(super) async fn run_claimed_cleanup(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
        cleanup: &super::FailClosedScope,
    ) -> InterruptOutcome {
        let (trigger, leader_hint, timeouts, skip, owned_roots) = {
            let mut inner = self.lock();
            let trigger = matching_active_mut(
                &mut inner,
                &self.adapter_id,
                generation,
                session_id,
                turn_handle,
            )
            .and_then(|active| match active.phase {
                Phase::Cleaning(trigger) => Some(trigger),
                _ => None,
            })
            .unwrap_or(CleanupTrigger::TransportFailed);
            (
                trigger,
                inner.leader,
                inner.timeouts.clone(),
                inner.skip_signal_pids.clone(),
                inner.owned_roots.clone(),
            )
        };
        let current_pid = self.transport.pid();
        let outcome = cleanup_flow(
            trigger,
            leader_hint,
            current_pid,
            &timeouts,
            &skip,
            &owned_roots,
            cleanup,
        )
        .await;
        if trigger == CleanupTrigger::AuthoritativeInterrupted
            && outcome == InterruptOutcome::TerminalInterrupted
            && cleanup.is_retired()
        {
            self.finish_cleanup_outcome(
                generation,
                session_id,
                turn_handle,
                InterruptOutcome::NeedsVerification(InterruptDiagnostic::Conflict),
            );
            return InterruptOutcome::NeedsVerification(InterruptDiagnostic::Conflict);
        }
        self.finish_cleanup_outcome(generation, session_id, turn_handle, outcome);
        outcome
    }

    fn finish_cleanup_outcome(
        &self,
        generation: u64,
        session_id: &str,
        turn_handle: &str,
        outcome: InterruptOutcome,
    ) {
        let mut inner = self.lock();
        if let Some(active) = matching_active_mut(
            &mut inner,
            &self.adapter_id,
            generation,
            session_id,
            turn_handle,
        ) {
            active.cleanup_claimed = false;
            active.outcome_delivered = false;
            active.phase = match outcome {
                InterruptOutcome::TerminalInterrupted => Phase::TerminalInterrupted,
                InterruptOutcome::NeedsVerification(diagnostic) => {
                    Phase::NeedsVerification(diagnostic)
                }
            };
            self.notify();
        }
    }
}

fn matching_active_mut<'a>(
    inner: &'a mut CoordinatorInner,
    adapter_id: &u64,
    generation: u64,
    session_id: &str,
    turn_handle: &str,
) -> Option<&'a mut ActiveTurn> {
    let active = inner.active.as_mut()?;
    if active.adapter_id != *adapter_id
        || active.generation != generation
        || active.session_id != session_id
        || active.turn_handle != turn_handle
    {
        return None;
    }
    Some(active)
}

// ---------------------------------------------------------------------------
// Bounded process tree snapshot / cleanup
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ProcessIdentity {
    pid: u32,
    start_time: u64,
    pgid: u32,
}

#[derive(Clone, Copy, Debug)]
struct TrackedProcess {
    start_time: u64,
}

fn current_self_pgid() -> u32 {
    #[cfg(unix)]
    {
        unsafe { libc::getpgrp() as u32 }
    }
    #[cfg(not(unix))]
    {
        0
    }
}

#[derive(Debug)]
struct ProcessSnapshot {
    leader_pid: u32,
    leader_start_time: u64,
    leader_pgid: u32,
    /// False when the recorded leader identity no longer names a live process
    /// at snapshot capture (crash/exit before cleaning). Such a turn always
    /// fails closed to `NeedsVerification`, never `TerminalInterrupted`.
    leader_alive_at_capture: bool,
    /// Sticky for the snapshot's lifetime: a process holding `leader_pid`
    /// with a start_time different from the recorded leader was observed by
    /// any read path (`observe_leader_entry`: full scans and the single
    /// post-shutdown read), whatever its state (alive, zombie or dead). The
    /// PID was reused, so the isolated leader pgid may now be the reusing
    /// process' own group; it must never attribute new processes again,
    /// even after the reuser is reaped or disappears and only its former
    /// group members remain. Confirmed identities already in `tracked` and
    /// controlled-env attribution are unaffected.
    leader_identity_conflict: bool,
    tracked: HashMap<u32, TrackedProcess>,
    owned_roots: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug)]
struct ProcEntry {
    pid: u32,
    ppid: u32,
    pgid: u32,
    state: char,
    start_time: u64,
}

impl ProcEntry {
    fn alive(&self) -> bool {
        self.state != 'Z' && self.state != 'X'
    }
}

/// Parse `/proc/<pid>/stat` by splitting at the **last** `)` because `comm`
/// may contain spaces and parentheses. Fields after `)` start at field 3
/// (`state`, `ppid`, `pgrp`, ...); `starttime` is field 22 (index 19).
fn parse_proc_stat(pid: u32, content: &str) -> Option<ProcEntry> {
    let close = content.rfind(')')?;
    let rest = content.get(close + 1..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    if fields.len() < 20 {
        return None;
    }
    let state = fields[0].chars().next()?;
    let ppid = fields[1].parse().ok()?;
    let pgid = fields[2].parse().ok()?;
    let start_time = fields[19].parse().ok()?;
    Some(ProcEntry {
        pid,
        ppid,
        pgid,
        state,
        start_time,
    })
}

fn read_proc_entry(pid: u32) -> Option<ProcEntry> {
    let content = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(pid, &content)
}

fn read_process_identity(pid: u32) -> Option<ProcessIdentity> {
    let entry = read_proc_entry(pid)?;
    if !entry.alive() {
        return None;
    }
    Some(ProcessIdentity {
        pid,
        start_time: entry.start_time,
        pgid: entry.pgid,
    })
}

fn read_all_proc() -> HashMap<u32, ProcEntry> {
    let mut entries = HashMap::new();
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return entries;
    };
    for entry in dir.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        if let Some(parsed) = read_proc_entry(pid) {
            entries.insert(pid, parsed);
        }
    }
    entries
}

/// The one place that interprets whatever process currently holds
/// `snapshot.leader_pid`, for every read path: the full scans
/// (`capture_snapshot`, `merge_descendants`, `refresh_live`) and the single
/// post-shutdown read (`reinclude_leader_after_shutdown`). A different
/// `start_time` proves the PID was reused and is recorded permanently
/// whatever the state (`S`, `Z` or `X`): the reuser may be reaped before the
/// next scan, which must not then re-enable the isolated leader pgid
/// attribution (#183). Returns true only for the recorded leader itself,
/// still alive.
fn observe_leader_entry(snapshot: &mut ProcessSnapshot, entry: &ProcEntry) -> bool {
    if entry.start_time != snapshot.leader_start_time {
        snapshot.leader_identity_conflict = true;
        return false;
    }
    entry.alive()
}

fn capture_snapshot(
    identity: Option<ProcessIdentity>,
    current_pid: Option<u32>,
    owned_roots: &[PathBuf],
) -> Option<ProcessSnapshot> {
    // Only a turn with no recorded real leader identity (e.g. a fake transport
    // without a process) is snapshot-unavailable. A recorded identity whose
    // process already exited still yields a snapshot over the recorded
    // pid/start_time/pgid plus owned roots so orphans can be scanned safely.
    let identity = identity.or_else(|| current_pid.and_then(read_process_identity))?;
    let entries = read_all_proc();
    let mut snapshot = ProcessSnapshot {
        leader_pid: identity.pid,
        leader_start_time: identity.start_time,
        leader_pgid: identity.pgid,
        leader_alive_at_capture: false,
        leader_identity_conflict: false,
        tracked: HashMap::new(),
        owned_roots: owned_roots.to_vec(),
    };
    if let Some(entry) = entries.get(&identity.pid)
        && observe_leader_entry(&mut snapshot, entry)
    {
        snapshot.leader_alive_at_capture = true;
        snapshot.leader_pgid = entry.pgid;
    }
    merge_descendants(&mut snapshot, &entries);
    Some(snapshot)
}

fn merge_descendants(snapshot: &mut ProcessSnapshot, entries: &HashMap<u32, ProcEntry>) {
    let self_pid = std::process::id();
    let self_pgid = current_self_pgid();
    let leader_alive = match entries.get(&snapshot.leader_pid) {
        Some(entry) => observe_leader_entry(snapshot, entry),
        None => false,
    };
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for entry in entries.values() {
        if entry.pid == snapshot.leader_pid || entry.pid == self_pid {
            continue;
        }
        children.entry(entry.ppid).or_default().push(entry.pid);
    }
    let mut stack = Vec::new();
    let mut visited = HashSet::new();
    if leader_alive {
        stack.push(snapshot.leader_pid);
        visited.insert(snapshot.leader_pid);
    }
    // Tracked live processes are BFS seeds even when re-parented to pid 1 or
    // when the leader is already gone, so their newly spawned children remain
    // attributable by the ppid chain.
    let tracked_seeds: Vec<u32> = snapshot
        .tracked
        .iter()
        .filter_map(|(&pid, tracked)| {
            if pid == self_pid {
                return None;
            }
            entries
                .get(&pid)
                .filter(|entry| entry.start_time == tracked.start_time && entry.alive())
                .map(|_| pid)
        })
        .collect();
    for pid in tracked_seeds {
        if visited.insert(pid) {
            stack.push(pid);
        }
    }
    // Re-parent/re-exec hardening: `owned_roots` catches controlled-env
    // orphans on any pgid; the isolated leader pgid is attributed only when it
    // is genuinely its own group (pgid == leader pid, > 1, not ours, and no
    // leader identity conflict was ever observed in this snapshot). Newly
    // discovered seeds share the same BFS pass so their children/grandchildren
    // are expanded in a single call.
    let isolated_leader_pgid = !snapshot.leader_identity_conflict
        && snapshot.leader_pgid == snapshot.leader_pid
        && snapshot.leader_pgid > 1
        && snapshot.leader_pgid != self_pgid;
    for (&pid, entry) in entries {
        if pid == snapshot.leader_pid || pid == self_pid || !entry.alive() {
            continue;
        }
        let same_isolated_pgid = isolated_leader_pgid
            && entry.pgid == snapshot.leader_pgid
            && entry.start_time >= snapshot.leader_start_time;
        if same_isolated_pgid || proc_has_controlled_env(pid, &snapshot.owned_roots) {
            snapshot.tracked.entry(pid).or_insert(TrackedProcess {
                start_time: entry.start_time,
            });
            if visited.insert(pid) {
                stack.push(pid);
            }
        }
    }
    while let Some(parent) = stack.pop() {
        let Some(next) = children.get(&parent) else {
            continue;
        };
        for &pid in next {
            if pid == self_pid || !visited.insert(pid) {
                continue;
            }
            stack.push(pid);
            if let Some(entry) = entries.get(&pid)
                && entry.alive()
            {
                snapshot.tracked.entry(pid).or_insert(TrackedProcess {
                    start_time: entry.start_time,
                });
            }
        }
    }
}

fn proc_has_controlled_env(pid: u32, roots: &[PathBuf]) -> bool {
    if roots.is_empty() {
        return false;
    }
    let Ok(file) = std::fs::File::open(format!("/proc/{pid}/environ")) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.take(64 * 1024).read_to_end(&mut bytes).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let root_bytes: Vec<&[u8]> = roots
            .iter()
            .map(|root| root.as_os_str().as_bytes())
            .collect();
        for entry in bytes.split(|byte| *byte == 0) {
            let Some(eq) = entry.iter().position(|byte| *byte == b'=') else {
                continue;
            };
            let key = &entry[..eq];
            if !matches!(
                key,
                b"HOME"
                    | b"CODEX_HOME"
                    | b"TMPDIR"
                    | b"XDG_CONFIG_HOME"
                    | b"XDG_CACHE_HOME"
                    | b"XDG_DATA_HOME"
                    | b"XDG_STATE_HOME"
            ) {
                continue;
            }
            let value = &entry[eq + 1..];
            for root in &root_bytes {
                if value.starts_with(root)
                    && (value.len() == root.len() || value.get(root.len()) == Some(&b'/'))
                {
                    return true;
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = bytes;
    false
}

fn refresh_live(
    snapshot: &mut ProcessSnapshot,
    entries: &HashMap<u32, ProcEntry>,
) -> HashMap<u32, ProcEntry> {
    if let Some(leader) = entries.get(&snapshot.leader_pid)
        && observe_leader_entry(snapshot, leader)
    {
        snapshot.leader_pgid = leader.pgid;
    }
    // Incremental safe discovery runs on every refresh regardless of whether
    // the leader is still alive: leader/tracked ppid seeds, isolated leader
    // pgid and controlled-env orphans (including post-shutdown descendants).
    merge_descendants(snapshot, entries);
    let mut live = HashMap::new();
    let tracked: Vec<(u32, TrackedProcess)> = snapshot
        .tracked
        .iter()
        .map(|(pid, tracked)| (*pid, *tracked))
        .collect();
    for (pid, tracked) in tracked {
        if let Some(entry) = entries.get(&pid) {
            if entry.start_time != tracked.start_time {
                continue;
            }
            if entry.alive() {
                live.insert(pid, *entry);
            } else if entry.state == 'Z' {
                // A zombie is an exited child pending reap, never live residual.
                reap_if_child(pid);
            }
        }
    }
    live
}

fn reap_if_child(pid: u32) {
    #[cfg(unix)]
    unsafe {
        let mut status = 0;
        let _ = libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

fn collect_signal_targets(
    snapshot: &ProcessSnapshot,
    live: &HashMap<u32, ProcEntry>,
    skip: &HashSet<u32>,
) -> (Vec<u32>, Vec<u32>) {
    let self_pid = std::process::id();
    let self_pgid = current_self_pgid();
    let skip_pgids: HashSet<u32> = live
        .iter()
        .filter(|(pid, _)| skip.contains(pid))
        .map(|(_, entry)| entry.pgid)
        .collect();
    let mut pids = Vec::new();
    let mut pgids = HashSet::new();
    for (&pid, entry) in live {
        if pid == self_pid {
            continue;
        }
        // A test-exempt pid exempts its whole process group so the controlled
        // residual survives with its same-pgid children.
        if !skip.contains(&pid) && !skip_pgids.contains(&entry.pgid) {
            pids.push(pid);
        }
        if entry.pgid != snapshot.leader_pgid
            && entry.pgid > 1
            && entry.pgid != self_pgid
            && !skip_pgids.contains(&entry.pgid)
        {
            pgids.insert(entry.pgid);
        }
    }
    pids.sort_unstable();
    let mut pgids: Vec<u32> = pgids.into_iter().collect();
    pgids.sort_unstable();
    (pids, pgids)
}

fn send_signal(
    snapshot: &ProcessSnapshot,
    live: &HashMap<u32, ProcEntry>,
    signal: i32,
    skip: &HashSet<u32>,
) {
    #[cfg(unix)]
    {
        let (pids, pgids) = collect_signal_targets(snapshot, live, skip);
        for pid in pids {
            unsafe {
                let _ = libc::kill(pid as libc::pid_t, signal);
            }
        }
        for pgid in pgids {
            unsafe {
                let _ = libc::kill(-(pgid as libc::pid_t), signal);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (snapshot, live, signal, skip);
    }
}

async fn wait_until_gone(
    snapshot: &mut ProcessSnapshot,
    timeout: Duration,
    skip: &HashSet<u32>,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let entries = read_all_proc();
        let live = refresh_live(snapshot, &entries);
        if live.is_empty() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let step = deadline
            .saturating_duration_since(now)
            .min(SCAN_POLL)
            .max(Duration::from_millis(1));
        let _ = skip;
        tokio::time::sleep(step).await;
    }
}

fn signal_live_now(snapshot: &mut ProcessSnapshot, signal: i32, skip: &HashSet<u32>) {
    let entries = read_all_proc();
    let live = refresh_live(snapshot, &entries);
    if !live.is_empty() {
        send_signal(snapshot, &live, signal, skip);
    }
}

async fn rescan_until_gone(
    snapshot: &mut ProcessSnapshot,
    wait: Duration,
    skip: &HashSet<u32>,
) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        let live = refresh_live(snapshot, &read_all_proc());
        if live.is_empty() {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        send_signal(snapshot, &live, libc::SIGKILL, skip);
        let step = deadline
            .saturating_duration_since(now)
            .min(SCAN_POLL)
            .max(Duration::from_millis(1));
        tokio::time::sleep(step).await;
    }
}

/// Post-shutdown leader re-inclusion from the single `/proc/<leader_pid>/stat`
/// read in `second_boundary_cleanup` (not a full table). The read goes
/// through `observe_leader_entry` like every scan: a reusing process seen
/// only here, even a zombie reaped before the next scan, permanently closes
/// the isolated leader pgid attribution. Only the recorded leader itself,
/// still alive, is re-added as an owned target.
fn reinclude_leader_after_shutdown(snapshot: &mut ProcessSnapshot, leader: Option<ProcEntry>) {
    let Some(entry) = leader else {
        return;
    };
    if observe_leader_entry(snapshot, &entry) {
        snapshot
            .tracked
            .entry(snapshot.leader_pid)
            .or_insert(TrackedProcess {
                start_time: entry.start_time,
            });
    }
}

async fn second_boundary_cleanup(
    snapshot: &mut ProcessSnapshot,
    timeouts: &InterruptTimeouts,
    skip: &HashSet<u32>,
    cleanup: &super::FailClosedScope,
) -> bool {
    // FailClosedScope retirement closes this session's app-server and
    // preserves controlled codex-home for persistent chat sessions.
    cleanup.shutdown_and_cleanup().await;
    // Re-include the leader as an owned target after shutdown in case the
    // transport reported completion without the process exiting. This
    // single read observes leader PID reuse exactly like every scan (#183).
    reinclude_leader_after_shutdown(snapshot, read_proc_entry(snapshot.leader_pid));
    // Always re-collect descendants/pgids/env orphans after shutdown so
    // processes spawned during the shutdown window are discovered and cleaned.
    let live = refresh_live(snapshot, &read_all_proc());
    if !live.is_empty() {
        send_signal(snapshot, &live, libc::SIGTERM, skip);
        let gone = wait_until_gone(snapshot, timeouts.term_wait, skip).await;
        if !gone {
            signal_live_now(snapshot, libc::SIGKILL, skip);
            let _ = wait_until_gone(snapshot, timeouts.kill_wait, skip).await;
        }
    }
    // Final bounded rescan with its own deadline: keeps discovering newly
    // spawned descendants while re-signaling until the tree is truly empty.
    rescan_until_gone(snapshot, timeouts.rescan_wait, skip).await
}

async fn cleanup_flow(
    trigger: CleanupTrigger,
    leader_hint: Option<ProcessIdentity>,
    current_pid: Option<u32>,
    timeouts: &InterruptTimeouts,
    skip: &HashSet<u32>,
    owned_roots: &[PathBuf],
    cleanup: &super::FailClosedScope,
) -> InterruptOutcome {
    let Some(mut snapshot) = capture_snapshot(leader_hint, current_pid, owned_roots) else {
        // Snapshot must be captured before StdioTransport::shutdown clears
        // pid(). Without a verifiable owned snapshot everything fails closed.
        cleanup.shutdown_and_cleanup().await;
        return InterruptOutcome::NeedsVerification(InterruptDiagnostic::SnapshotUnavailable);
    };

    let live = refresh_live(&mut snapshot, &read_all_proc());
    let mut first_pass_residual = false;
    if !live.is_empty() {
        send_signal(&snapshot, &live, libc::SIGTERM, skip);
        let mut gone = wait_until_gone(&mut snapshot, timeouts.term_wait, skip).await;
        if !gone {
            signal_live_now(&mut snapshot, libc::SIGKILL, skip);
            gone = wait_until_gone(&mut snapshot, timeouts.kill_wait, skip).await;
        }
        if !gone {
            first_pass_residual = true;
        }
    }

    if trigger == CleanupTrigger::AuthoritativeInterrupted
        && snapshot.leader_alive_at_capture
        && !first_pass_residual
    {
        if cleanup.is_retired() {
            return InterruptOutcome::NeedsVerification(InterruptDiagnostic::Conflict);
        }
        return InterruptOutcome::TerminalInterrupted;
    }

    // ACK failure / post-ACK timeout, residual process, or a recorded leader
    // that already exited before capture (cannot prove a clean unowned tree):
    // bounded second boundary, permanent retirement and a final rescan. These
    // paths NEVER yield `TerminalInterrupted`.
    let clean_after_shutdown =
        second_boundary_cleanup(&mut snapshot, timeouts, skip, cleanup).await;
    let diagnostic = if !snapshot.leader_alive_at_capture {
        if clean_after_shutdown {
            InterruptDiagnostic::SnapshotUnavailable
        } else {
            InterruptDiagnostic::ProcessResidual
        }
    } else if first_pass_residual || !clean_after_shutdown {
        InterruptDiagnostic::ProcessResidual
    } else {
        trigger.diagnostic()
    };
    InterruptOutcome::NeedsVerification(diagnostic)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat_parses_last_paren_and_zombie_state() {
        // comm = "a) weird (name" (spaces and parens), state Z, ppid 2, pgrp 3,
        // starttime field 22 = 4242.
        let rest = "Z 2 3 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 4242";
        let line = format!("1234 (a) weird (name) {rest}\n");
        let parsed = parse_proc_stat(1234, &line).expect("parse stat");
        assert_eq!(parsed.pid, 1234);
        assert_eq!(parsed.state, 'Z');
        assert_eq!(parsed.ppid, 2);
        assert_eq!(parsed.pgid, 3);
        assert_eq!(parsed.start_time, 4242);
        assert!(!parsed.alive());
    }

    #[test]
    fn private_outcome_reason_stays_in_public_whitelist() {
        for outcome in [
            InterruptOutcome::TerminalInterrupted,
            InterruptOutcome::NeedsVerification(InterruptDiagnostic::SnapshotUnavailable),
            InterruptOutcome::NeedsVerification(InterruptDiagnostic::ProcessResidual),
        ] {
            if let Some(reason) = outcome.public_verification_reason() {
                assert!(clowder_protocol::is_valid_verification_reason(reason));
            }
        }
    }

    fn test_entry(pid: u32, ppid: u32, pgid: u32, state: char, start_time: u64) -> ProcEntry {
        ProcEntry {
            pid,
            ppid,
            pgid,
            state,
            start_time,
        }
    }

    fn test_snapshot(leader_pid: u32, leader_pgid: u32) -> ProcessSnapshot {
        ProcessSnapshot {
            leader_pid,
            leader_start_time: 100,
            leader_pgid,
            leader_alive_at_capture: true,
            leader_identity_conflict: false,
            tracked: HashMap::new(),
            owned_roots: Vec::new(),
        }
    }

    #[test]
    fn merge_descendants_never_tracks_self_or_nonisolated_leader_pgid() {
        let self_pid = std::process::id();
        let self_pgid = current_self_pgid();
        let leader_pid = 4_000_001u32;
        let mut entries = HashMap::new();
        entries.insert(leader_pid, test_entry(leader_pid, 1, self_pgid, 'S', 100));
        entries.insert(self_pid, test_entry(self_pid, 1, self_pgid, 'S', 101));
        entries.insert(4_000_002, test_entry(4_000_002, 1, self_pgid, 'S', 102));
        entries.insert(
            4_000_003,
            test_entry(4_000_003, leader_pid, self_pgid, 'S', 103),
        );
        // Leader inherited the daemon pgid (not an isolated group): the
        // same-pgid attribution guard must not sweep unrelated/self entries,
        // while the real ppid child stays attributed.
        let mut snapshot = test_snapshot(leader_pid, self_pgid);
        merge_descendants(&mut snapshot, &entries);
        assert!(!snapshot.tracked.contains_key(&self_pid));
        assert!(!snapshot.tracked.contains_key(&4_000_002));
        assert!(snapshot.tracked.contains_key(&4_000_003));

        // leader_pgid != leader_pid is not an isolated leader group either.
        let mut entries = HashMap::new();
        entries.insert(4_000_020, test_entry(4_000_020, 1, 4_000_099, 'S', 120));
        entries.insert(4_000_021, test_entry(4_000_021, 1, 4_000_099, 'S', 121));
        let mut snapshot = test_snapshot(4_000_020, 4_000_099);
        merge_descendants(&mut snapshot, &entries);
        assert!(!snapshot.tracked.contains_key(&4_000_021));
    }

    #[test]
    fn merge_descendants_isolated_pgid_and_tracked_seeds() {
        let self_pid = std::process::id();
        let self_pgid = current_self_pgid();
        let leader_pid = 4_000_010u32;
        assert_ne!(leader_pid, self_pgid);
        let mut entries = HashMap::new();
        entries.insert(leader_pid, test_entry(leader_pid, 1, leader_pid, 'S', 100));
        entries.insert(4_000_011, test_entry(4_000_011, 1, leader_pid, 'S', 101));
        entries.insert(self_pid, test_entry(self_pid, 1, self_pgid, 'S', 102));
        let mut snapshot = test_snapshot(leader_pid, leader_pid);
        merge_descendants(&mut snapshot, &entries);
        assert!(snapshot.tracked.contains_key(&4_000_011));
        assert!(!snapshot.tracked.contains_key(&self_pid));

        // Re-parented tracked seed: a live tracked process (pid 1 parent) is a
        // BFS seed for its newly spawned child, while a stale start_time is not.
        let mut entries = HashMap::new();
        entries.insert(4_000_031, test_entry(4_000_031, 1, 4_000_040, 'S', 131));
        entries.insert(
            4_000_032,
            test_entry(4_000_032, 4_000_031, 4_000_041, 'S', 132),
        );
        entries.insert(4_000_033, test_entry(4_000_033, 1, 4_000_042, 'S', 133));
        entries.insert(
            4_000_034,
            test_entry(4_000_034, 4_000_033, 4_000_043, 'S', 134),
        );
        let mut snapshot = test_snapshot(4_000_030, 4_000_030);
        snapshot.leader_alive_at_capture = false;
        snapshot
            .tracked
            .insert(4_000_031, TrackedProcess { start_time: 131 });
        snapshot
            .tracked
            .insert(4_000_033, TrackedProcess { start_time: 999 });
        merge_descendants(&mut snapshot, &entries);
        assert!(snapshot.tracked.contains_key(&4_000_031));
        assert!(snapshot.tracked.contains_key(&4_000_032));
        assert!(!snapshot.tracked.contains_key(&4_000_034));
    }

    #[test]
    fn merge_descendants_ignores_isolated_pgid_when_leader_pid_reused_with_different_start_time() {
        let self_pid = std::process::id();
        let self_pgid = current_self_pgid();
        let leader_pid = 4_000_070u32;
        assert_ne!(leader_pid, self_pgid);
        let mut entries = HashMap::new();
        // A live process reused the recorded leader PID (different start_time)
        // and created its own same-pgid group with a child.
        entries.insert(leader_pid, test_entry(leader_pid, 1, leader_pid, 'S', 999));
        entries.insert(
            4_000_071,
            test_entry(4_000_071, leader_pid, leader_pid, 'S', 1000),
        );
        entries.insert(4_000_072, test_entry(4_000_072, 1, leader_pid, 'S', 1001));
        entries.insert(self_pid, test_entry(self_pid, 1, self_pgid, 'S', 1));
        let mut snapshot = test_snapshot(leader_pid, leader_pid);
        merge_descendants(&mut snapshot, &entries);
        assert!(!snapshot.tracked.contains_key(&leader_pid));
        assert!(
            !snapshot.tracked.contains_key(&4_000_071),
            "reused leader ppid child must not be attributed"
        );
        assert!(
            !snapshot.tracked.contains_key(&4_000_072),
            "reused leader isolated pgid member must not be attributed"
        );

        // Even without PID reuse, a process started before the leader cannot
        // belong to the leader's isolated pgid attribution.
        let leader_pid = 4_000_080u32;
        assert_ne!(leader_pid, self_pgid);
        let mut entries = HashMap::new();
        entries.insert(leader_pid, test_entry(leader_pid, 1, leader_pid, 'S', 100));
        entries.insert(4_000_081, test_entry(4_000_081, 1, leader_pid, 'S', 50));
        entries.insert(4_000_082, test_entry(4_000_082, 1, leader_pid, 'S', 120));
        entries.insert(self_pid, test_entry(self_pid, 1, self_pgid, 'S', 1));
        let mut snapshot = test_snapshot(leader_pid, leader_pid);
        merge_descendants(&mut snapshot, &entries);
        assert!(
            !snapshot.tracked.contains_key(&4_000_081),
            "older same-pgid process must not be attributed"
        );
        assert!(snapshot.tracked.contains_key(&4_000_082));
    }

    #[test]
    fn merge_descendants_expands_children_of_pgid_discovered_seed_in_single_pass() {
        let self_pid = std::process::id();
        let self_pgid = current_self_pgid();
        let leader_pid = 4_000_090u32;
        assert_ne!(leader_pid, self_pgid);
        let mut entries = HashMap::new();
        entries.insert(leader_pid, test_entry(leader_pid, 1, leader_pid, 'S', 100));
        // Orphan A is reparented to pid 1 but keeps the isolated leader pgid.
        entries.insert(4_000_091, test_entry(4_000_091, 1, leader_pid, 'S', 101));
        // Its child B moved to its own pgid; single-pass BFS must find it.
        entries.insert(
            4_000_092,
            test_entry(4_000_092, 4_000_091, 4_000_092, 'S', 102),
        );
        entries.insert(self_pid, test_entry(self_pid, 1, self_pgid, 'S', 1));
        let mut snapshot = test_snapshot(leader_pid, leader_pid);
        merge_descendants(&mut snapshot, &entries);
        assert!(snapshot.tracked.contains_key(&4_000_091));
        assert!(snapshot.tracked.contains_key(&4_000_092));
    }

    /// Pids belonging to the tree of a process that reused the recorded leader
    /// PID: a same-pgid child, a re-parented same-pgid member, and a grandchild
    /// that moved to its own pgid. None may ever be attributed.
    const CONFLICT_UNRELATED: [u32; 3] = [4_000_102, 4_000_103, 4_000_104];
    const CONFLICT_CONFIRMED: u32 = 4_000_101;

    /// Entries for one scan after a different process (start_time 999) took
    /// over `leader_pid`: `leader_state` is `Some('S')` while it is alive,
    /// `Some('Z')` once it is a zombie, `None` once it has been reaped.
    fn conflict_phase_entries(
        leader_pid: u32,
        leader_state: Option<char>,
        extra: &[ProcEntry],
    ) -> HashMap<u32, ProcEntry> {
        let self_pid = std::process::id();
        let self_pgid = current_self_pgid();
        let mut entries = HashMap::new();
        if let Some(state) = leader_state {
            entries.insert(
                leader_pid,
                test_entry(leader_pid, 1, leader_pid, state, 999),
            );
        }
        entries.insert(
            CONFLICT_UNRELATED[0],
            test_entry(CONFLICT_UNRELATED[0], leader_pid, leader_pid, 'S', 1000),
        );
        entries.insert(
            CONFLICT_UNRELATED[1],
            test_entry(CONFLICT_UNRELATED[1], 1, leader_pid, 'S', 1001),
        );
        entries.insert(
            CONFLICT_UNRELATED[2],
            test_entry(
                CONFLICT_UNRELATED[2],
                CONFLICT_UNRELATED[0],
                CONFLICT_UNRELATED[2],
                'S',
                1002,
            ),
        );
        for entry in extra {
            entries.insert(entry.pid, *entry);
        }
        entries.insert(self_pid, test_entry(self_pid, 1, self_pgid, 'S', 1));
        entries
    }

    fn assert_unrelated_group_excluded(
        snapshot: &ProcessSnapshot,
        live: &HashMap<u32, ProcEntry>,
        phase: &str,
    ) {
        for pid in CONFLICT_UNRELATED {
            assert!(
                !snapshot.tracked.contains_key(&pid),
                "{phase}: unrelated pid {pid} must not be tracked"
            );
            assert!(
                !live.contains_key(&pid),
                "{phase}: unrelated pid {pid} must not be live"
            );
        }
        let (pids, pgids) = collect_signal_targets(snapshot, live, &HashSet::new());
        for pid in CONFLICT_UNRELATED {
            assert!(
                !pids.contains(&pid),
                "{phase}: unrelated pid {pid} must never be a signal target"
            );
        }
        assert!(
            !pgids.contains(&CONFLICT_UNRELATED[2]),
            "{phase}: unrelated pgid must never be a signal target"
        );
        assert!(
            !pgids.contains(&snapshot.leader_pid),
            "{phase}: reused leader pgid must never be a signal target"
        );
    }

    fn assert_stays_signal_target(
        snapshot: &ProcessSnapshot,
        live: &HashMap<u32, ProcEntry>,
        pid: u32,
        what: &str,
        phase: &str,
    ) {
        assert!(
            snapshot.tracked.contains_key(&pid),
            "{phase}: {what} must stay tracked"
        );
        assert!(live.contains_key(&pid), "{phase}: {what} must stay live");
        let (pids, _) = collect_signal_targets(snapshot, live, &HashSet::new());
        assert!(
            pids.contains(&pid),
            "{phase}: {what} must stay a signal target"
        );
    }

    #[test]
    fn merge_descendants_leader_identity_conflict_is_sticky_across_scans() {
        let self_pid = std::process::id();
        let self_pgid = current_self_pgid();
        let leader_pid = 4_000_100u32;
        assert_ne!(leader_pid, self_pgid);
        let mut snapshot = test_snapshot(leader_pid, leader_pid);

        // Before any conflict the real leader is alive and its same-pgid child
        // is a confirmed member of this turn.
        let mut entries = HashMap::new();
        entries.insert(leader_pid, test_entry(leader_pid, 1, leader_pid, 'S', 100));
        entries.insert(
            CONFLICT_CONFIRMED,
            test_entry(CONFLICT_CONFIRMED, leader_pid, leader_pid, 'S', 101),
        );
        entries.insert(self_pid, test_entry(self_pid, 1, self_pgid, 'S', 1));
        let live = refresh_live(&mut snapshot, &entries);
        assert_stays_signal_target(
            &snapshot,
            &live,
            CONFLICT_CONFIRMED,
            "confirmed member",
            "before conflict",
        );

        // The same snapshot is fed three consecutive scans: the reusing
        // process is alive, then a zombie, then gone while its group members
        // remain. The isolated leader pgid must stay closed in all of them.
        let confirmed = test_entry(CONFLICT_CONFIRMED, 1, leader_pid, 'S', 101);
        for (phase, leader_state) in [
            ("reused leader alive", Some('S')),
            ("reused leader zombie", Some('Z')),
            ("reused leader gone", None),
        ] {
            let entries = conflict_phase_entries(leader_pid, leader_state, &[confirmed]);
            let live = refresh_live(&mut snapshot, &entries);
            assert_unrelated_group_excluded(&snapshot, &live, phase);
            assert_stays_signal_target(
                &snapshot,
                &live,
                CONFLICT_CONFIRMED,
                "confirmed member",
                phase,
            );
            assert_eq!(
                snapshot.leader_pgid, leader_pid,
                "{phase}: leader pgid must never follow the reusing process"
            );
        }
    }

    #[cfg(target_os = "linux")]
    struct EnvChildGuard(std::process::Child);

    #[cfg(target_os = "linux")]
    impl Drop for EnvChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Spawn a real waiting child with a cleared environment whose `HOME`
    /// lives under the returned temp dir, so only `owned_roots` can
    /// attribute it (`proc_has_controlled_env`); synthetic entries carry no
    /// environ. Returns the guard (kills and reaps on drop), the root and
    /// the child's `/proc` entry.
    #[cfg(target_os = "linux")]
    fn spawn_controlled_env_orphan() -> (EnvChildGuard, tempfile::TempDir, ProcEntry) {
        let env_root = tempfile::tempdir().expect("controlled env root");
        let ready = env_root.path().join("ready");
        // The same child reports readiness and waits. No second exec or grandchild.
        let mut child = EnvChildGuard(
            std::process::Command::new("bash")
                .args([
                    "--noprofile",
                    "--norc",
                    "-c",
                    r#": > "$1" || exit 1; read -r -t 60"#,
                    "fixture",
                ])
                .arg(&ready)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", env_root.path().join("home"))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn controlled env orphan"),
        );
        // Wait for the fixture itself, never for a successful attribution.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.0.try_wait().expect("check fixture status") {
                panic!("fixture exited before observation: {status}");
            }
            if ready.try_exists().expect("check fixture readiness") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "fixture did not report readiness"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            ready.is_file(),
            "child must be ready before taking the snapshot"
        );
        let entry = read_proc_entry(child.0.id()).expect("controlled env orphan stat");
        (child, env_root, entry)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn merge_descendants_keeps_controlled_env_attribution_after_leader_identity_conflict() {
        let leader_pid = 4_000_110u32;
        assert_ne!(leader_pid, current_self_pgid());
        // A real controlled-env orphan that sits in neither the leader pgid
        // nor the leader ppid tree.
        let (_env_child, env_root, env_entry) = spawn_controlled_env_orphan();
        let env_pid = env_entry.pid;
        let mut snapshot = test_snapshot(leader_pid, leader_pid);
        snapshot.owned_roots = vec![env_root.path().to_path_buf()];

        for (phase, leader_state) in [
            ("reused leader alive", Some('S')),
            ("reused leader zombie", Some('Z')),
            ("reused leader gone", None),
        ] {
            let entries = conflict_phase_entries(leader_pid, leader_state, &[env_entry]);
            let live = refresh_live(&mut snapshot, &entries);
            assert_unrelated_group_excluded(&snapshot, &live, phase);
            assert_stays_signal_target(&snapshot, &live, env_pid, "controlled-env orphan", phase);
        }
    }

    /// Drive the post-shutdown window `second_boundary_cleanup` must not
    /// lose (#183): the single `/proc/<leader_pid>/stat` read right after
    /// `shutdown_and_cleanup` is the **first** observation of a process that
    /// reused the recorded leader PID (no earlier scan saw it); the reuser
    /// is then reaped, so every full scan only finds its former group
    /// members plus `keep`, the identities that must stay owned targets.
    fn assert_second_boundary_reuse_window(
        keep: &[ProcEntry],
        owned_roots: Vec<PathBuf>,
        what: &str,
    ) {
        let leader_pid = 4_000_120u32;
        assert_ne!(leader_pid, current_self_pgid());
        let confirmed = test_entry(CONFLICT_CONFIRMED, 1, leader_pid, 'S', 101);
        let mut survivors = vec![confirmed];
        survivors.extend_from_slice(keep);
        for (observed, state) in [("alive", 'S'), ("zombie", 'Z'), ("dead", 'X')] {
            let phase = format!("{what}: reuser {observed} at the post-shutdown single read");
            // First pass while the real leader was alive: its same-pgid child
            // is a confirmed member and `keep` was legitimately attributed;
            // no reuse has been observed yet.
            let mut snapshot = test_snapshot(leader_pid, leader_pid);
            snapshot.owned_roots = owned_roots.clone();
            let mut entries = HashMap::new();
            entries.insert(leader_pid, test_entry(leader_pid, 1, leader_pid, 'S', 100));
            entries.insert(CONFLICT_CONFIRMED, confirmed);
            entries.extend(keep.iter().map(|entry| (entry.pid, *entry)));
            let live = refresh_live(&mut snapshot, &entries);
            assert_stays_signal_target(
                &snapshot,
                &live,
                CONFLICT_CONFIRMED,
                "confirmed member",
                &format!("{phase} / before shutdown"),
            );
            for entry in keep {
                assert_stays_signal_target(
                    &snapshot,
                    &live,
                    entry.pid,
                    what,
                    &format!("{phase} / before shutdown"),
                );
            }
            assert!(
                !snapshot.leader_identity_conflict,
                "{phase}: precondition, no conflict before shutdown"
            );

            // `shutdown_and_cleanup` ran; the single read observes the
            // reuser for the first time. It must never be re-included.
            reinclude_leader_after_shutdown(
                &mut snapshot,
                Some(test_entry(leader_pid, 1, leader_pid, state, 999)),
            );
            assert!(
                !snapshot.tracked.contains_key(&leader_pid),
                "{phase}: reuser must not be re-included as owned"
            );

            // The reuser is reaped; the full scans only find its former group
            // members. Without the single read's observation the isolated
            // leader pgid would reopen and sweep them in as signal targets.
            for scan in ["first scan", "second scan"] {
                let phase = format!("{phase} / reuser reaped, {scan}");
                let entries = conflict_phase_entries(leader_pid, None, &survivors);
                let live = refresh_live(&mut snapshot, &entries);
                assert_unrelated_group_excluded(&snapshot, &live, &phase);
                assert_stays_signal_target(
                    &snapshot,
                    &live,
                    CONFLICT_CONFIRMED,
                    "confirmed member",
                    &phase,
                );
                for entry in keep {
                    assert_stays_signal_target(&snapshot, &live, entry.pid, what, &phase);
                }
                assert_eq!(
                    snapshot.leader_pgid, leader_pid,
                    "{phase}: leader pgid must never follow the reuser"
                );
            }
            assert!(
                snapshot.leader_identity_conflict,
                "{phase}: the single read's observation must stay recorded"
            );
        }
    }

    #[test]
    fn second_boundary_leader_read_records_reused_leader_pid_before_any_scan() {
        // A child of the confirmed member in its own pgid: trusted ppid
        // descent must keep expanding it after the conflict.
        let confirmed_child = test_entry(4_000_106, CONFLICT_CONFIRMED, 4_000_106, 'S', 102);
        assert_second_boundary_reuse_window(
            &[confirmed_child],
            Vec::new(),
            "confirmed member's child",
        );

        let leader_pid = 4_000_120u32;
        // Positive: the recorded leader itself, still alive after shutdown,
        // is re-included as an owned target without any conflict, and its
        // same-pgid member stays attributed.
        let member = 4_000_107u32;
        let mut snapshot = test_snapshot(leader_pid, leader_pid);
        let mut entries = HashMap::new();
        entries.insert(leader_pid, test_entry(leader_pid, 1, leader_pid, 'S', 100));
        entries.insert(member, test_entry(member, 1, leader_pid, 'S', 105));
        reinclude_leader_after_shutdown(&mut snapshot, Some(entries[&leader_pid]));
        assert!(!snapshot.leader_identity_conflict);
        let live = refresh_live(&mut snapshot, &entries);
        assert_stays_signal_target(
            &snapshot,
            &live,
            leader_pid,
            "real leader",
            "after shutdown",
        );
        assert_stays_signal_target(
            &snapshot,
            &live,
            member,
            "same-pgid member",
            "after shutdown",
        );

        // The recorded leader itself already exited (zombie with the
        // recorded start_time): not re-included, and no conflict either.
        let mut snapshot = test_snapshot(leader_pid, leader_pid);
        reinclude_leader_after_shutdown(
            &mut snapshot,
            Some(test_entry(leader_pid, 1, leader_pid, 'Z', 100)),
        );
        assert!(!snapshot.leader_identity_conflict);
        assert!(snapshot.tracked.is_empty());

        // Nothing holds the leader pid: nothing changes.
        let mut snapshot = test_snapshot(leader_pid, leader_pid);
        reinclude_leader_after_shutdown(&mut snapshot, None);
        assert!(!snapshot.leader_identity_conflict);
        assert!(snapshot.tracked.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn second_boundary_leader_read_keeps_controlled_env_attribution() {
        let (_env_child, env_root, env_entry) = spawn_controlled_env_orphan();
        assert_second_boundary_reuse_window(
            &[env_entry],
            vec![env_root.path().to_path_buf()],
            "controlled-env orphan",
        );
    }

    #[test]
    fn turn_timeout_cleanup_only_routes_interrupt_requested_and_cleaning() {
        let (coordinator, generation) = test_coordinator();
        assert_eq!(
            coordinator.begin_turn_timeout_cleanup(generation, "session-test", "turn-test"),
            TransportFailureDecision::NotInterruptRequested
        );
        assert!(matches!(
            coordinator.gate_interrupt("session-test", "turn-test"),
            InterruptGate::AcceptedNew { .. }
        ));
        assert_eq!(
            coordinator.begin_turn_timeout_cleanup(generation, "session-test", "turn-test"),
            TransportFailureDecision::RunCleanup
        );
        assert_eq!(
            coordinator.begin_turn_timeout_cleanup(generation, "session-test", "turn-test"),
            TransportFailureDecision::WaitCleanup
        );
        assert_eq!(
            coordinator.turn_directive(generation, "session-test", "turn-test"),
            TurnDirective::WaitCleanup
        );
    }

    #[test]
    fn signal_targets_exclude_self_pid_and_self_pgid() {
        let self_pid = std::process::id();
        let self_pgid = current_self_pgid();
        let snapshot = test_snapshot(4_000_050, 4_000_050);
        let mut live = HashMap::new();
        live.insert(self_pid, test_entry(self_pid, 1, self_pgid, 'S', 1));
        live.insert(4_000_051, test_entry(4_000_051, 1, self_pgid, 'S', 2));
        live.insert(4_000_052, test_entry(4_000_052, 1, 4_000_777, 'S', 3));
        let (pids, pgids) = collect_signal_targets(&snapshot, &live, &HashSet::new());
        assert!(
            !pids.contains(&self_pid),
            "daemon pid must never be signaled"
        );
        assert!(
            !pgids.contains(&self_pgid),
            "daemon process group must never be signaled"
        );
        assert!(pids.contains(&4_000_051));
        assert!(pids.contains(&4_000_052));
        assert!(pgids.contains(&4_000_777));
    }

    struct TestTransport;

    impl CodexTransport for TestTransport {
        fn send(&self, _frame: serde_json::Value) -> Result<(), crate::codex::CodexClientError> {
            Ok(())
        }

        fn recv(&self) -> Result<Option<serde_json::Value>, crate::codex::CodexClientError> {
            Ok(None)
        }

        fn is_exited(&self) -> bool {
            false
        }

        fn shutdown<'a>(&'a self) -> crate::adapter::AdapterFuture<'a, ()> {
            Box::pin(async {})
        }

        fn stop_blocking(&self) {}
    }

    fn test_coordinator() -> (InterruptCoordinator, u64) {
        let coordinator = InterruptCoordinator::new(
            Arc::new(TestTransport),
            PathBuf::from("/nonexistent/clowder-109-test-root"),
        );
        let generation = coordinator
            .bind_turn("session-test", "turn-test")
            .expect("bind test turn");
        (coordinator, generation)
    }

    #[test]
    fn late_ack_failure_and_transport_failure_share_coordinator_cleanup() {
        // Running: non-interrupt transport failure keeps original fail-closed.
        let (coordinator, generation) = test_coordinator();
        assert_eq!(
            coordinator.begin_transport_failure_cleanup(generation, "session-test", "turn-test"),
            TransportFailureDecision::NotInterruptRequested
        );
        assert_eq!(
            coordinator.begin_ack_failure_cleanup(
                generation,
                "session-test",
                "turn-test",
                CleanupTrigger::TransportFailed
            ),
            AckFailureDecision::Unavailable
        );

        // InterruptRequested: transport failure claims Cleaning(TransportFailed)
        // once and the peer waits.
        let (coordinator, generation) = test_coordinator();
        assert!(matches!(
            coordinator.gate_interrupt("session-test", "turn-test"),
            InterruptGate::AcceptedNew { .. }
        ));
        assert_eq!(
            coordinator.begin_transport_failure_cleanup(generation, "session-test", "turn-test"),
            TransportFailureDecision::RunCleanup
        );
        assert_eq!(
            coordinator.begin_transport_failure_cleanup(generation, "session-test", "turn-test"),
            TransportFailureDecision::WaitCleanup
        );
        assert_eq!(
            coordinator.begin_ack_failure_cleanup(
                generation,
                "session-test",
                "turn-test",
                CleanupTrigger::TransportFailed
            ),
            AckFailureDecision::WaitCleanup
        );

        // InterruptedObserved: late ACK failure claims authoritative cleaning
        // consistently instead of returning unavailable.
        let (coordinator, generation) = test_coordinator();
        assert!(matches!(
            coordinator.gate_interrupt("session-test", "turn-test"),
            InterruptGate::AcceptedNew { .. }
        ));
        assert!(coordinator.note_interrupted_observed(generation, "session-test", "turn-test"));
        assert_eq!(
            coordinator.begin_ack_failure_cleanup(
                generation,
                "session-test",
                "turn-test",
                CleanupTrigger::AckTimeout
            ),
            AckFailureDecision::RunCleanup
        );
        assert_eq!(
            coordinator.begin_ack_failure_cleanup(
                generation,
                "session-test",
                "turn-test",
                CleanupTrigger::AckTimeout
            ),
            AckFailureDecision::WaitCleanup
        );

        // Cleaning(AuthoritativeInterrupted) already claimed by next_event:
        // late ACK failure waits for the same cleanup.
        let (coordinator, generation) = test_coordinator();
        assert!(matches!(
            coordinator.gate_interrupt("session-test", "turn-test"),
            InterruptGate::AcceptedNew { .. }
        ));
        assert!(coordinator.note_interrupted_observed(generation, "session-test", "turn-test"));
        assert_eq!(
            coordinator.turn_directive(generation, "session-test", "turn-test"),
            TurnDirective::RunCleanup
        );
        assert_eq!(
            coordinator.begin_ack_failure_cleanup(
                generation,
                "session-test",
                "turn-test",
                CleanupTrigger::TransportFailed
            ),
            AckFailureDecision::WaitCleanup
        );

        // Natural terminal wins monotonically; a late ACK failure is settled.
        let (coordinator, generation) = test_coordinator();
        assert!(matches!(
            coordinator.gate_interrupt("session-test", "turn-test"),
            InterruptGate::AcceptedNew { .. }
        ));
        assert!(coordinator.note_natural_terminal(generation, "session-test", "turn-test"));
        assert_eq!(
            coordinator.begin_ack_failure_cleanup(
                generation,
                "session-test",
                "turn-test",
                CleanupTrigger::TransportFailed
            ),
            AckFailureDecision::NaturalSettled
        );
    }
}
