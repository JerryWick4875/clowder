//! Hermes gateway ownership, residual tracking and bounded cleanup (#102).
//!
//! Ownership is attributed exclusively by the isolated `HERMES_HOME`
//! environment bytes and the `/proc` ppid tree: never by process name or
//! process group, so the host gateway and other sessions are never touched.
//! `gateway.lock`/`gateway.pid`/`gateway_state.json` are only cross-checked
//! (`hermes_home`/`pid`); stale files never prove that cleanup happened, but
//! they are part of the home-level residual classification.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt as _;

use serde_json::Value;

pub const GATEWAY_LOCK_FILE: &str = "gateway.lock";
pub const GATEWAY_PID_FILE: &str = "gateway.pid";
pub const GATEWAY_SOCK_FILE: &str = "gateway.sock";
pub const GATEWAY_STATE_FILE: &str = "gateway_state.json";
pub const GATEWAY_STALE_FILES: &[&str] = &[
    GATEWAY_LOCK_FILE,
    GATEWAY_PID_FILE,
    GATEWAY_SOCK_FILE,
    GATEWAY_STATE_FILE,
];
/// Upper bound for the lock/pid JSON before parsing; real files are tiny.
const MAX_GATEWAY_FILE_BYTES: u64 = 64 * 1024;

/// Role of a process attributed to the isolated home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnedProcessRole {
    /// The ACP agent: attributed process whose parent is this daemon.
    Agent,
    /// The session gateway: an attributed child of the agent, cross-checked
    /// against the pid recorded in `gateway.lock`/`gateway.pid` when present.
    Gateway,
    /// Any other attributed process (gateway supervisor, tool children, ...).
    Descendant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OwnedProcess {
    pub pid: u32,
    pub starttime: u64,
    pub ppid: u32,
    pub role: OwnedProcessRole,
}

// ---- home ownership generations ------------------------------------------------

/// Process-wide registry of the current owner generation per isolated
/// `HERMES_HOME`. Session homes are deterministic per session id, so a new
/// adapter generation for the same session reuses the home while the old
/// generation may still be tearing down (or be dropped late). Only the
/// generation that currently owns a home may run the home-wide process
/// cleanup; a stale generation's `Drop`/teardown never touches the newer
/// generation's processes or files.
static HOME_OWNERS: std::sync::Mutex<Option<HashMap<PathBuf, u64>>> = std::sync::Mutex::new(None);
static NEXT_HOME_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
/// One operation lock per isolated home. Whole-home scan/signal cleanup and
/// the new generation's final `spawn` are serialised on it, while every
/// cleanup step re-checks the generation owner inside the lock: a stale
/// generation can neither signal across a takeover nor overlap a new spawn.
static HOME_LOCKS: std::sync::Mutex<Option<HashMap<PathBuf, Arc<std::sync::Mutex<()>>>>> =
    std::sync::Mutex::new(None);

fn home_generation_is_owner(home: &Path, generation: u64) -> bool {
    HOME_OWNERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .and_then(|owners| owners.get(home))
        .is_some_and(|current| *current == generation)
}

/// Shared per-home operation lock. Callers hold it while scanning/signalling
/// the home and while spawning the new generation's agent.
pub fn home_operation_lock(home: &Path) -> Arc<std::sync::Mutex<()>> {
    let mut locks = HOME_LOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    locks
        .get_or_insert_with(HashMap::new)
        .entry(home.to_path_buf())
        .or_insert_with(|| Arc::new(std::sync::Mutex::new(())))
        .clone()
}

/// Ownership token for one isolated home, acquired when an adapter launch
/// decides to use the home and released when the inner is dropped (only if
/// the token is still the current owner).
#[derive(Debug)]
pub struct HomeOwnership {
    home: PathBuf,
    generation: u64,
    /// Another generation still held the home when this one acquired it: the
    /// launch must clear the home before starting its own agent.
    taken_over: bool,
}

impl HomeOwnership {
    /// Become the current owner of `home` (the latest acquire wins).
    pub fn acquire(home: &Path) -> Self {
        let generation = NEXT_HOME_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut owners = HOME_OWNERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let taken_over = owners
            .get_or_insert_with(HashMap::new)
            .insert(home.to_path_buf(), generation)
            .is_some();
        Self {
            home: home.to_path_buf(),
            generation,
            taken_over,
        }
    }

    /// Whether a previous generation still held the home at acquisition time.
    /// The new owner clears whatever that generation left behind *before* it
    /// starts its own agent, so from then on everything in the home is its own.
    pub fn taken_over(&self) -> bool {
        self.taken_over
    }

    /// Whether this token is still the current owner of its home.
    pub fn is_owner(&self) -> bool {
        home_generation_is_owner(&self.home, self.generation)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

impl Drop for HomeOwnership {
    fn drop(&mut self) {
        let mut owners = HOME_OWNERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(owners) = owners.as_mut()
            && owners.get(&self.home) == Some(&self.generation)
        {
            owners.remove(&self.home);
        }
    }
}

/// Current owner generation of `home`, if any (inspection for tests).
pub fn home_owner_generation(home: &Path) -> Option<u64> {
    HOME_OWNERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .and_then(|owners| owners.get(home).copied())
}

/// Cross-check of the gateway bookkeeping files inside the isolated home.
/// `argv` from those files is never retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct GatewayLockState {
    pub lock_present: bool,
    pub pid_present: bool,
    pub sock_present: bool,
    pub state_present: bool,
    /// `hermes_home` recorded in the lock/pid file equals this isolated home.
    pub hermes_home_matches: Option<bool>,
    /// pid recorded in the lock/pid file.
    pub recorded_pid: Option<u32>,
    /// The recorded pid is alive and attributed to this home.
    pub recorded_pid_attributed: Option<bool>,
    /// `gateway.lock` and `gateway.pid` disagree (different home verdicts or
    /// pids) while at least one recorded pid is alive. The matching record
    /// wins for attribution, but the contradiction is kept for verification
    /// instead of being silently overwritten.
    pub records_conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GatewayOwnership {
    pub processes: Vec<OwnedProcess>,
    pub lock: GatewayLockState,
}

impl GatewayOwnership {
    /// Attribute live processes to `hermes_home` and classify roles. The agent
    /// is the attributed process whose parent is this daemon. The gateway is
    /// the pid recorded in `gateway.lock`/`gateway.pid` when that file names
    /// this home and the pid is a live process attributed to this home: the
    /// attribution is proven by the exact `HERMES_HOME` env plus the
    /// `(pid, starttime)` identity, so a gateway that was reparented to
    /// init/systemd after the agent exited (the real Hermes 1.0.0 shape) is
    /// still recognised without requiring its `ppid` to be the agent. A tool
    /// child spawned directly by the agent is structurally identical to a
    /// gateway candidate, so no structural fallback is used. Everything else
    /// is a descendant.
    pub fn scan(hermes_home: &Path) -> Self {
        let identities = scan_home_identities(hermes_home);
        let own_pid = std::process::id();
        let stats: HashMap<u32, (u32, u64)> = identities
            .iter()
            .filter_map(|(pid, starttime)| {
                proc_stat(*pid).map(|stat| (*pid, (stat.ppid, *starttime)))
            })
            .collect();
        let lock = read_lock_state(hermes_home, &identities);
        let agent_pids: HashSet<u32> = stats
            .iter()
            .filter(|(_, (ppid, _))| *ppid == own_pid)
            .map(|(pid, _)| *pid)
            .collect();
        let mut gateway_pids: HashSet<u32> = HashSet::new();
        if let Some(recorded) = lock.recorded_pid
            && lock.hermes_home_matches == Some(true)
            && lock.recorded_pid_attributed == Some(true)
            && !agent_pids.contains(&recorded)
            && stats.contains_key(&recorded)
        {
            gateway_pids.insert(recorded);
        }
        let mut processes: Vec<OwnedProcess> = identities
            .into_iter()
            .filter_map(|(pid, _)| {
                let (ppid, stat_start) = *stats.get(&pid)?;
                let role = if agent_pids.contains(&pid) {
                    OwnedProcessRole::Agent
                } else if gateway_pids.contains(&pid) {
                    OwnedProcessRole::Gateway
                } else {
                    OwnedProcessRole::Descendant
                };
                Some(OwnedProcess {
                    pid,
                    starttime: stat_start,
                    ppid,
                    role,
                })
            })
            .collect();
        processes.sort_unstable_by_key(|process| process.pid);
        Self { processes, lock }
    }

    /// `(pid, starttime)` identities of the agent and the lock-verified
    /// gateway (including a reparented one): structurally identified
    /// processes a turn-scoped cleanup must never signal (the pre-turn
    /// baseline protects everything else that existed before the turn).
    pub fn protected_identities(&self) -> Vec<(u32, u64)> {
        self.processes
            .iter()
            .filter(|process| !matches!(process.role, OwnedProcessRole::Descendant))
            .map(|process| (process.pid, process.starttime))
            .collect()
    }

    /// Processes attributed to the home that are neither agent nor gateway.
    pub fn descendant_identities(&self) -> Vec<(u32, u64)> {
        self.processes
            .iter()
            .filter(|process| matches!(process.role, OwnedProcessRole::Descendant))
            .map(|process| (process.pid, process.starttime))
            .collect()
    }

    pub fn gateway_alive(&self) -> bool {
        self.processes
            .iter()
            .any(|process| matches!(process.role, OwnedProcessRole::Gateway))
    }

    pub fn agent_alive(&self) -> bool {
        self.processes
            .iter()
            .any(|process| matches!(process.role, OwnedProcessRole::Agent))
    }
}

/// Residual state of a session home observed after a bounded cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GatewayResidual {
    /// No attributed process is alive; the home may still hold stale files.
    Clean { stale_files: Vec<&'static str> },
    /// Attributed processes survived SIGTERM→SIGKILL or reappeared on rescan.
    Processes {
        count: usize,
        gateway_alive: bool,
        stale_files: Vec<&'static str>,
    },
    /// The lock/pid file names a live pid that is not attributed to this home;
    /// ownership cannot be proven, so nothing is signalled.
    UnattributedRecordedPid { recorded_pid: u32 },
    /// `gateway.lock` and `gateway.pid` contradict each other while a
    /// recorded pid is alive; the matching record was used for attribution
    /// but the contradiction needs verification.
    ConflictingLockRecords,
}

impl GatewayResidual {
    /// Only live residual processes or an unattributed recorded pid require
    /// verification (`Incomplete` / `NeedsVerification(snapshot_unavailable)`).
    /// Stale lock/state files stay in the isolated home and are tracked, not
    /// treated as proof of either cleanup or residual.
    pub fn needs_verification(&self) -> bool {
        matches!(
            self,
            Self::Processes { .. }
                | Self::UnattributedRecordedPid { .. }
                | Self::ConflictingLockRecords
        )
    }

    /// Private diagnostic code for the residual (never a public field).
    pub fn code(&self) -> &'static str {
        match self {
            Self::Clean { .. } => "gateway_clean",
            Self::Processes { .. } => "gateway_residual",
            Self::UnattributedRecordedPid { .. } => "gateway_unattributed_lock_pid",
            Self::ConflictingLockRecords => "gateway_lock_records_conflict",
        }
    }
}

/// Classify the residual state of a session home without signalling anything.
pub fn classify_residual(hermes_home: &Path) -> GatewayResidual {
    let ownership = GatewayOwnership::scan(hermes_home);
    let stale_files = stale_gateway_files(hermes_home);
    if ownership.processes.is_empty() {
        if ownership.lock.hermes_home_matches == Some(true)
            && ownership.lock.recorded_pid.is_some()
            && ownership.lock.recorded_pid_attributed == Some(false)
            && ownership
                .lock
                .recorded_pid
                .is_some_and(pid_alive_without_identity)
        {
            return GatewayResidual::UnattributedRecordedPid {
                recorded_pid: ownership.lock.recorded_pid.unwrap_or(0),
            };
        }
        if ownership.lock.records_conflict {
            return GatewayResidual::ConflictingLockRecords;
        }
        return GatewayResidual::Clean { stale_files };
    }
    GatewayResidual::Processes {
        count: ownership.processes.len(),
        gateway_alive: ownership.gateway_alive(),
        stale_files,
    }
}

/// Stale gateway bookkeeping files still present inside the isolated home.
pub fn stale_gateway_files(hermes_home: &Path) -> Vec<&'static str> {
    GATEWAY_STALE_FILES
        .iter()
        .copied()
        .filter(|name| std::fs::symlink_metadata(hermes_home.join(name)).is_ok())
        .collect()
}

fn read_lock_state(hermes_home: &Path, identities: &[(u32, u64)]) -> GatewayLockState {
    let mut state = GatewayLockState::default();
    for (name, present) in [
        (GATEWAY_LOCK_FILE, &mut state.lock_present),
        (GATEWAY_PID_FILE, &mut state.pid_present),
        (GATEWAY_SOCK_FILE, &mut state.sock_present),
        (GATEWAY_STATE_FILE, &mut state.state_present),
    ] {
        *present = std::fs::symlink_metadata(hermes_home.join(name)).is_ok();
    }
    let home_text = hermes_home.to_string_lossy().into_owned();
    // One record per file (`gateway.lock` first). `hermes_home` verdict and
    // pid are kept together so a non-matching file never silently overrides a
    // matching one.
    let mut records: Vec<(Option<bool>, Option<u32>)> = Vec::new();
    for name in [GATEWAY_LOCK_FILE, GATEWAY_PID_FILE] {
        let path = hermes_home.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_GATEWAY_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let home_matches = value
            .get("hermes_home")
            .and_then(Value::as_str)
            .map(|recorded_home| recorded_home == home_text);
        let pid = value
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid > 1);
        records.push((home_matches, pid));
    }
    // Preference: a record naming this home with a valid pid, then any
    // record naming this home, then a record without a `hermes_home` field
    // (its pid is still cross-checked against attributed identities below),
    // then a non-matching record (attributed=false, never ours).
    let pick = |predicate: &dyn Fn(Option<bool>, Option<u32>) -> bool| {
        records
            .iter()
            .find(|(home, pid)| predicate(*home, *pid))
            .copied()
    };
    let recorded = pick(&|home, pid| home == Some(true) && pid.is_some())
        .or_else(|| pick(&|home, _pid| home == Some(true)))
        .or_else(|| pick(&|home, pid| home.is_none() && pid.is_some()))
        .or_else(|| pick(&|home, _pid| home.is_none()))
        .or_else(|| records.first().copied());
    // Contradiction: the files disagree on the home verdict or the pid while
    // at least one recorded pid is alive. Dead stale pids from an earlier
    // gateway generation are just stale files, not a conflict.
    let distinct: HashSet<(Option<bool>, Option<u32>)> = records.iter().copied().collect();
    state.records_conflict = distinct.len() > 1
        && distinct
            .iter()
            .any(|(_, pid)| pid.is_some_and(pid_alive_without_identity));
    if let Some((home_matches, pid)) = recorded {
        state.hermes_home_matches = home_matches;
        state.recorded_pid = pid;
        if let Some(pid) = pid {
            // Only a pid that names this home is cross-checked; a foreign
            // `hermes_home` is never attributed to this session.
            if home_matches == Some(false) {
                state.recorded_pid_attributed = Some(false);
            } else {
                state.recorded_pid_attributed =
                    Some(identities.iter().any(|(identity, starttime)| {
                        *identity == pid && proc_identity_alive(pid, *starttime)
                    }));
            }
        }
    }
    state
}

// ---- /proc attribution ---------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn proc_environ_contains(pid: u32, marker: &[u8]) -> bool {
    let Ok(bytes) = std::fs::read(format!("/proc/{pid}/environ")) else {
        return false;
    };
    bytes.split(|byte| *byte == 0).any(|entry| entry == marker)
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
struct ProcStat {
    ppid: u32,
    pgrp: i32,
    state: u8,
    starttime: u64,
}

#[cfg(target_os = "linux")]
fn proc_stat(pid: u32) -> Option<ProcStat> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = stat.rsplit_once(')')?.1;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?.as_bytes().first().copied()?;
    let ppid = fields.next()?.parse::<u32>().ok()?;
    let pgrp = fields.next()?.parse::<i32>().ok()?;
    // Fields 6..=21 follow; field 22 is starttime (PID reuse identity).
    for _ in 0..16 {
        fields.next()?;
    }
    let starttime = fields.next()?.parse::<u64>().ok()?;
    Some(ProcStat {
        ppid,
        pgrp,
        state,
        starttime,
    })
}

#[cfg(target_os = "linux")]
fn proc_identity_alive(pid: u32, starttime: u64) -> bool {
    proc_stat(pid).is_some_and(|stat| stat.starttime == starttime && stat.state != b'Z')
}

#[cfg(target_os = "linux")]
fn pid_alive_without_identity(pid: u32) -> bool {
    proc_stat(pid).is_some_and(|stat| stat.state != b'Z')
}

#[cfg(target_os = "linux")]
fn list_proc_pids() -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn hermes_home_marker_bytes(hermes_home: &Path) -> Vec<u8> {
    let mut marker = b"HERMES_HOME=".to_vec();
    marker.extend_from_slice(hermes_home.as_os_str().as_bytes());
    marker
}

/// Internal scan returning `(pid, starttime)` identities attributed to the
/// isolated HERMES_HOME via exact environment bytes or the `/proc` ppid tree.
#[cfg(target_os = "linux")]
fn scan_home_identities(hermes_home: &Path) -> Vec<(u32, u64)> {
    let marker = hermes_home_marker_bytes(hermes_home);
    let own_pid = std::process::id();
    let pids = list_proc_pids();
    let mut tree: HashMap<u32, u64> = HashMap::new();
    for pid in &pids {
        if *pid == own_pid {
            continue;
        }
        let Some(stat) = proc_stat(*pid) else {
            continue;
        };
        if stat.state == b'Z' {
            continue;
        }
        if proc_environ_contains(*pid, &marker) {
            tree.insert(*pid, stat.starttime);
        }
    }
    if tree.is_empty() {
        return Vec::new();
    }
    loop {
        let mut grew = false;
        for pid in &pids {
            if *pid == own_pid || tree.contains_key(pid) {
                continue;
            }
            let Some(stat) = proc_stat(*pid) else {
                continue;
            };
            if stat.state == b'Z' {
                continue;
            }
            if tree.contains_key(&stat.ppid) {
                tree.insert(*pid, stat.starttime);
                grew = true;
            }
        }
        if !grew {
            break;
        }
    }
    let mut result: Vec<(u32, u64)> = tree.into_iter().collect();
    result.sort_unstable_by_key(|(pid, _)| *pid);
    result
}

#[cfg(not(target_os = "linux"))]
fn scan_home_identities(_hermes_home: &Path) -> Vec<(u32, u64)> {
    Vec::new()
}

#[cfg(not(target_os = "linux"))]
fn pid_alive_without_identity(_pid: u32) -> bool {
    false
}

/// Pids whose environment carries exactly this isolated `HERMES_HOME`,
/// expanded to every descendant still reachable via the `/proc` ppid chain.
/// Never matches by process name or process group, so the host gateway and
/// other sessions are untouched.
pub fn find_hermes_home_processes(hermes_home: &Path) -> Vec<u32> {
    scan_home_identities(hermes_home)
        .into_iter()
        .map(|(pid, _)| pid)
        .collect()
}

#[cfg(target_os = "linux")]
fn signal_pids(pids: &[(u32, u64)], signal: libc::c_int) -> usize {
    let own_pid = std::process::id();
    let own_pgid = unsafe { libc::getpgrp() };
    let target_leaders: HashSet<u32> = pids.iter().map(|(pid, _)| *pid).collect();
    let mut signalled = 0usize;
    let mut groups = HashSet::new();
    for (pid, starttime) in pids {
        if *pid <= 1 || *pid == own_pid {
            continue;
        }
        let Some(stat) = proc_stat(*pid) else {
            continue;
        };
        if stat.starttime != *starttime || stat.state == b'Z' {
            continue;
        }
        // Collect the process group before signalling: the pid may exit
        // immediately after SIGTERM and /proc/<pid>/stat would disappear.
        if stat.pgrp > 1 && stat.pgrp != own_pgid && target_leaders.contains(&(stat.pgrp as u32)) {
            groups.insert(stat.pgrp);
        }
        unsafe {
            if libc::kill(*pid as libc::pid_t, signal) == 0 {
                signalled += 1;
            }
        }
    }
    for group in groups {
        unsafe {
            libc::kill(-group, signal);
        }
    }
    signalled
}

#[cfg(not(target_os = "linux"))]
fn signal_pids(_pids: &[(u32, u64)], _signal: libc::c_int) -> usize {
    0
}

/// Report from bounded Hermes process-tree cleanup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HermesCleanupReport {
    pub matched: Vec<u32>,
    pub sigterm_sent: usize,
    pub sigkill_sent: usize,
    pub residual: Vec<u32>,
    pub platform_supported: bool,
    pub elapsed: Duration,
}

/// Terminate every process attributed to this isolated `HERMES_HOME` with a
/// bounded SIGTERM grace followed by starttime-verified SIGKILL and a final
/// residual scan.
pub fn cleanup_hermes_home_processes(
    hermes_home: &Path,
    term_grace: Duration,
) -> HermesCleanupReport {
    let lock = home_operation_lock(hermes_home);
    let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cleanup_hermes_home_processes_locked(hermes_home, None, term_grace)
}

/// Generation-gated home cleanup: every scan/signal and every wait poll runs
/// under the per-home operation lock and re-checks that `generation` still
/// owns `hermes_home`. The moment ownership is lost the cleanup aborts before
/// sending any further signal (never SIGTERM/SIGKILL towards a newer
/// generation's processes).
pub fn cleanup_hermes_home_processes_owned(
    hermes_home: &Path,
    generation: u64,
    term_grace: Duration,
) -> HermesCleanupReport {
    let lock = home_operation_lock(hermes_home);
    let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    cleanup_hermes_home_processes_locked(hermes_home, Some(generation), term_grace)
}

fn aborted_cleanup_report(
    start: Instant,
    matched: Vec<u32>,
    sigterm_sent: usize,
) -> HermesCleanupReport {
    HermesCleanupReport {
        matched,
        sigterm_sent,
        sigkill_sent: 0,
        residual: Vec::new(),
        platform_supported: cfg!(target_os = "linux"),
        elapsed: start.elapsed(),
    }
}

fn cleanup_hermes_home_processes_locked(
    hermes_home: &Path,
    owner_generation: Option<u64>,
    term_grace: Duration,
) -> HermesCleanupReport {
    let start = Instant::now();
    let is_owner = |home: &Path| {
        owner_generation.is_none_or(|generation| home_generation_is_owner(home, generation))
    };
    if !is_owner(hermes_home) {
        return aborted_cleanup_report(start, Vec::new(), 0);
    }
    let matched_entries = scan_home_identities(hermes_home);
    let matched: Vec<u32> = matched_entries.iter().map(|(pid, _)| *pid).collect();
    if matched_entries.is_empty() {
        return aborted_cleanup_report(start, matched, 0);
    }
    if !is_owner(hermes_home) {
        return aborted_cleanup_report(start, matched, 0);
    }
    let sigterm_sent = signal_pids(&matched_entries, libc::SIGTERM);
    if !wait_identities_dead_owned(&matched_entries, term_grace, &|| is_owner(hermes_home)) {
        return aborted_cleanup_report(start, matched, sigterm_sent);
    }
    if !is_owner(hermes_home) {
        return aborted_cleanup_report(start, matched, sigterm_sent);
    }
    // Never SIGKILL stale pids from the first scan blindly: re-scan for
    // newly attributed descendants and revalidate `(pid, starttime)` for
    // every originally matched identity before signalling, and only if this
    // generation still owns the home.
    let sigkill_sent =
        signal_survivors_owned(hermes_home, &matched_entries, libc::SIGKILL, &|| {
            is_owner(hermes_home)
        });
    if sigkill_sent > 0 {
        std::thread::sleep(Duration::from_millis(100));
    }
    if !is_owner(hermes_home) {
        return aborted_cleanup_report(start, matched, sigterm_sent);
    }
    let residual = residual_identities(hermes_home, &matched_entries);
    HermesCleanupReport {
        matched,
        sigterm_sent,
        sigkill_sent,
        residual,
        platform_supported: true,
        elapsed: start.elapsed(),
    }
}

/// Poll for the matched identities to exit, checking ownership before every
/// poll; returns `false` (abort) as soon as ownership is lost.
#[cfg(target_os = "linux")]
fn wait_identities_dead_owned(
    identities: &[(u32, u64)],
    grace: Duration,
    owner: &dyn Fn() -> bool,
) -> bool {
    let deadline = Instant::now() + grace;
    let mut remaining: Vec<(u32, u64)> = identities.to_vec();
    loop {
        if !owner() {
            return false;
        }
        remaining.retain(|(pid, starttime)| proc_identity_alive(*pid, *starttime));
        if remaining.is_empty() || Instant::now() >= deadline {
            return true;
        }
        if !owner() {
            return false;
        }
        let remaining_grace = deadline.saturating_duration_since(Instant::now());
        if remaining_grace.is_zero() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20).min(remaining_grace));
    }
}

#[cfg(not(target_os = "linux"))]
fn wait_identities_dead_owned(
    _identities: &[(u32, u64)],
    _grace: Duration,
    owner: &dyn Fn() -> bool,
) -> bool {
    owner()
}

#[cfg(target_os = "linux")]
fn wait_identities_dead(identities: &[(u32, u64)], grace: Duration) {
    let deadline = Instant::now() + grace;
    let mut remaining: Vec<(u32, u64)> = identities.to_vec();
    loop {
        remaining.retain(|(pid, starttime)| proc_identity_alive(*pid, *starttime));
        if remaining.is_empty() || Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(
            Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn wait_identities_dead(_identities: &[(u32, u64)], _grace: Duration) {}

/// Re-scan the home and union the result with the still-alive originally
/// matched identities, then signal with starttime verification only if
/// `owner()` still holds after the scan (the caller holds the home lock).
#[cfg(target_os = "linux")]
fn signal_survivors_owned(
    hermes_home: &Path,
    matched: &[(u32, u64)],
    signal: libc::c_int,
    owner: &dyn Fn() -> bool,
) -> usize {
    if !owner() {
        return 0;
    }
    let mut targets: HashMap<u32, u64> = scan_home_identities(hermes_home).into_iter().collect();
    for (pid, starttime) in matched {
        if proc_identity_alive(*pid, *starttime) {
            targets.insert(*pid, *starttime);
        }
    }
    if !owner() {
        return 0;
    }
    let mut list: Vec<(u32, u64)> = targets.into_iter().collect();
    list.sort_unstable_by_key(|(pid, _)| *pid);
    if list.is_empty() {
        0
    } else {
        signal_pids(&list, signal)
    }
}

#[cfg(not(target_os = "linux"))]
fn signal_survivors_owned(
    _hermes_home: &Path,
    _matched: &[(u32, u64)],
    _signal: libc::c_int,
    _owner: &dyn Fn() -> bool,
) -> usize {
    0
}

#[cfg(target_os = "linux")]
fn residual_identities(hermes_home: &Path, matched: &[(u32, u64)]) -> Vec<u32> {
    let mut residual: HashSet<u32> = scan_home_identities(hermes_home)
        .into_iter()
        .filter(|(pid, starttime)| proc_identity_alive(*pid, *starttime))
        .map(|(pid, _)| pid)
        .collect();
    for (pid, starttime) in matched {
        if proc_identity_alive(*pid, *starttime) {
            residual.insert(*pid);
        }
    }
    let mut residual: Vec<u32> = residual.into_iter().collect();
    residual.sort_unstable();
    residual
}

#[cfg(not(target_os = "linux"))]
fn residual_identities(_hermes_home: &Path, _matched: &[(u32, u64)]) -> Vec<u32> {
    Vec::new()
}

// ---- turn-scoped cleanup -------------------------------------------------------------------

/// Outcome of the bounded cleanup that follows a cancelled or abandoned turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnCleanupReport {
    /// Processes that existed before the turn and are never signalled.
    pub protected: Vec<u32>,
    /// Tool/descendant processes spawned during the turn that had to be cleaned.
    pub targets: Vec<u32>,
    pub sigterm_sent: usize,
    pub sigkill_sent: usize,
    /// Targets still alive after SIGKILL and rescan.
    pub residual: Vec<u32>,
    pub elapsed: Duration,
}

/// Clean up the processes a turn spawned: everything attributed to the home
/// except the agent, the gateway and the pre-turn baseline. Hermes terminates
/// its own tool children quickly on cancel, so the scan first waits a bounded
/// settle window for the tree to return to the baseline on its own; only then
/// does it SIGTERM→bounded wait→SIGKILL the leftovers and rescan. A residual
/// maps to `Incomplete` / `NeedsVerification(snapshot_unavailable)` upstream.
pub fn cleanup_turn_descendants(
    hermes_home: &Path,
    baseline: &[(u32, u64)],
    settle: Duration,
    term_grace: Duration,
) -> TurnCleanupReport {
    let start = Instant::now();
    let protected: HashSet<(u32, u64)> = baseline.iter().copied().collect();
    let settle_deadline = Instant::now() + settle;
    let mut ownership = GatewayOwnership::scan(hermes_home);
    loop {
        let protected_now: HashSet<(u32, u64)> = protected
            .iter()
            .copied()
            .chain(ownership.protected_identities())
            .collect();
        let targets = ownership
            .processes
            .iter()
            .filter(|process| !protected_now.contains(&(process.pid, process.starttime)))
            .map(|process| (process.pid, process.starttime))
            .collect::<Vec<_>>();
        if targets.is_empty() || Instant::now() >= settle_deadline {
            if targets.is_empty() {
                return TurnCleanupReport {
                    protected: protected_now.iter().map(|(pid, _)| *pid).collect(),
                    targets: Vec::new(),
                    sigterm_sent: 0,
                    sigkill_sent: 0,
                    residual: Vec::new(),
                    elapsed: start.elapsed(),
                };
            }
            break;
        }
        std::thread::sleep(
            Duration::from_millis(25)
                .min(settle_deadline.saturating_duration_since(Instant::now())),
        );
        ownership = GatewayOwnership::scan(hermes_home);
    }
    let ownership = GatewayOwnership::scan(hermes_home);
    let protected_now: HashSet<(u32, u64)> = protected
        .iter()
        .copied()
        .chain(ownership.protected_identities())
        .collect();
    let targets: Vec<(u32, u64)> = ownership
        .processes
        .iter()
        .filter(|process| !protected_now.contains(&(process.pid, process.starttime)))
        .map(|process| (process.pid, process.starttime))
        .collect();
    let target_pids: Vec<u32> = targets.iter().map(|(pid, _)| *pid).collect();
    let sigterm_sent = signal_pids(&targets, libc::SIGTERM);
    wait_identities_dead(&targets, term_grace);
    // Re-scan: a killed tool may have forked. Only identities outside the
    // protected set are ever signalled; the agent, the lock-verified gateway
    // and the pre-turn baseline are never touched.
    let sigkill_sent = {
        let after = GatewayOwnership::scan(hermes_home);
        let protected_after: HashSet<(u32, u64)> = protected
            .iter()
            .copied()
            .chain(after.protected_identities())
            .collect();
        let mut kill_targets: Vec<(u32, u64)> = after
            .processes
            .iter()
            .filter(|process| !protected_after.contains(&(process.pid, process.starttime)))
            .map(|process| (process.pid, process.starttime))
            .collect();
        for (pid, starttime) in &targets {
            if proc_identity_alive(*pid, *starttime)
                && !kill_targets.iter().any(|(candidate, _)| candidate == pid)
                && !protected_after.contains(&(*pid, *starttime))
            {
                kill_targets.push((*pid, *starttime));
            }
        }
        kill_targets.sort_unstable_by_key(|(pid, _)| *pid);
        if kill_targets.is_empty() {
            0
        } else {
            signal_pids(&kill_targets, libc::SIGKILL)
        }
    };
    if sigkill_sent > 0 {
        std::thread::sleep(Duration::from_millis(100));
    }
    let after = GatewayOwnership::scan(hermes_home);
    let protected_after: HashSet<(u32, u64)> = protected
        .iter()
        .copied()
        .chain(after.protected_identities())
        .collect();
    let mut residual: Vec<u32> = after
        .processes
        .iter()
        .filter(|process| !protected_after.contains(&(process.pid, process.starttime)))
        .map(|process| process.pid)
        .collect();
    for (pid, starttime) in &targets {
        if proc_identity_alive(*pid, *starttime)
            && !protected_after.contains(&(*pid, *starttime))
            && !residual.contains(pid)
        {
            residual.push(*pid);
        }
    }
    residual.sort_unstable();
    let mut protected_pids: Vec<u32> = protected_after.iter().map(|(pid, _)| *pid).collect();
    protected_pids.sort_unstable();
    TurnCleanupReport {
        protected: protected_pids,
        targets: target_pids,
        sigterm_sent,
        sigkill_sent,
        residual,
        elapsed: start.elapsed(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_ownership_latest_generation_wins_and_only_the_owner_releases() {
        let work = tempfile::tempdir().unwrap();
        let home = work.path().join("home");
        assert_eq!(home_owner_generation(&home), None);
        let first = HomeOwnership::acquire(&home);
        assert!(!first.taken_over());
        assert!(first.is_owner());
        assert_eq!(home_owner_generation(&home), Some(first.generation()));
        // A new generation for the same home takes over; the old token is
        // stale from then on and its release never touches the registry.
        let second = HomeOwnership::acquire(&home);
        assert!(
            second.taken_over(),
            "a previous generation still held the home"
        );
        assert!(second.is_owner());
        assert!(!first.is_owner(), "the latest acquire wins");
        drop(first);
        assert_eq!(home_owner_generation(&home), Some(second.generation()));
        // Homes are independent.
        let other = work.path().join("other");
        let third = HomeOwnership::acquire(&other);
        assert!(!third.taken_over());
        assert!(second.is_owner() && third.is_owner());
        drop(second);
        assert_eq!(home_owner_generation(&home), None);
        assert!(third.is_owner());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stale_starttime_is_never_signalled() {
        let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .spawn()
            .unwrap();
        let pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut stat = None;
        while Instant::now() < deadline {
            if let Some(current) = proc_stat(pid) {
                stat = Some(current);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let stat = stat.expect("spawned child stat");
        let signalled = signal_pids(&[(pid, stat.starttime.wrapping_add(1))], libc::SIGTERM);
        assert_eq!(signalled, 0, "stale starttime must block signalling");
        assert!(proc_identity_alive(pid, stat.starttime));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn residual_classification_maps_only_live_processes_to_verification() {
        let work = tempfile::tempdir().unwrap();
        let home = work.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let clean = classify_residual(&home);
        assert_eq!(
            clean,
            GatewayResidual::Clean {
                stale_files: Vec::new()
            }
        );
        assert!(!clean.needs_verification());
        std::fs::write(
            home.join(GATEWAY_LOCK_FILE),
            "{\"pid\": 1, \"hermes_home\": \"x\"}",
        )
        .unwrap();
        std::fs::write(home.join(GATEWAY_STATE_FILE), "{}").unwrap();
        let stale = classify_residual(&home);
        assert_eq!(
            stale,
            GatewayResidual::Clean {
                stale_files: vec![GATEWAY_LOCK_FILE, GATEWAY_STATE_FILE]
            }
        );
        assert!(!stale.needs_verification());
        assert_eq!(stale.code(), "gateway_clean");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lock_state_cross_checks_hermes_home_without_retaining_argv() {
        let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let work = tempfile::tempdir().unwrap();
        let home = work.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut other = std::process::Command::new("/bin/sleep")
            .arg("30")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .spawn()
            .unwrap();
        let other_pid = other.id();
        let foreign = home.join("foreign.json");
        std::fs::write(
            &foreign,
            format!(
                "{{\"pid\": {other_pid}, \"hermes_home\": \"/elsewhere\", \"argv\": [\"secret-argv\"], \"kind\": \"hermes-gateway\"}}"
            ),
        )
        .unwrap();
        let _ = std::fs::rename(&foreign, home.join(GATEWAY_LOCK_FILE));
        let ownership = GatewayOwnership::scan(&home);
        assert!(ownership.processes.is_empty());
        assert_eq!(ownership.lock.recorded_pid, Some(other_pid));
        assert_eq!(ownership.lock.hermes_home_matches, Some(false));
        assert_eq!(ownership.lock.recorded_pid_attributed, Some(false));
        // A foreign hermes_home is never attributed, so it is not a residual
        // of this home either: nothing is signalled and nothing is claimed.
        let residual = classify_residual(&home);
        assert_eq!(
            residual,
            GatewayResidual::Clean {
                stale_files: vec![GATEWAY_LOCK_FILE]
            }
        );
        assert!(!format!("{ownership:?}").contains("secret-argv"));
        let _ = other.kill();
        let _ = other.wait();
    }

    /// Spawn `sleep` with `HERMES_HOME=home` detached from this process (its
    /// parent `sh` exits immediately, so it is reparented to init): the real
    /// shape of a gateway that outlived its agent.
    #[cfg(target_os = "linux")]
    fn spawn_reparented(home: &Path) -> u32 {
        let output = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg("sleep 120 >/dev/null 2>&1 & echo $!")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HERMES_HOME", home)
            .output()
            .unwrap();
        let pid: u32 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .expect("background pid");
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if proc_stat(pid).is_some_and(|stat| stat.ppid != std::process::id()) {
                break;
            }
            assert!(Instant::now() < deadline, "process must be reparented");
            std::thread::sleep(Duration::from_millis(20));
        }
        pid
    }

    /// The real Hermes 1.0.0 `gateway.lock`/`gateway.pid` shape.
    fn lock_record(home: &str, pid: u32) -> String {
        serde_json::json!({
            "argv": ["hermes-gateway", "run"],
            "hermes_home": home,
            "kind": "hermes-gateway",
            "pid": pid,
            "pidns": 4026531841u64,
            "start_time": "2026-09-24T00:00:00Z",
        })
        .to_string()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reparented_gateway_named_by_a_matching_lock_is_recognised() {
        let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let work = tempfile::tempdir().unwrap();
        let home = work.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let home_text = home.to_string_lossy().into_owned();
        let pid = spawn_reparented(&home);
        let starttime = proc_stat(pid).expect("live pid").starttime;
        // Without bookkeeping files a reparented process is only a descendant
        // (no structural gateway guess is made).
        let before = GatewayOwnership::scan(&home);
        assert!(!before.gateway_alive());
        assert_eq!(before.processes[0].role, OwnedProcessRole::Descendant);
        // The real `gateway.lock`/`gateway.pid` shape names this home and the
        // pid: that is sufficient proof, the ppid no longer matters.
        std::fs::write(home.join(GATEWAY_LOCK_FILE), lock_record(&home_text, pid)).unwrap();
        std::fs::write(home.join(GATEWAY_PID_FILE), lock_record(&home_text, pid)).unwrap();
        let ownership = GatewayOwnership::scan(&home);
        assert_eq!(ownership.processes.len(), 1);
        assert_eq!(ownership.processes[0].role, OwnedProcessRole::Gateway);
        assert!(ownership.gateway_alive());
        assert!(!ownership.agent_alive());
        assert!(ownership.protected_identities().contains(&(pid, starttime)));
        assert_eq!(ownership.lock.hermes_home_matches, Some(true));
        assert_eq!(ownership.lock.recorded_pid, Some(pid));
        assert_eq!(ownership.lock.recorded_pid_attributed, Some(true));
        assert!(!ownership.lock.records_conflict);
        let residual = classify_residual(&home);
        assert_eq!(
            residual,
            GatewayResidual::Processes {
                count: 1,
                gateway_alive: true,
                stale_files: vec![GATEWAY_LOCK_FILE, GATEWAY_PID_FILE],
            }
        );
        assert!(residual.needs_verification());
        // The session-level cleanup removes exactly this home's processes.
        let report = cleanup_hermes_home_processes(&home, Duration::from_millis(500));
        assert!(report.platform_supported);
        assert!(report.residual.is_empty());
        assert!(!proc_identity_alive(pid, starttime));
        let after = classify_residual(&home);
        assert_eq!(
            after,
            GatewayResidual::Clean {
                stale_files: vec![GATEWAY_LOCK_FILE, GATEWAY_PID_FILE]
            }
        );
        assert!(!after.needs_verification());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn lock_records_merge_prefers_matching_home_and_flags_live_conflicts() {
        use serde_json::json;
        let _iso_guard = crate::mcp_bridge::tests::PROCESS_ISOLATED_TEST_LOCK.blocking_lock();
        let work = tempfile::tempdir().unwrap();
        let home = work.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let home_text = home.to_string_lossy().into_owned();
        let write = |name: &str, value: serde_json::Value| {
            std::fs::write(home.join(name), value.to_string()).unwrap();
        };
        // A dead pid: spawn and reap so it is not live.
        let mut short = std::process::Command::new("/bin/sleep")
            .arg("0")
            .env_clear()
            .spawn()
            .unwrap();
        let _ = short.wait();
        let dead_pid = short.id();
        // (a) A non-matching lock never overrides a matching pid file; dead
        // stale pids from an earlier generation are not a conflict.
        write(
            GATEWAY_LOCK_FILE,
            json!({"pid": dead_pid, "hermes_home": "/dead", "kind": "hermes-gateway"}),
        );
        write(
            GATEWAY_PID_FILE,
            json!({"pid": dead_pid, "hermes_home": home_text, "kind": "hermes-gateway"}),
        );
        let ownership = GatewayOwnership::scan(&home);
        assert!(ownership.processes.is_empty());
        assert_eq!(ownership.lock.hermes_home_matches, Some(true));
        assert_eq!(ownership.lock.recorded_pid, Some(dead_pid));
        assert_eq!(ownership.lock.recorded_pid_attributed, Some(false));
        assert!(!ownership.lock.records_conflict);
        assert_eq!(
            classify_residual(&home),
            GatewayResidual::Clean {
                stale_files: vec![GATEWAY_LOCK_FILE, GATEWAY_PID_FILE]
            }
        );
        // (b) A live unrelated pid in the non-preferred record contradicts
        // the matching dead one: kept for verification instead of being
        // silently dropped, and never signalled.
        let mut unrelated = std::process::Command::new("/bin/sleep")
            .arg("30")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HERMES_HOME", work.path().join("elsewhere"))
            .spawn()
            .unwrap();
        let unrelated_pid = unrelated.id();
        write(
            GATEWAY_LOCK_FILE,
            json!({"pid": dead_pid, "hermes_home": home_text, "kind": "hermes-gateway"}),
        );
        write(
            GATEWAY_PID_FILE,
            json!({"pid": unrelated_pid, "hermes_home": "/dead", "kind": "hermes-gateway"}),
        );
        let ownership = GatewayOwnership::scan(&home);
        assert_eq!(ownership.lock.hermes_home_matches, Some(true));
        assert_eq!(ownership.lock.recorded_pid, Some(dead_pid));
        assert!(ownership.lock.records_conflict);
        let residual = classify_residual(&home);
        assert_eq!(residual, GatewayResidual::ConflictingLockRecords);
        assert!(residual.needs_verification());
        assert!(unrelated.id() == unrelated_pid && proc_stat(unrelated_pid).is_some());
        // (c) A live unrelated pid inside the matching record is an
        // unattributed recorded pid: ownership cannot be proven.
        write(
            GATEWAY_PID_FILE,
            json!({"pid": unrelated_pid, "hermes_home": home_text, "kind": "hermes-gateway"}),
        );
        write(
            GATEWAY_LOCK_FILE,
            json!({"pid": unrelated_pid, "hermes_home": home_text, "kind": "hermes-gateway"}),
        );
        assert_eq!(
            classify_residual(&home),
            GatewayResidual::UnattributedRecordedPid {
                recorded_pid: unrelated_pid
            }
        );
        let _ = unrelated.kill();
        let _ = unrelated.wait();
    }
}
