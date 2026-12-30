//! The browser never supplies either revision.
use crate::{GIT_DIFF_MAX_BYTES, GIT_STATUS_MAX_ENTRIES, WorktreeProbe, WorktreeVersion};
use serde::{Deserialize, Serialize};

pub const CANDIDATE_DIFF_CAPABILITY: &str = "candidate_diff_v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateRequest {
    pub probe: WorktreeProbe,
    pub base: WorktreeVersion,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CandidateFrame {
    CompareCandidate(CandidateRequest),
    CandidateComparison(CandidateComparison),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateComparison {
    pub request: CandidateRequest,
    pub diff: Option<CandidateDiff>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateDiff {
    pub version: WorktreeVersion,
    pub files: Vec<CandidateFile>,
    pub patch: CandidatePatch,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateFile {
    pub path: String,
    pub binary: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "content",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum CandidatePatch {
    Text(String),
    ListLimit,
    TooLarge,
    NonText,
}

impl WorktreeVersion {
    pub fn valid(&self) -> bool {
        crate::is_valid_git_oid(&self.head)
            && self.head.len() == self.tree.len()
            && crate::is_valid_git_oid(&self.tree)
            && crate::is_valid_sha256_hex(&self.manifest)
    }
}

impl CandidateDiff {
    pub fn valid_for(&self, base: &WorktreeVersion) -> bool {
        let mut paths = std::collections::HashSet::new();
        let limited = matches!(self.patch, CandidatePatch::ListLimit);
        base.valid()
            && self.version.valid()
            && self.version.head.len() == base.head.len()
            && (self.version.head != base.head || self.version == *base)
            && (self.version.tree == base.tree) == (self.files.is_empty() && !limited)
            && self.files.len() <= GIT_STATUS_MAX_ENTRIES
            && self.files.iter().all(|f| {
                crate::validate_relative_file_path(&f.path, false).is_ok() && paths.insert(&f.path)
            })
            && self.files.iter().map(|f| f.path.len()).sum::<usize>() <= GIT_DIFF_MAX_BYTES
            && match &self.patch {
                CandidatePatch::Text(text) => {
                    text.is_empty() == self.files.is_empty()
                        && text.len() <= GIT_DIFF_MAX_BYTES
                        && !text.contains('\0')
                }
                CandidatePatch::ListLimit => self.files.is_empty(),
                _ => !self.files.is_empty(),
            }
    }
}
