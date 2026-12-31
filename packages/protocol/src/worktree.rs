//! Independent local approvals on each end of one read-only Linux connection.
use serde::{Deserialize, Serialize};

pub const WORKTREE_CAPABILITY: &str = "worktree_inspection_v1";

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreePermit {
    pub isolated_linux: bool,
    pub username: String,
    pub repo: String,
    pub repo_id: i64,
    pub session_id: String,
    pub environment_id: String,
    pub instance_id: String,
    pub system_account: String,
    pub uid: u32,
    pub project: String,
    pub directory: String,
    pub common_dir: String,
    /// (device, inode) of the project, checkout, gitdir and common directory.
    pub directories: [(u64, u64); 4],
    pub config_sha256: String,
    pub branch: String,
}

impl WorktreePermit {
    pub fn valid(&self) -> bool {
        self.isolated_linux
            && self.repo_id > 0
            && crate::is_valid_instance_id(&self.instance_id)
            && [
                &self.session_id,
                &self.environment_id,
                &self.username,
                &self.system_account,
                &self.repo,
                &self.project,
                &self.directory,
                &self.common_dir,
                &self.branch,
            ]
            .iter()
            .all(|s| !s.trim().is_empty() && !s.contains(char::is_control))
            && self
                .branch
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-/".contains(&c))
            && !matches!(self.branch.as_str(), "HEAD" | "main" | "master")
            && self
                .directories
                .iter()
                .all(|&(dev, ino)| dev == self.directories[0].0 && ino != 0)
            && self.config_sha256.len() == 64
            && self.config_sha256.bytes().all(|c| c.is_ascii_hexdigit())
    }
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeProbe {
    pub request_id: String,
    pub generation: u64,
    pub permit: WorktreePermit,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeVersion {
    pub head: String,
    pub tree: String,
    pub manifest: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeInspection {
    pub probe: WorktreeProbe,
    pub version: Option<WorktreeVersion>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorktreeFrame {
    ReleaseWorktree(Box<ReleaseRequest>),
    ReleaseWorktreeReply(Box<ReleaseReply>),
    TaskWorktree(Box<WorktreeRequest>),
    TaskWorktreeReply(Box<WorktreeReply>),
    RunPatch(Box<crate::PatchRequest>),
    PatchReply(Box<crate::PatchReply>),
    InspectDevelopment(Box<DevelopmentProbe>),
    DevelopmentInspection(Box<DevelopmentInspection>),
    InspectWorktree(WorktreeProbe),
    SampleResources(WorktreeProbe),
    ResourceSample(Box<ResourceReply>),
    WorktreeInspection(WorktreeInspection),
    RunProjectCheck(Box<ProjectCheck>),
    LookupProjectCheck {
        generation: u64,
        check: Box<ProjectCheck>,
    },
    ProjectReceipt(Box<ProjectReceipt>),
}

pub const RESOURCE_SAMPLE: &str = "resource_sample_v1";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceReply {
    pub probe: WorktreeProbe,
    pub sample: Option<ResourceSample>,
}

/// A single device observation. Neither quotas nor scheduling decisions.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceSample {
    pub sampled_ms: u64,
    pub cpu_idle_percent: u8,
    pub memory_kib: u64,
    pub disk_kib: u64,
}

impl ResourceSample {
    pub fn valid_at(&self, now_ms: u64) -> bool {
        self.sampled_ms > 0
            && self.sampled_ms.abs_diff(now_ms) < 30_000
            && self.cpu_idle_percent <= 100
            && self.memory_kib < 1 << 53
            && self.disk_kib < 1 << 53
    }
}

pub const PROJECT_LOOKUP: &str = "project_lookup_v1";
pub const PROJECT_CHECK: &str = "just_check_v1";

/// Never contains a command line, environment, runtime path or credentials.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCheck {
    pub probe: WorktreeProbe,
    pub version: WorktreeVersion,
    pub recipe: String,
    pub task_id: String,
    pub attempt_id: String,
    pub revision: u64,
    pub authority: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CheckResult {
    NotRun,
    Changed,
    Incomplete,
    Finished,
    Unknown,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Suite {
    pub unit: String,
    pub passed: u32,
    pub failed: u32,
    pub ignored: u32,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckSummary {
    pub suites: Vec<Suite>,
    pub first_failure: Option<String>,
    pub incomplete: bool,
}

// Only fixed unit names and steps from the project recipe can leave the Daemon.
pub const RUST_UNITS: &[&str] = &[
    "apps/cli",
    "apps/daemon",
    "apps/server",
    "packages/protocol",
    "packages/github",
    "packages/offline",
];
pub const NODE_UNITS: &[&str] = &["apps/web", "packages/ui"];

pub fn check_steps(unit: &str) -> &'static [&'static str] {
    if RUST_UNITS.contains(&unit) {
        &[
            "cargo clippy --all-targets -- -D warnings",
            "cargo fmt --check",
            "cargo test",
        ]
    } else if NODE_UNITS.contains(&unit) {
        &["npm run lint", "npm run typecheck", "npm run test"]
    } else {
        &[]
    }
}

pub fn check_step(text: &str) -> Option<(&str, &str)> {
    let (unit, step) = text.split_once(": ")?;
    check_steps(unit).contains(&step).then_some((unit, step))
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckReport {
    pub result: CheckResult,
    pub started_ms: Option<u64>,
    pub ended_ms: Option<u64>,
    pub elapsed_ms: Option<u64>,
    pub exit_code: Option<i32>,
    pub summary: CheckSummary,
}

impl CheckReport {
    pub fn unknown() -> Self {
        Self {
            result: CheckResult::Unknown,
            started_ms: None,
            ended_ms: None,
            elapsed_ms: None,
            exit_code: None,
            summary: CheckSummary::default(),
        }
    }

    pub fn valid(&self) -> bool {
        let summary = &self.summary;
        if summary.suites.len() > NODE_UNITS.len() + RUST_UNITS.len()
            || summary.suites.iter().enumerate().any(|(i, s)| {
                check_steps(&s.unit).is_empty()
                    || summary.suites[..i].iter().any(|other| other.unit == s.unit)
            })
            || summary
                .first_failure
                .as_deref()
                .is_some_and(|s| check_step(s).is_none())
            || self.exit_code.is_some_and(|c| !(0..=125).contains(&c))
        {
            return false;
        }
        let timed = self.started_ms.is_some()
            && self.ended_ms >= self.started_ms
            && self.elapsed_ms.is_some();
        match self.result {
            CheckResult::Finished => {
                timed
                    && match self.exit_code {
                        Some(0) => {
                            !summary.incomplete
                                && summary.first_failure.is_none()
                                && !summary.suites.is_empty()
                                && summary.suites.iter().all(|s| s.failed == 0 && s.passed > 0)
                        }
                        Some(1..=125) => true,
                        _ => false,
                    }
            }
            CheckResult::NotRun => {
                self.started_ms.is_none()
                    && self.exit_code.is_none()
                    && self.elapsed_ms.is_none()
                    && self.ended_ms.is_none()
                    && summary == &CheckSummary::default()
            }
            CheckResult::Changed => timed && self.exit_code.is_some(),
            CheckResult::Incomplete => timed,
            // A real exit can outlive our ability to verify the input.
            CheckResult::Unknown => self == &Self::unknown() || (timed && self.exit_code.is_some()),
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectReceipt {
    pub check: ProjectCheck,
    pub report: CheckReport,
}

/// The only tested tool version. This scope lets a fresh session ask about
/// named source files. It carries no patch, command or launch authority.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevelopmentScope {
    pub codex_version: String,
    pub files: Vec<String>,
}

impl DevelopmentScope {
    pub fn valid(&self) -> bool {
        self.codex_version == "0.179.0"
            && (1..=16).contains(&self.files.len())
            && self.files.windows(2).all(|pair| pair[0] < pair[1])
            && self.files.iter().all(|file| {
                file.len() <= 240
                    && crate::validate_relative_file_path(file, false).is_ok()
                    && file.split('/').all(|part| {
                        !part.starts_with('.')
                            && part
                                .bytes()
                                .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
                    })
                    && matches!(
                        file.rsplit_once('.'),
                        Some((
                            _,
                            "rs" | "ts" | "tsx" | "js" | "mjs" | "py" | "go" | "c" | "cpp" | "h"
                        ))
                    )
            })
    }
}

pub const DEVELOPMENT_CAPABILITY: &str = "development_v1";

pub fn development_root(id: &str) -> bool {
    id.strip_prefix("dev_")
        .is_some_and(|v| v.len() == 32 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevelopmentProbe {
    pub probe: WorktreeProbe,
    pub scope: DevelopmentScope,
    pub authority: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevelopmentInspection {
    pub request: DevelopmentProbe,
    pub version: Option<WorktreeVersion>,
}

pub const TASK_WORKTREE: &str = "task_worktree_v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskWorktreePermit {
    pub base: String,
    /// Sorted (ticket number, stable issue ID) pairs from local registration.
    pub tickets: Vec<(i64, i64)>,
}

impl TaskWorktreePermit {
    pub fn valid_for(&self, p: &WorktreePermit) -> bool {
        p.valid()
            && p.uid != 0
            && p.session_id == "new"
            && std::path::Path::new(&p.project).is_absolute()
            && !p.project.ends_with('/')
            && crate::is_valid_git_oid(&self.base)
            && (1..=32).contains(&self.tickets.len())
            && self.tickets.windows(2).all(|w| w[0].0 < w[1].0)
            && self.tickets.iter().enumerate().all(|(i, &(n, id))| {
                n > 0 && id > 0 && !self.tickets[..i].iter().any(|t| t.1 == id)
            })
    }

    pub fn target(&self, repo: i64, number: i64) -> Option<(i64, String)> {
        let id = self.tickets.iter().find(|t| t.0 == number)?.1;
        Some((id, format!("clowder-{repo}-{id}")))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeIntent {
    pub operation_id: String,
    pub task_id: String,
    pub attempt_id: String,
    pub generation: u64,
    pub authority: u64,
    pub base: WorktreeVersion,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorktreeAction {
    Inspect,
    Create,
    Lookup,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeRequest {
    pub probe: WorktreeProbe,
    pub grant: TaskWorktreePermit,
    pub number: i64,
    pub action: WorktreeAction,
    pub intent: Option<WorktreeIntent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum WorktreeResult {
    Conflict,
    Partial,
    Created {
        worktree: (u64, u64),
        git_dir: (u64, u64),
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeReply {
    pub request: WorktreeRequest,
    pub preview: Option<WorktreeVersion>,
    pub result: Option<WorktreeResult>,
    pub observed: Option<WorktreeObservation>,
}

/// Presence alone cannot establish ownership or authorize cleanup.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeObservation {
    pub directory: bool,
    pub metadata: bool,
    pub branch: bool,
}

pub const WORKTREE_RELEASE: &str = "worktree_release_v1";

/// A cleanup is always a separate operation. Its creation reference is
/// read-only and must resolve in the original device journal.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseRequest {
    pub creation: WorktreeRequest,
    pub worktree: (u64, u64),
    pub git_dir: (u64, u64),
    pub action: ReleaseAction,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseIntent {
    pub operation: String,
    pub generation: u64,
    pub authority: u64,
    pub revision: u64,
    pub version: WorktreeVersion,
    pub delivery: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReleaseAction {
    Inspect,
    Remove(ReleaseIntent),
    Lookup(ReleaseIntent),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseReply {
    pub request: ReleaseRequest,
    pub bytes: Option<u64>,
    pub status: ReleaseStatus,
}

#[derive(Serialize, Deserialize)]
pub enum ReleaseStatus {
    Clean(WorktreeVersion),
    Busy,
    Changed,
    Unknown,
    Removed,
}
