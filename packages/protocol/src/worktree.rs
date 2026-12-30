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
    InspectWorktree(WorktreeProbe),
    WorktreeInspection(WorktreeInspection),
}
