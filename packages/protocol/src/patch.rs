//! One offline Codex turn, stopped at each original file-change request.
use crate::{DevelopmentProbe, InteractionDecision, WorktreeVersion};
use serde::{Deserialize, Serialize};

pub const MAX_PATCH_DIFF_BYTES: usize = 8 * 1024;
pub const PATCH_CAPABILITY: &str = "development_patch_v1";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilePatch {
    pub item: String,
    pub path: String,
    pub diff: String,
    pub before: String,
    pub after: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchAnswer {
    pub patch: FilePatch,
    pub decision: InteractionDecision,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchRequest {
    pub target: DevelopmentProbe,
    pub base: WorktreeVersion,
    pub task_id: String,
    pub attempt_id: String,
    pub revision: u64,
    pub answer: Option<PatchAnswer>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchReceipt {
    pub answer: PatchAnswer,
    pub native_status: String,
    pub started: u64,
    pub ended: u64,
    pub readback: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchProgress {
    pub receipt: Option<PatchReceipt>,
    pub pending: Option<FilePatch>,
    pub test_exit: Option<i32>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchReply {
    pub request: PatchRequest,
    pub progress: Option<PatchProgress>,
}
