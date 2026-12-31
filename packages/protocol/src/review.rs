//! The normal delegation envelope is carried only inside a registered
//! review exchange. Ordinary chat and delegation handlers never see the packet.
use crate::{DelegationSubmit, WorktreeVersion};
use serde::{Deserialize, Serialize};

pub const REVIEW_RECEIPT: &str = "review_receipt_v1";
pub const REVIEW_LOOKUP: &str = "review_lookup_v1";
pub const REVIEW_CAPABILITY: &str = "review_v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewTarget {
    pub environment_id: String,
    pub system_account: String,
    pub instance_id: String,
}

impl ReviewTarget {
    pub fn valid(&self) -> bool {
        crate::is_valid_environment_id(&self.environment_id)
            && crate::is_valid_system_account(&self.system_account)
            && crate::is_valid_instance_id(&self.instance_id)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewProbe {
    pub target: ReviewTarget,
    pub generation: u64,
    pub repo: String,
    pub repo_id: i64,
    pub branch: String,
    pub version: WorktreeVersion,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewJob {
    pub submit: DelegationSubmit,
    pub prompt: String,
}

impl ReviewProbe {
    pub fn delegate(
        &self,
        parent: &str,
        id: &str,
        request: &str,
        child: &str,
        prompt: String,
    ) -> Option<ReviewJob> {
        if !self.version.valid()
            || parent == child
            || prompt.trim().is_empty()
            || prompt.len() > 128 * 1024
        {
            return None;
        }
        let digest = crate::delegation::sha256_hex(&serde_json::to_vec(&(self, &prompt)).ok()?);
        let submit = DelegationSubmit {
            message_type: crate::DELEGATION_SUBMIT_TYPE.into(),
            parent_session_id: parent.into(),
            delegation_id: id.into(),
            child_session_id: child.into(),
            child_request_id: request.into(),
            environment_id: self.target.environment_id.clone(),
            expected_system_account: self.target.system_account.clone(),
            instance_id: self.target.instance_id.clone(),
            connection_generation: self.generation,
            directory: "/repo".into(),
            allow_create_session: true,
            manual_interactions: false,
            provider_id: "offline".into(),
            model_id: "gpt-5.4".into(),
            variant: String::new(),
            task_text: format!("review {digest}"),
            references: Vec::new(),
        };
        crate::validate_delegation_submit(&submit).ok()?;
        Some(ReviewJob { submit, prompt })
    }
}

impl ReviewJob {
    pub fn valid_for(&self, probe: &ReviewProbe) -> bool {
        let s = &self.submit;
        probe
            .delegate(
                &s.parent_session_id,
                &s.delegation_id,
                &s.child_request_id,
                &s.child_session_id,
                self.prompt.clone(),
            )
            .as_ref()
            == Some(self)
    }
    pub fn fingerprint(&self) -> Option<String> {
        let s = &self.submit;
        crate::compute_delegation_fingerprint(crate::DelegationFingerprintParams {
            parent_session_id: &s.parent_session_id,
            target_environment_id: &s.environment_id,
            target_instance_id: &s.instance_id,
            target_system_account: &s.expected_system_account,
            target_directory: &s.directory,
            target_canonical_directory: &s.directory,
            target_provider_id: &s.provider_id,
            target_model_id: &s.model_id,
            target_variant: &s.variant,
            task_text: &s.task_text,
            references: &[],
        })
        .ok()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewRequest {
    pub request_id: String,
    pub probe: ReviewProbe,
    pub job: Option<ReviewJob>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewReply {
    pub request: ReviewRequest,
    pub result: Option<ReviewResult>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewResult {
    ReadOnly,
    Ended,
    Interrupted,
    Completed(String),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ReviewFrame {
    ReviewRequest(Box<ReviewRequest>),
    LookupReview {
        request: Box<ReviewRequest>,
        generation: u64,
    },
    RecoverReview {
        request: Box<ReviewRequest>,
        generation: u64,
        lookup_id: String,
    },
    ReviewReply(Box<ReviewReply>),
}

#[test]
fn review_delegation_binds_the_exact_input_and_only_allows_a_new_child() {
    let probe = ReviewProbe {
        target: ReviewTarget {
            environment_id: "second".into(),
            instance_id: "codex-review".into(),
            system_account: "reviewer".into(),
        },
        generation: 3,
        repo: "demo/client".into(),
        repo_id: 42,
        branch: "feat/example".into(),
        version: crate::WorktreeVersion {
            head: "a".repeat(40),
            tree: "b".repeat(40),
            manifest: "c".repeat(64),
        },
    };
    let parent = "implementation_001";
    let create = |child: &str| {
        probe.delegate(
            parent,
            "delegation_0000001",
            "request_000000001",
            child,
            "AC01".into(),
        )
    };
    assert!(create(parent).is_none());
    let mut job = create("child_00000000001").unwrap();
    assert!(job.valid_for(&probe));
    job.submit.manual_interactions = true;
    assert!(!job.valid_for(&probe));
    job.submit.manual_interactions = false;
    job.prompt.push('2');
    assert!(!job.valid_for(&probe));
    job.prompt.pop();
    let mut other = probe.clone();
    other.version.head = "d".repeat(40);
    assert!(!job.valid_for(&other));
    job.submit.allow_create_session = false;
    assert!(!job.valid_for(&probe));
}

pub const REVIEW_DELIVERY: &str = "review_delivery_v1";

/// The original completed rollout is an immutable prefix as turns are appended.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadOrigin {
    pub bytes: usize,
    pub sha256: String,
}

impl ThreadOrigin {
    pub fn valid(&self) -> bool {
        (1..=8 * 1024 * 1024).contains(&self.bytes) && crate::is_valid_sha256_hex(&self.sha256)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewDelivery {
    pub origin: ThreadOrigin,
    pub task_id: String,
    pub attempt_id: String,
    pub revision: u64,
    pub authority: u64,
    pub generation: u64,
    pub review: String,
    pub round: u64,
    pub version: WorktreeVersion,
    pub submit: crate::ChatSubmit,
}

impl ReviewDelivery {
    pub fn continuation(
        p: &crate::WorktreePermit,
        operation: &str,
        text: &str,
    ) -> crate::ChatSubmit {
        crate::ChatSubmit {
            message_type: crate::CHAT_SUBMIT_TYPE.into(),
            request_id: operation.into(),
            session_id: p.session_id.clone(),
            environment_id: p.environment_id.clone(),
            instance_id: p.instance_id.clone(),
            directory: p.directory.clone(),
            expected_system_account: Some(p.system_account.clone()),
            allow_create_session: false,
            provider_id: "offline".into(),
            model_id: "gpt-5.4".into(),
            variant: "default".into(),
            text: text.into(),
            references: vec![],
            bot_memory: None,
            bot_prompt: None,
            delegation_generation: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryAction {
    Inspect,
    Send,
    Lookup,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryRequest {
    pub probe: crate::WorktreeProbe,
    pub action: DeliveryAction,
    pub delivery: ReviewDelivery,
}

impl DeliveryRequest {
    pub fn valid_generation(&self) -> bool {
        self.probe.generation != 0
            && self.delivery.generation != 0
            && (self.action == DeliveryAction::Lookup
                || self.probe.generation == self.delivery.generation)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliveryReply {
    pub request: DeliveryRequest,
    pub verified: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeliveryFrame {
    ReviewDelivery(Box<DeliveryRequest>),
    DeliveryReply(Box<DeliveryReply>),
}
