//! One separately authorized operation on an exclusive, synthetic checkout.
use crate::{WorktreeProbe, WorktreeVersion};
use serde::{Deserialize, Serialize};

pub const CANDIDATE_COMMIT: &str = "candidate_commit_v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitPermit {
    pub files: Vec<String>,
    pub pre_commit: String,
    pub commit_msg: String,
}

impl CommitPermit {
    pub fn valid(&self) -> bool {
        (1..=100).contains(&self.files.len())
            && self.files.windows(2).all(|p| p[0] < p[1])
            && self
                .files
                .iter()
                .all(|p| crate::validate_relative_file_path(p, false).is_ok())
            && crate::is_valid_sha256_hex(&self.pre_commit)
            && crate::is_valid_sha256_hex(&self.commit_msg)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitTarget {
    pub probe: WorktreeProbe,
    pub permit: CommitPermit,
    pub base: WorktreeVersion,
    pub head: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitPlan {
    pub tree: String,
    pub manifest: String,
    pub index: String,
    pub changes: Vec<String>,
}

impl CommitPlan {
    pub fn valid_for(&self, target: &CommitTarget) -> bool {
        target.base.valid()
            && target.permit.valid()
            && self.tree != target.base.tree
            && self.tree.len() == target.base.head.len()
            && crate::is_valid_git_oid(&self.tree)
            && crate::is_valid_sha256_hex(&self.manifest)
            && crate::is_valid_sha256_hex(&self.index)
            && self.changes.len() == target.permit.files.len()
            && self
                .changes
                .iter()
                .all(|s| matches!(s.as_str(), "A" | "M" | "D"))
    }
}

pub fn valid_commit_subject(message: &str) -> bool {
    let Some((prefix, summary)) = message.split_once(": ") else {
        return false;
    };
    let prefix = prefix.strip_suffix('!').unwrap_or(prefix);
    let kind = if let Some((kind, scope)) = prefix.split_once('(') {
        let Some(scope) = scope.strip_suffix(')') else {
            return false;
        };
        if scope.is_empty()
            || !scope
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._/-".contains(&c))
        {
            return false;
        }
        kind
    } else {
        prefix
    };
    matches!(
        kind,
        "feat"
            | "fix"
            | "docs"
            | "style"
            | "refactor"
            | "perf"
            | "test"
            | "build"
            | "ci"
            | "chore"
            | "revert"
    ) && message.chars().count() <= 100
        && !message.contains(char::is_control)
        && summary.trim() == summary
        && !summary.ends_with(['。', '.'])
        && summary.chars().any(|c| ('一'..='鿿').contains(&c))
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitIntent {
    pub task_id: String,
    pub head: String,
    pub permit: CommitPermit,
    pub attempt_id: String,
    pub revision: u64,
    pub authority: u64,
    pub plan: CommitPlan,
    pub message: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitRequest {
    pub target: CommitTarget,
    pub intent: Option<CommitIntent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum CommitResult {
    Changed,
    Rejected,
    Committed,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitReport {
    pub result: CommitResult,
    pub exit_code: Option<i32>,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub head: Option<String>,
    pub parent: Option<String>,
    pub tree: Option<String>,
}

impl CommitReport {
    pub fn valid_for(&self, target: &CommitTarget, plan: &CommitPlan) -> bool {
        if self.started_ms == 0 || self.ended_ms < self.started_ms {
            return false;
        }
        if self.result == CommitResult::Committed {
            return self.exit_code == Some(0)
                && self.head.as_ref().is_some_and(|h| {
                    crate::is_valid_git_oid(h)
                        && h.len() == target.head.len()
                        && *h != target.head
                        && *h != target.base.head
                })
                && self.parent.as_ref() == Some(&target.base.head)
                && self.tree.as_ref() == Some(&plan.tree);
        }
        self.head.is_none()
            && self.parent.is_none()
            && self.tree.is_none()
            && match self.result {
                CommitResult::Changed => matches!(self.exit_code, None | Some(0)),
                CommitResult::Rejected => matches!(self.exit_code, Some(1..=125)),
                CommitResult::Unknown => true,
                CommitResult::Committed => false,
            }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitReply {
    pub request: CommitRequest,
    pub preview: Option<CommitPlan>,
    pub report: Option<CommitReport>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CommitFrame {
    CandidateCommit(CommitRequest),
    CommitReply(CommitReply),
}
