//! A one-shot push to the registered local substitute. No URL or command input.
use crate::{WorktreeProbe, WorktreeVersion, is_valid_chat_request_id, is_valid_git_oid};
use serde::{Deserialize, Serialize};

pub const CANDIDATE_PUSH: &str = "candidate_push_v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushPermit {
    pub pre_push: String,
    pub remote: (u64, u64),
    pub number: i64,
}

impl PushPermit {
    pub fn valid_for(&self, branch: &str) -> bool {
        let Some((kind, name)) = branch.split_once('/') else {
            return false;
        };
        branch.len() <= 200
            && matches!(
                kind,
                "feat"
                    | "fix"
                    | "test"
                    | "docs"
                    | "chore"
                    | "refactor"
                    | "perf"
                    | "build"
                    | "ci"
                    | "style"
                    | "revert"
            )
            && self.number > 0
            && name
                .strip_prefix(&format!("{}-", self.number))
                .is_some_and(|s| {
                    !s.is_empty()
                        && s.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                })
            && self.remote.1 > 0
            && crate::is_valid_sha256_hex(&self.pre_push)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushIntent {
    pub task_id: String,
    pub attempt_id: String,
    pub operation_id: String,
    pub generation: u64,
    pub revision: u64,
    pub authority: u64,
    pub permit: PushPermit,
    pub base: String,
    pub version: WorktreeVersion,
    pub expected: Option<String>,
}

impl PushIntent {
    pub fn valid(&self) -> bool {
        self.version.valid()
            && self.version.head.len() == 40
            && self.base.len() == 40
            && is_valid_git_oid(&self.base)
            && self.base != self.version.head
            && self.expected.as_ref().is_none_or(|s| {
                s.len() == 40 && is_valid_git_oid(s) && *s != self.version.head && *s != self.base
            })
            && [&self.task_id, &self.attempt_id, &self.operation_id]
                .into_iter()
                .all(|s| is_valid_chat_request_id(s))
            && self.generation > 0
            && self.authority > 0
            && self.revision > 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushAction {
    Inspect,
    Publish,
    Lookup,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushRequest {
    pub probe: WorktreeProbe,
    pub intent: PushIntent,
    pub action: PushAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushRemote {
    pub head: Option<String>,
}

impl PushRemote {
    pub fn valid(&self) -> bool {
        self.head
            .as_ref()
            .is_none_or(|s| s.len() == 40 && is_valid_git_oid(s))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushResult {
    Changed,
    Rejected,
    Pushed,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushReport {
    pub result: PushResult,
    pub started_ms: u64,
    pub ended_ms: u64,
    pub hook_exit: Option<i32>,
    pub git_exit: Option<i32>,
    pub remote: Option<PushRemote>,
}

impl PushReport {
    pub fn valid_for(&self, head: &str) -> bool {
        self.started_ms > 0
            && self.ended_ms >= self.started_ms
            && self.remote.as_ref().is_none_or(PushRemote::valid)
            && match self.result {
                PushResult::Pushed => {
                    self.hook_exit == Some(0)
                        && self.git_exit == Some(0)
                        && self.remote.as_ref().and_then(|r| r.head.as_deref()) == Some(head)
                }
                PushResult::Rejected => {
                    matches!(self.hook_exit, Some(1..=125))
                        && matches!(self.git_exit, Some(1..=125))
                        && self.remote.is_some()
                }
                PushResult::Changed => {
                    self.remote.is_some()
                        && matches!(self.git_exit, None | Some(1..=125))
                        && matches!(self.hook_exit, None | Some(0))
                }
                PushResult::Unknown => true,
            }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PushReply {
    pub request: PushRequest,
    pub observed: Option<PushRemote>,
    pub report: Option<PushReport>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PushFrame {
    CandidatePush(PushRequest),
    PushReply(PushReply),
}

#[cfg(test)]
#[test]
fn candidate_push_only_accepts_the_ticket_branch_and_verified_hook_and_tip() {
    let permit = PushPermit {
        pre_push: "a".repeat(64),
        remote: (2, 3),
        number: 42,
    };
    assert!(permit.valid_for("feat/42-demo"));
    for branch in [
        "main",
        "dev",
        "feat/shared",
        "feat/420-demo",
        "feat/42-../other",
    ] {
        assert!(!permit.valid_for(branch));
    }
    let head = "b".repeat(40);
    let mut report = PushReport {
        result: PushResult::Pushed,
        started_ms: 1,
        ended_ms: 2,
        hook_exit: Some(0),
        git_exit: Some(0),
        remote: Some(PushRemote {
            head: Some(head.clone()),
        }),
    };
    assert!(report.valid_for(&head));
    report.hook_exit = None;
    assert!(!report.valid_for(&head));
    report.hook_exit = Some(19);
    assert!(!report.valid_for(&head));
    report.hook_exit = Some(0);
    assert!(!report.valid_for(&"e".repeat(40)));
}
