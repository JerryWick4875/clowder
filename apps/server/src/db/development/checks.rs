//! Checks occupy the existing current row while running. The completed row
//! remains an immutable history entry when a new request becomes current.
use super::*;
use clowder_protocol::{
    CANDIDATE_COMMIT, CANDIDATE_PUSH, CheckReport, CheckResult, CommitIntent, CommitReport,
    CommitResult, PROJECT_CHECK, PushIntent, PushPermit, PushReport, PushResult, WorktreeVersion,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(crate) type PushEntry = LocalEntry<PushIntent, PushReport>;

const HANDOFF: &str = "ticket_handoff";
const DRAFT_PR: &str = "draft_pr";

#[derive(Serialize)]
pub(crate) struct CheckEntry {
    pub cancelled: bool,
    pub request_id: String,
    pub head: String,
    pub tree: String,
    pub manifest: String,
    pub phase: Phase,
    pub report: Option<CheckReport>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Intent<'a> {
    Check,
    Commit(&'a CommitIntent),
    Push(&'a PushIntent),
    Draft(&'a Value),
    Handoff(&'a Value),
}

impl DevelopmentTask {
    pub(crate) fn check_ready(&self) -> bool {
        if self.creation.is_some() || self.authorization.is_some() {
            return false;
        }
        match self.step {
            Step::Implement => self.phase == Phase::Waiting && self.claim.is_none(),
            Step::Claim(ClaimEffect::Comment) => {
                self.phase == Phase::Confirmed
                    && self.claim.is_some()
                    && self
                        .claim_receipt
                        .as_ref()
                        .is_some_and(|r| r.comment_id.is_some() && r.ended.is_some())
            }
            _ => false,
        }
    }
}

impl DevelopmentTasks<'_> {
    // A project check borrows the original step while it holds the reservation.
    // Keep the stored step for claim readback and show the active operation.
    pub(crate) fn overview_step(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Step, StoreError> {
        if matches!(task.phase, Phase::Sent | Phase::Unknown) {
            let recipe: Option<String> = self.connection().query_row(
                "SELECT snapshot->>'$.check.recipe' FROM development_requests
                 WHERE account_id=? AND task_id=? AND request_id=? AND current",
                params![owner, task.task_id, task.request_id],
                |row| row.get(0),
            )?;
            match recipe.as_deref() {
                Some(PROJECT_CHECK) => return Ok(Step::Check),
                Some(CANDIDATE_COMMIT) => return Ok(Step::Commit),
                Some(CANDIDATE_PUSH) => return Ok(Step::Push),
                Some(DRAFT_PR) => return Ok(Step::Deliver),
                _ => {}
            }
        }
        Ok(task.step)
    }

    // Cross-worktree readbacks await the claim service. Detect transitions
    // without holding a transaction across I/O. Request identities are
    // immutable and resource starts can change without a task revision.
    pub(crate) fn oversight_state(&self, owner: i64, repo: i64) -> Result<Vec<String>, StoreError> {
        Ok(self.connection().prepare(
            "SELECT json_array(request_id,current,phase,snapshot->>'$.revision',
                snapshot->>'$.resource.started',snapshot->>'$.resource.ended',snapshot->>'$.resource.uncertain')
             FROM development_requests WHERE account_id=? AND snapshot->>'$.target.ticket.repository_id'=?
             ORDER BY rowid",
        )?.query_map(params![owner, repo], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    // Side effects can coexist with the main request. A review has a
    // dedicated resource receipt and is resolved by review_snapshot.
    pub(crate) fn pending_effects(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Vec<Value>, StoreError> {
        Ok(self.connection().prepare(
            "SELECT request_id, (SELECT key FROM json_each(snapshot)
                WHERE key IN ('publication','report','release','verdict','delivery',
                              'ready','acceptance','squash','spec') AND type!='null')
             FROM development_requests WHERE account_id=? AND task_id=?
             AND snapshot->>'$.attempt_id'=? AND NOT current AND phase='Unknown'
             AND snapshot->>'$.review' IS NULL ORDER BY rowid",
        )?.query_map(params![owner, task.task_id, task.attempt_id], |row| {
            Ok(serde_json::json!({"request":row.get::<_,String>(0)?,"step":row.get::<_,String>(1)?}))
        })?.collect::<Result<_, _>>()?)
    }

    pub(crate) fn bound_request(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<String, StoreError> {
        Ok(self.connection().query_row(
            "SELECT request_id FROM development_requests WHERE account_id=? AND task_id=?
              AND snapshot->>'$.attempt_id'=? ORDER BY snapshot->>'$.revision' LIMIT 1",
            params![owner, task.task_id, task.attempt_id],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn checks(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Vec<CheckEntry>, StoreError> {
        Self::read_checks(&self.connection(), owner, task)
    }

    pub(crate) fn check_snapshot(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<(Vec<CheckEntry>, Value), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction()?;
        Ok((
            Self::read_checks(&tx, owner, task)?,
            Self::resource_status(&tx, owner, task, PROJECT_CHECK)?,
        ))
    }

    fn read_checks(
        db: &Connection,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Vec<CheckEntry>, StoreError> {
        let mut stmt = db.prepare(
            "SELECT snapshot, snapshot->>'$.check.report', snapshot->>'$.resource.cancelled' IS 1 FROM development_requests
             WHERE account_id=? AND task_id=? AND snapshot->>'$.attempt_id'=?
               AND snapshot->>'$.check.recipe'=? ORDER BY snapshot->>'$.revision'",
        )?;
        let rows = stmt.query_map(
            params![owner, task.task_id, task.attempt_id, PROJECT_CHECK],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, bool>(2)?,
                ))
            },
        )?;
        rows.map(|row| {
            let (snapshot, report, cancelled) = row?;
            let t = decode(&snapshot)?;
            let b = t.target.binding;
            Ok(CheckEntry {
                cancelled,
                request_id: t.request_id,
                head: b.head,
                tree: b.tree,
                manifest: b.manifest,
                phase: t.phase,
                report: report
                    .map(|text| serde_json::from_str(&text).map_err(|_| StoreError::InvalidSchema))
                    .transpose()?,
            })
        })
        .collect()
    }

    pub(crate) fn commits(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Vec<LocalEntry<CommitIntent, CommitReport>>, StoreError> {
        Self::history(&self.connection(), owner, task, CANDIDATE_COMMIT)
    }

    pub(crate) fn pushes(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Vec<PushEntry>, StoreError> {
        Self::history(&self.connection(), owner, task, CANDIDATE_PUSH)
    }

    pub(crate) fn push_snapshot(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<(Vec<PushEntry>, Value), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction()?;
        Ok((
            Self::history(&tx, owner, task, CANDIDATE_PUSH)?,
            Self::resource_status(&tx, owner, task, CANDIDATE_PUSH)?,
        ))
    }

    fn history<I: serde::de::DeserializeOwned, R: serde::de::DeserializeOwned>(
        db: &Connection,
        owner: i64,
        task: &DevelopmentTask,
        recipe: &str,
    ) -> Result<Vec<LocalEntry<I, R>>, StoreError> {
        let mut stmt = db.prepare(
            "SELECT request_id,phase,snapshot->>'$.check.intent',CAST(snapshot->>'$.check.report' AS TEXT),
             snapshot->>'$.resource.cancelled' IS 1
            FROM development_requests WHERE account_id=? AND task_id=? AND snapshot->>'$.attempt_id'=?
            AND snapshot->>'$.check.recipe'=? ORDER BY snapshot->>'$.revision'")?;
        let rows = stmt.query_map(
            params![owner, task.task_id, task.attempt_id, recipe],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            },
        )?;
        rows.map(|row| {
            let (request_id, phase, intent, report, cancelled) = row?;
            Ok(LocalEntry {
                cancelled,
                request_id,
                phase,
                intent: serde_json::from_str(&intent).map_err(|_| StoreError::InvalidSchema)?,
                report: report
                    .map(|r| serde_json::from_str(&r).map_err(|_| StoreError::InvalidSchema))
                    .transpose()?,
            })
        })
        .collect()
    }

    // A check may have moved the recorded HEAD to a manually created commit.
    // Require our own latest commit receipt, and derive the lease only from
    // this attempt's last verified push, never from a newly observed remote.
    pub(crate) fn push_intent(
        &self,
        owner: i64,
        old: &DevelopmentTask,
        request: &str,
        permit: &PushPermit,
    ) -> Result<PushIntent, StoreError> {
        let b = &old.target.binding;
        let committed = self
            .commits(owner, old)?
            .into_iter()
            .rev()
            .find(|c| {
                c.report
                    .as_ref()
                    .is_some_and(|r| r.result == CommitResult::Committed)
            })
            .ok_or(StoreError::RequestConflict)?;
        let report = committed.report.ok_or(StoreError::RequestConflict)?;
        if !old.check_ready()
            || !permit.valid_for(&b.branch)
            || permit.number != old.target.ticket.number
            || report.head.as_ref() != Some(&b.head)
            || report.parent.as_ref() != Some(&b.base)
            || report.tree.as_ref() != Some(&b.tree)
            || committed.intent.plan.manifest != b.manifest
            || committed.intent.authority != b.authority_revision
        {
            return Err(StoreError::RequestConflict);
        }
        let expected = self
            .pushes(owner, old)?
            .into_iter()
            .rev()
            .find(|e| {
                e.report
                    .as_ref()
                    .is_some_and(|r| r.result == PushResult::Pushed)
            })
            .map(|e| e.intent.version.head);
        let intent = PushIntent {
            operation_id: request.into(),
            task_id: old.task_id.clone(),
            attempt_id: old.attempt_id.clone(),
            generation: b.generation,
            revision: old.revision + 1,
            authority: b.authority_revision,
            permit: permit.clone(),
            base: b.base.clone(),
            expected,
            version: WorktreeVersion {
                head: b.head.clone(),
                tree: b.tree.clone(),
                manifest: b.manifest.clone(),
            },
        };
        intent
            .valid()
            .then_some(intent)
            .ok_or(StoreError::RequestConflict)
    }

    pub(crate) fn begin_push(
        &self,
        owner: i64,
        login: i64,
        old: &DevelopmentTask,
        intent: &PushIntent,
    ) -> Result<DevelopmentTask, StoreError> {
        if self.push_intent(owner, old, &intent.operation_id, &intent.permit)? != *intent {
            return Err(StoreError::RequestConflict);
        }
        self.begin_local(
            owner,
            login,
            &intent.operation_id,
            old,
            None,
            Intent::Push(intent),
        )
    }

    pub(crate) fn finish_push(
        &self,
        owner: i64,
        sent: &DevelopmentTask,
        report: Option<&PushReport>,
    ) -> Result<(), StoreError> {
        if report.is_some_and(|r| !r.valid_for(&sent.target.binding.head)) {
            return Err(StoreError::RequestConflict);
        }
        let known = report.is_some_and(|r| r.result != PushResult::Unknown);
        self.finish_local(
            owner,
            sent,
            CANDIDATE_PUSH,
            known,
            encode(report)?,
            &sent.target.binding,
        )
    }

    pub(crate) fn begin_commit(
        &self,
        owner: i64,
        login: i64,
        request: &str,
        old: &DevelopmentTask,
        intent: &CommitIntent,
    ) -> Result<DevelopmentTask, StoreError> {
        if intent.task_id != old.task_id
            || intent.attempt_id != old.attempt_id
            || intent.head != old.target.binding.head
            || intent.revision != old.revision + 1
            || intent.authority != old.target.binding.authority_revision
        {
            return Err(StoreError::RequestConflict);
        }
        self.begin_local(owner, login, request, old, None, Intent::Commit(intent))
    }

    pub(crate) fn draft(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Option<LocalEntry<Value, Value>>, StoreError> {
        Ok(Self::history(&self.connection(), owner, task, DRAFT_PR)?.pop())
    }

    pub(crate) fn begin_draft(
        &self,
        owner: i64,
        login: i64,
        old: &DevelopmentTask,
        request: &str,
        command: &Value,
    ) -> Result<DevelopmentTask, StoreError> {
        if old.claim.is_none() || command["operation"] != request {
            return Err(StoreError::RequestConflict);
        }
        self.begin_local(owner, login, request, old, None, Intent::Draft(command))
    }

    pub(crate) fn can_preview_handoff(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<bool, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction()?;
        Ok(current(&tx, owner, &task.task_id)?.as_ref() == Some(task)
            && !reports::pending(&tx, owner, task)?)
    }

    pub(crate) fn handoff(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Option<LocalEntry<Value, u64>>, StoreError> {
        Ok(Self::history(&self.connection(), owner, task, HANDOFF)?.pop())
    }

    pub(crate) fn begin_handoff(
        &self,
        owner: i64,
        login: i64,
        old: &DevelopmentTask,
        command: &Value,
    ) -> Result<DevelopmentTask, StoreError> {
        let request = command["operation"]
            .as_str()
            .ok_or(StoreError::RequestConflict)?;
        if old.claim.is_none() {
            return Err(StoreError::RequestConflict);
        }
        self.begin_local(owner, login, request, old, None, Intent::Handoff(command))
    }

    pub(crate) fn confirm_handoff(
        &self,
        owner: i64,
        login: i64,
        prior: &DevelopmentTask,
        comment: u64,
    ) -> Result<(), StoreError> {
        self.confirm_effect(owner, login, prior, HANDOFF, &Value::from(comment))
    }

    pub(crate) fn confirm_draft(
        &self,
        owner: i64,
        login: i64,
        prior: &DevelopmentTask,
        created: &Value,
    ) -> Result<(), StoreError> {
        self.confirm_effect(owner, login, prior, DRAFT_PR, created)
    }

    fn confirm_effect(
        &self,
        owner: i64,
        login: i64,
        prior: &DevelopmentTask,
        recipe: &str,
        created: &Value,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        reports::authorize(&tx, owner, login, prior)?;
        if prior.phase != Phase::Unknown
            || current(&tx, owner, &prior.task_id)?.as_ref() != Some(prior)
            || tx.execute(
                "UPDATE development_requests SET snapshot=json_set(snapshot,'$.phase','Confirmed',
                '$.revision',(snapshot->>'$.revision')+1,'$.check.report',json(?),'$.check.ended',?)
                WHERE account_id=? AND request_id=? AND current AND snapshot->>'$.check.recipe'=?",
                params![
                    encode(created)?,
                    crate::auth::now_unix_secs(),
                    owner,
                    prior.request_id,
                    recipe
                ],
            )? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn begin_check(
        &self,
        owner: i64,
        login: i64,
        request: &str,
        old: &DevelopmentTask,
        version: &WorktreeVersion,
    ) -> Result<DevelopmentTask, StoreError> {
        self.begin_local(owner, login, request, old, Some(version), Intent::Check)
    }

    fn begin_local(
        &self,
        owner: i64,
        login: i64,
        request: &str,
        old: &DevelopmentTask,
        version: Option<&WorktreeVersion>,
        intent: Intent<'_>,
    ) -> Result<DevelopmentTask, StoreError> {
        let recipe = match intent {
            Intent::Check => PROJECT_CHECK,
            Intent::Commit(_) => CANDIDATE_COMMIT,
            Intent::Push(_) => CANDIDATE_PUSH,
            Intent::Draft(_) => DRAFT_PR,
            Intent::Handoff(_) => HANDOFF,
        };
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !old.check_ready()
            || proof::pending(&tx, owner, old)?
            // Reports do not change the current row. Deliver would disable their readback.
            || (recipe == HANDOFF && reports::pending(&tx, owner, old)?)
            || current(&tx, owner, &old.task_id)?.as_ref() != Some(old)
            || (matches!(recipe, DRAFT_PR | HANDOFF)
                && tx
                    .prepare(
                        "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=?
                    AND snapshot->>'$.check.recipe'=?",
                    )?
                    .exists(params![owner, old.task_id, DRAFT_PR])?)
        {
            return Err(StoreError::RequestConflict);
        }
        reports::authorize(&tx, owner, login, old)?;
        let mut task = old.clone();
        // Never resume a handed-off claim, even after the write is verified.
        if recipe == HANDOFF {
            task.step = Step::Deliver;
        }
        // Only readback of the original effect can settle a lost response.
        task.phase = if matches!(recipe, DRAFT_PR | HANDOFF) {
            Phase::Unknown
        } else {
            Phase::Sent
        };
        task.revision += 1;
        task.request_id = request.into();
        if let Some(version) = version {
            let binding = &mut task.target.binding;
            binding.head = version.head.clone();
            binding.tree = version.tree.clone();
            binding.manifest = version.manifest.clone();
        }
        let digest = Sha256::digest(encode((recipe, login, old, version, &intent))?);
        tx.execute(
            "UPDATE development_requests SET current=0 WHERE account_id=? AND task_id=? AND current",
            params![owner, old.task_id],
        )?;
        if tx.execute(
            "INSERT INTO development_requests(account_id,request_id,fingerprint,current,snapshot)
             VALUES(?,?,?,1,json_set(?, '$.check', json_object('recipe', ?, 'prior', json(?), 'login', ?, 'intent',json(?))))
             ON CONFLICT DO NOTHING",
            params![owner, request, &digest[..], encode(&task)?, recipe, encode(old.phase)?, login,encode(intent)?],
        )? != 1 {
            return Err(StoreError::RequestConflict);
        }
        if matches!(recipe, PROJECT_CHECK | CANDIDATE_PUSH) {
            resources::enqueue(&tx, owner, login, request, recipe)?;
        }
        if matches!(recipe, DRAFT_PR | HANDOFF) {
            tx.execute(
                "UPDATE development_requests SET snapshot=json_set(snapshot,'$.check.started',?)
                WHERE account_id=? AND request_id=? AND current",
                params![crate::auth::now_unix_secs(), owner, request],
            )?;
        }
        tx.commit()?;
        Ok(task)
    }

    pub(crate) fn finish_check(
        &self,
        owner: i64,
        sent: &DevelopmentTask,
        report: Option<&CheckReport>,
    ) -> Result<(), StoreError> {
        if report.is_some_and(|report| !report.valid()) {
            return Err(StoreError::RequestConflict);
        }
        let known = report.is_some_and(|r| {
            !matches!(r.result, CheckResult::Unknown)
                && (r.exit_code.is_some() || r.result == CheckResult::NotRun)
        });
        self.finish_local(
            owner,
            sent,
            PROJECT_CHECK,
            known,
            encode(report)?,
            &sent.target.binding,
        )
    }

    pub(crate) fn finish_commit(
        &self,
        owner: i64,
        sent: &DevelopmentTask,
        report: Option<&CommitReport>,
    ) -> Result<(), StoreError> {
        let mut binding = sent.target.binding.clone();
        let known = report.is_some_and(|r| r.result != CommitResult::Unknown);
        if let Some(r) = report
            && r.result == CommitResult::Committed
        {
            let entry = self
                .commits(owner, sent)?
                .pop()
                .ok_or(StoreError::RequestConflict)?;
            if entry.request_id != sent.request_id
                || r.parent.as_ref() != Some(&binding.base)
                || r.tree.as_ref() != Some(&entry.intent.plan.tree)
                || r.exit_code != Some(0)
            {
                return Err(StoreError::RequestConflict);
            }
            binding.head = r.head.clone().ok_or(StoreError::RequestConflict)?;
            binding.tree = entry.intent.plan.tree;
            binding.manifest = entry.intent.plan.manifest;
        }
        self.finish_local(
            owner,
            sent,
            CANDIDATE_COMMIT,
            known,
            encode(report)?,
            &binding,
        )
    }

    fn finish_local(
        &self,
        owner: i64,
        sent: &DevelopmentTask,
        recipe: &str,
        known: bool,
        report: String,
        binding: &Binding,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if sent.phase != Phase::Sent || current(&tx, owner, &sent.task_id)?.as_ref() != Some(sent) {
            return Err(StoreError::RequestConflict);
        }
        if matches!(recipe, PROJECT_CHECK | CANDIDATE_PUSH) {
            resources::finish(&tx, owner, &sent.request_id, known)?;
        }
        if known {
            verify_target(&tx, owner, &sent.target)?;
        }
        if tx.execute(
            "UPDATE development_requests SET snapshot=json_set(snapshot,
                '$.phase', CASE WHEN ? THEN snapshot->>'$.check.prior' ELSE 'Unknown' END,
                '$.revision',?,'$.check.report',json(?),'$.target.binding',json(?))
            WHERE account_id=? AND request_id=? AND current AND snapshot->>'$.check.recipe'=?",
            params![
                known,
                i64::try_from(sent.revision + 1).map_err(|_| StoreError::RequestConflict)?,
                report,
                encode(binding)?,
                owner,
                sent.request_id,
                recipe
            ],
        )? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }
}

#[derive(Serialize)]
pub(crate) struct LocalEntry<I, R> {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
    pub request_id: String,
    pub phase: String,
    pub intent: I,
    pub report: Option<R>,
}
