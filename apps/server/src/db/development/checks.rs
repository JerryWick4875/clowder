//! Checks occupy the existing current row while running. The completed row
//! remains an immutable history entry when a new request becomes current.
use super::*;
use clowder_protocol::{
    CANDIDATE_COMMIT, CheckReport, CheckResult, CommitIntent, CommitReport, CommitResult,
    PROJECT_CHECK, WorktreeVersion,
};
use sha2::{Digest, Sha256};

#[derive(Serialize)]
pub(crate) struct CheckEntry {
    pub request_id: String,
    pub head: String,
    pub tree: String,
    pub manifest: String,
    pub phase: Phase,
    pub report: Option<CheckReport>,
}

impl DevelopmentTask {
    pub(crate) fn check_ready(&self) -> bool {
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
                _ => {}
            }
        }
        Ok(task.step)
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
        let db = self.connection();
        let mut stmt = db.prepare(
            "SELECT snapshot, snapshot->>'$.check.report' FROM development_requests
             WHERE account_id=? AND task_id=? AND snapshot->>'$.attempt_id'=?
               AND snapshot->>'$.check.recipe'=? ORDER BY snapshot->>'$.revision'",
        )?;
        let rows = stmt.query_map(
            params![owner, task.task_id, task.attempt_id, PROJECT_CHECK],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        )?;
        rows.map(|row| {
            let (snapshot, report) = row?;
            let t = decode(&snapshot)?;
            let b = t.target.binding;
            Ok(CheckEntry {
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
    ) -> Result<Vec<CommitEntry>, StoreError> {
        let db = self.connection();
        let mut stmt = db.prepare(
            "SELECT request_id,phase,snapshot->>'$.check.intent',snapshot->>'$.check.report'
            FROM development_requests WHERE account_id=? AND task_id=? AND snapshot->>'$.attempt_id'=?
            AND snapshot->>'$.check.recipe'=? ORDER BY snapshot->>'$.revision'")?;
        let rows = stmt.query_map(
            params![owner, task.task_id, task.attempt_id, CANDIDATE_COMMIT],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            },
        )?;
        rows.map(|row| {
            let (request_id, phase, intent, report) = row?;
            Ok(CommitEntry {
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
        self.begin_local(owner, login, request, old, None, Some(intent))
    }

    pub(crate) fn begin_check(
        &self,
        owner: i64,
        login: i64,
        request: &str,
        old: &DevelopmentTask,
        version: &WorktreeVersion,
    ) -> Result<DevelopmentTask, StoreError> {
        self.begin_local(owner, login, request, old, Some(version), None)
    }

    fn begin_local(
        &self,
        owner: i64,
        login: i64,
        request: &str,
        old: &DevelopmentTask,
        version: Option<&WorktreeVersion>,
        intent: Option<&CommitIntent>,
    ) -> Result<DevelopmentTask, StoreError> {
        let recipe = if intent.is_some() {
            CANDIDATE_COMMIT
        } else {
            PROJECT_CHECK
        };
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !old.check_ready()
            || current(&tx, owner, &old.task_id)?.as_ref() != Some(old)
            || !tx
                .prepare(
                    "SELECT 1 FROM login_sessions WHERE id=? AND account_id=? AND expires_at>?",
                )?
                .exists(params![login, owner, crate::auth::now_unix_secs()])?
        {
            return Err(StoreError::RequestConflict);
        }
        verify_target(&tx, owner, &old.target)?;
        let mut task = old.clone();
        task.phase = Phase::Sent;
        task.revision += 1;
        task.request_id = request.into();
        if let Some(version) = version {
            let binding = &mut task.target.binding;
            binding.head = version.head.clone();
            binding.tree = version.tree.clone();
            binding.manifest = version.manifest.clone();
        }
        let digest = Sha256::digest(encode((recipe, login, old, version, intent))?);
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
pub(crate) struct CommitEntry {
    pub request_id: String,
    pub phase: String,
    pub intent: CommitIntent,
    pub report: Option<CommitReport>,
}
