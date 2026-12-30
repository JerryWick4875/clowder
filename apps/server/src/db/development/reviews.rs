//! A sealed delegation has no ordinary chat session or transferable controller.
// The side record reserves both the candidate and the fresh child before I/O.
use super::*;
use clowder_protocol::{ReviewRequest, ReviewTarget};
use serde_json::Value;

fn authorize(
    db: &Connection,
    owner: i64,
    login: i64,
    task: &DevelopmentTask,
    target: &ReviewTarget,
) -> Result<(), StoreError> {
    reports::authorize(db, owner, login, task)?;
    crate::delegation_db::check_owner_has_capability_tx(
        db,
        owner,
        crate::token::Capability::Delegation,
    )
    .map_err(|_| StoreError::RequestConflict)?;
    let paired = db.prepare(
        "SELECT 1 FROM environment_identities e JOIN pairing_invitations p USING(environment_id)
        WHERE e.environment_id=? AND e.system_account=? AND e.status='active' AND p.status='consumed'
        AND p.created_by_account_id=?",
    )?.exists(params![target.environment_id, target.system_account, owner])?;
    if !paired
        || target.environment_id == task.target.binding.environment_id
        || !target.valid()
        || current(db, owner, &task.task_id)?.as_ref() != Some(task)
    {
        return Err(StoreError::RequestConflict);
    }
    Ok(())
}

fn find(
    db: &Connection,
    owner: i64,
    task: &DevelopmentTask,
    original: Option<&str>,
) -> Result<Option<Value>, StoreError> {
    let text=db.query_row(
        "SELECT snapshot->>'$.review' FROM development_requests WHERE account_id=? AND task_id=?
        AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.review' IS NOT NULL
        AND ((?5 IS NULL AND snapshot->>'$.target.binding.head'=?4) OR request_id=?5)",
        params![owner,task.task_id,task.attempt_id,task.target.binding.head,original],
        |r|r.get::<_,String>(0)
    ).optional()?;
    text.map(|s| serde_json::from_str(&s).map_err(|_| StoreError::InvalidSchema))
        .transpose()
}

impl DevelopmentTasks<'_> {
    pub(crate) fn review(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        target: &ReviewTarget,
        original: Option<&str>,
    ) -> Result<Option<Value>, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction()?;
        authorize(&tx, owner, login, task, target)?;
        find(&tx, owner, task, original)
    }

    pub(crate) fn begin_review(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        operation: &str,
        publication: &str,
        request: &ReviewRequest,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let probe = &request.probe;
        authorize(&tx, owner, login, task, &probe.target)?;
        let job = request.job.as_ref().ok_or(StoreError::RequestConflict)?;
        let fingerprint = job.fingerprint().ok_or(StoreError::RequestConflict)?;
        // The current row may be a later push or draft. Resolve the latest
        // check of this attempt independently inside the reservation transaction.
        let checked = tx
            .query_row(
                "SELECT snapshot FROM development_requests WHERE account_id=? AND task_id=?
             AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.check.recipe'=?
             ORDER BY snapshot->>'$.revision' DESC LIMIT 1",
                params![
                    owner,
                    task.task_id,
                    task.attempt_id,
                    clowder_protocol::PROJECT_CHECK
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .ok_or(StoreError::RequestConflict)?;
        let checked = decode(&checked)?;
        let (saved, _) = proof::latest(&tx, owner, &checked)?.ok_or(StoreError::RequestConflict)?;
        let published=tx.prepare(
            "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=? AND request_id=?
            AND phase='Confirmed' AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.receipt' IS NOT NULL
            AND snapshot->>'$.publication.check_request'=? AND snapshot->>'$.publication.proof_request'=?",
        )?.exists(params![owner,task.task_id,publication,task.attempt_id,checked.request_id,saved])?;
        let b = &task.target.binding;
        if !published
            || !task.check_ready()
            || !checked.check_ready()
            || checked.target != task.target
            || !job.valid_for(probe)
            || task.claim.as_ref().is_none_or(|c| c.repo != probe.repo)
            || probe.version.head != b.head
            || probe.version.tree != b.tree
            || probe.version.manifest != b.manifest
            || probe.repo_id != task.target.ticket.repository_id
            || probe.branch != b.branch
            || job.submit.parent_session_id != b.session_id
            || proof::pending(&tx, owner, task)?
            || find(&tx, owner, task, None)?.is_some()
            || tx
                .prepare("SELECT 1 FROM chat_sessions WHERE id=?")?
                .exists([&job.submit.child_session_id])?
        {
            return Err(StoreError::RequestConflict);
        }
        let mut record = task.clone();
        record.phase = Phase::Unknown;
        record.request_id = operation.into();
        let review = serde_json::json!({"operation":operation,"login":login,"started":crate::auth::now_unix_secs(),
            "request":request,"check":checked.request_id,"publication":publication});
        if tx.execute(
            "INSERT INTO development_requests(account_id,request_id,fingerprint,current,snapshot)
            VALUES (?,?,?,0,json_set(?,'$.review',json(?))) ON CONFLICT DO NOTHING",
            params![
                owner,
                operation,
                fingerprint.as_bytes(),
                encode(record)?,
                encode(review)?
            ],
        )? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn finish_review(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        operation: &str,
        request: &ReviewRequest,
        answer: &str,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        authorize(&tx, owner, login, task, &request.probe.target)?;
        if answer.trim().is_empty()
            || answer.len() > clowder_protocol::MAX_DELEGATION_RESULT_SUMMARY_BYTES
        {
            return Err(StoreError::RequestConflict);
        }
        let updated=tx.execute(
            "UPDATE development_requests SET snapshot=json_set(snapshot,'$.phase','Confirmed',
            '$.review.answer',?,'$.review.ended',?) WHERE account_id=? AND task_id=? AND request_id=? AND NOT current
            AND phase='Unknown' AND snapshot->>'$.review.login'=? AND snapshot->>'$.review.request'=json(?)",
            params![answer,crate::auth::now_unix_secs(),owner,task.task_id,operation,login,encode(serde_json::json!(request))?]
        )?;
        if updated != 1 {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }
}
