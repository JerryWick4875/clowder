//! A sealed delegation has no ordinary chat session or transferable controller.
// The side record reserves both the candidate and the fresh child before I/O.
use super::*;
use clowder_protocol::{ReviewRequest, ReviewTarget};
use serde_json::Value;

pub(super) fn authorize(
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

pub(super) fn find(
    db: &Connection,
    owner: i64,
    task: &DevelopmentTask,
    original: Option<&str>,
) -> Result<Option<Value>, StoreError> {
    let text=db.query_row(
        "SELECT CASE
            WHEN snapshot->>'$.resource.cancelled' IS 1 THEN json_set(snapshot->>'$.review','$.outcome','cancelled')
            WHEN phase='Terminated' THEN json_set(snapshot->>'$.review','$.outcome','skipped')
            WHEN phase='Unknown' AND snapshot->>'$.resource.ended' IS NOT NULL
                THEN json_set(snapshot->>'$.review','$.outcome','ended')
            ELSE snapshot->>'$.review' END
        FROM development_requests WHERE account_id=? AND task_id=?
        AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.review' IS NOT NULL
        AND ((?5 IS NULL AND phase!='Terminated' AND snapshot->>'$.target.binding.head'=?4) OR request_id=?5)",
        params![owner,task.task_id,task.attempt_id,task.target.binding.head,original],
        |r|r.get::<_,String>(0)
    ).optional()?;
    text.map(|s| serde_json::from_str(&s).map_err(|_| StoreError::InvalidSchema))
        .transpose()
}

fn published(
    tx: &Connection,
    owner: i64,
    task: &DevelopmentTask,
    publication: &str,
) -> Result<(String, String), StoreError> {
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
    let (saved, _) = proof::latest(tx, owner, &checked)?.ok_or(StoreError::RequestConflict)?;
    let record = proof::read_publication(tx, owner, task, Some(publication))?
        .ok_or(StoreError::RequestConflict)?;
    if record.task.phase != Phase::Confirmed
        || record.receipt.is_none()
        || record.publication["check_request"] != checked.request_id
        || record.publication["proof_request"] != saved
        || !task.check_ready()
        || !checked.check_ready()
        || checked.target != task.target
    {
        return Err(StoreError::RequestConflict);
    }
    Ok((checked.request_id, saved))
}

fn current_review(
    tx: &Connection,
    owner: i64,
    task: &DevelopmentTask,
    target: &ReviewTarget,
    command: &Value,
) -> Result<(), StoreError> {
    let review = find(tx, owner, task, None)?.ok_or(StoreError::RequestConflict)?;
    let publication = review["publication"]
        .as_str()
        .ok_or(StoreError::RequestConflict)?;
    let (check, saved) = published(tx, owner, task, publication)?;
    if review["operation"] != command["review"]
        || review["request"]["probe"]["target"] != serde_json::json!(target)
        || !review["answer"].is_string()
        || !review["ended"].is_number()
        || !review["round"].is_number()
        || review["round"] != command["round"]
        || review["check"] != check
        || command["check_request"] != check
        || review["proof"] != saved
        || command["proof_request"] != saved
        || command["publication"] != publication
    {
        return Err(StoreError::RequestConflict);
    }
    Ok(())
}

// All effects reserve the task before leaving the transaction. A Ready
// request carries the entire confirmed edit, never a caller's pass flag.
fn write_path(
    tx: &Connection,
    owner: i64,
    task: &DevelopmentTask,
    target: &ReviewTarget,
    command: &Value,
) -> Result<&'static str, StoreError> {
    let ready = command.get("ready").unwrap_or(command);
    let Some(verdict) = ready.get("verdict") else {
        current_review(tx, owner, task, target, command)?;
        return Ok("$.verdict");
    };
    current_review(tx, owner, task, target, verdict)?;
    if !tx.prepare(
            "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=? AND request_id=?
             AND NOT current AND phase='Confirmed' AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.revision'=?
             AND snapshot->>'$.verdict'=json(?)"
        )?.exists(params![owner,task.task_id,verdict["operation"].as_str(),task.attempt_id, task.revision as i64,encode(verdict)?])? {
        return Err(StoreError::RequestConflict);
    }
    if let Some(delivery) = command.get("message") {
        implementation(tx, task)?;
        if delivery["review"] != verdict["review"]
            || tx
                .prepare(
                    "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=?
                 AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.ready' IS NOT NULL",
                )?
                .exists(params![owner, task.task_id, task.attempt_id])?
        {
            return Err(StoreError::RequestConflict);
        }
        return Ok("$.delivery");
    }
    if verdict["passed"] != true
        || verdict["open"]
            .as_array()
            .is_none_or(|rows| !rows.is_empty())
    {
        return Err(StoreError::RequestConflict);
    }
    if command.get("ready").is_some() {
        if !tx.prepare(
            "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=? AND request_id=?
             AND NOT current AND phase='Confirmed' AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.revision'=?
             AND snapshot->>'$.ready'=json(?)"
        )?.exists(params![owner,task.task_id,ready["operation"].as_str(),task.attempt_id,task.revision as i64,encode(ready)?])? {
            return Err(StoreError::RequestConflict);
        }
        if let Some(merge) = command.get("merge") {
            if !tx.prepare(
                "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=? AND request_id=?
                 AND NOT current AND phase='Confirmed' AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.revision'=?
                 AND snapshot->>'$.squash.ready'=json(?) AND snapshot->>'$.merged_sha'=?"
            )?.exists(params![owner,task.task_id,merge.as_str(),task.attempt_id,task.revision as i64,
                encode(ready)?,command["sha"].as_str()])? {
                return Err(StoreError::RequestConflict);
            }
            return Ok("$.spec");
        }
        if command.get("rules").is_some() {
            // The release can only follow a confirmed comment and check in
            // this attempt. Recheck that final receipt in the write transaction.
            if !tx.prepare(
                "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=? AND request_id=?
                 AND NOT current AND phase='Confirmed' AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.revision'=?
                 AND snapshot->>'$.acceptance.action'='release' AND snapshot->>'$.acceptance.ready'=json(?)
                 AND snapshot->>'$.acceptance.plan'=json(?) AND snapshot->>'$.accepted_comment'=?"
            )?.exists(params![owner,task.task_id,command["previous"][2].as_str(),task.attempt_id,task.revision as i64,
                encode(ready)?,encode(&command["plan"])?,command["comment_id"].as_i64()])? {
                return Err(StoreError::RequestConflict);
            }
            return Ok("$.squash");
        }
        return Ok("$.acceptance");
    }
    Ok("$.ready")
}

fn implementation(db: &Connection, task: &DevelopmentTask) -> Result<(), StoreError> {
    if !db
        .prepare(
            "SELECT 1 FROM chat_sessions WHERE id=? AND provider_id='offline'
         AND model_id='gpt-5.4' AND variant='default' AND directory=canonical_directory",
        )?
        .exists([&task.target.binding.session_id])?
    {
        return Err(StoreError::RequestConflict);
    }
    Ok(())
}

impl DevelopmentTasks<'_> {
    pub(crate) fn delivery_record(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        target: &ReviewTarget,
        review: &str,
    ) -> Result<Option<(Value, bool)>, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction()?;
        authorize(&tx, owner, login, task, target)?;
        implementation(&tx, task)?;
        if !tx
            .prepare(
                "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=?
             AND snapshot->>'$.attempt_id'=? AND NOT current AND phase='Confirmed'
             AND snapshot->>'$.verdict.review'=?",
            )?
            .exists(params![owner, task.task_id, task.attempt_id, review])?
        {
            return Err(StoreError::RequestConflict);
        }
        tx.query_row(
            "SELECT snapshot->>'$.delivery', phase='Confirmed' FROM development_requests
             WHERE account_id=? AND task_id=? AND snapshot->>'$.attempt_id'=? AND NOT current
             AND snapshot->>'$.delivery.message.review'=?",
            params![owner, task.task_id, task.attempt_id, review],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
        )
        .optional()?
        .map(|(text, confirmed)| {
            Ok((
                serde_json::from_str(&text).map_err(|_| StoreError::InvalidSchema)?,
                confirmed,
            ))
        })
        .transpose()
    }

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

    pub(crate) fn review_snapshot(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        target: &ReviewTarget,
        operation: Option<&str>,
    ) -> Result<(Option<Value>, Value), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction()?;
        authorize(&tx, owner, login, task, target)?;
        let review = find(&tx, owner, task, operation)?;
        Ok((
            review,
            Self::resource_status(&tx, owner, task, clowder_protocol::REVIEW_CAPABILITY)?,
        ))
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
        let (check, saved) = published(&tx, owner, task, publication)?;
        let b = &task.target.binding;
        if !job.valid_for(probe)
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
        let round = tx.query_row(
            "SELECT count(*)+1 FROM development_requests WHERE account_id=? AND task_id=?
             AND snapshot->>'$.review' IS NOT NULL",
            params![owner, task.task_id],
            |r| r.get::<_, i64>(0),
        )?;
        let review = serde_json::json!({"operation":operation,"login":login,"started":crate::auth::now_unix_secs(),
            "request":request,"check":check,"proof":saved,"round":round,"publication":publication});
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
        resources::enqueue(
            &tx,
            owner,
            login,
            operation,
            clowder_protocol::REVIEW_CAPABILITY,
        )?;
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
            AND phase='Unknown' AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.revision'=?
            AND snapshot->>'$.review.login'=? AND snapshot->>'$.review.request'=json(?)",
            params![answer,crate::auth::now_unix_secs(),owner,task.task_id,operation,task.attempt_id,task.revision as i64,login,encode(serde_json::json!(request))?]
        )?;
        if updated != 1 {
            return Err(StoreError::RequestConflict);
        }
        resources::finish_review_slot(&tx, owner, operation)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn verdict(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Option<Value>, StoreError> {
        let text=self.connection().query_row(
            "SELECT snapshot->>'$.verdict' FROM development_requests WHERE account_id=? AND task_id=?
             AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.target.binding.head'=?
             AND snapshot->>'$.verdict' IS NOT NULL",
            params![owner,task.task_id,task.attempt_id,task.target.binding.head],|r|r.get::<_,String>(0)
        ).optional()?;
        text.map(|s| serde_json::from_str(&s).map_err(|_| StoreError::InvalidSchema))
            .transpose()
    }

    // Confirmed edits are immutable. A pending edit can only be reconciled
    // through the current candidate's own review, never as a historical pass.
    pub(crate) fn verdict_history(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Vec<Value>, StoreError> {
        let conn = self.connection();
        let mut stmt = conn.prepare(
            "SELECT snapshot->>'$.verdict' FROM development_requests WHERE account_id=? AND task_id=?
             AND snapshot->>'$.attempt_id'=? AND NOT current AND phase='Confirmed'
             AND snapshot->>'$.verdict' IS NOT NULL ORDER BY rowid",
        )?;
        stmt.query_map(params![owner, task.task_id, task.attempt_id], |row| {
            row.get::<_, String>(0)
        })?
        .map(|text| serde_json::from_str(&text?).map_err(|_| StoreError::InvalidSchema))
        .collect()
    }

    pub(crate) fn check_ready_verdict(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        target: &ReviewTarget,
        command: &Value,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction()?;
        authorize(&tx, owner, login, task, target)?;
        if write_path(&tx, owner, task, target, command)? != "$.ready"
            || proof::pending(&tx, owner, task)?
        {
            return Err(StoreError::RequestConflict);
        }
        Ok(())
    }

    pub(crate) fn ready(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Option<Value>, StoreError> {
        let text=self.connection().query_row(
            "SELECT snapshot->>'$.ready' FROM development_requests WHERE account_id=? AND task_id=?
             AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.ready' IS NOT NULL",
            params![owner,task.task_id,task.attempt_id],|r|r.get::<_,String>(0)
        ).optional()?;
        text.map(|s| serde_json::from_str(&s).map_err(|_| StoreError::InvalidSchema))
            .transpose()
    }

    pub(crate) fn acceptance(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Vec<Value>, StoreError> {
        self.issue_steps(owner, task, "$.acceptance")
    }

    pub(crate) fn spec_steps(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Vec<Value>, StoreError> {
        self.issue_steps(owner, task, "$.spec")
    }

    fn issue_steps(
        &self,
        owner: i64,
        task: &DevelopmentTask,
        path: &str,
    ) -> Result<Vec<Value>, StoreError> {
        let conn = self.connection();
        let mut stmt = conn.prepare(
            "SELECT snapshot->>?1, snapshot->>'$.accepted_comment' FROM development_requests
             WHERE account_id=?2 AND task_id=?3 AND snapshot->>'$.attempt_id'=?4 AND NOT current
             AND snapshot->>?1 IS NOT NULL ORDER BY rowid",
        )?;
        stmt.query_map(params![path, owner, task.task_id, task.attempt_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
        })?
        .map(|row| {
            let (text, id) = row?;
            let command: Value =
                serde_json::from_str(&text).map_err(|_| StoreError::InvalidSchema)?;
            Ok(serde_json::json!({"command":command,"comment_id":id}))
        })
        .collect()
    }

    pub(crate) fn squash(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Option<Value>, StoreError> {
        let entry = self
            .connection()
            .query_row(
                "SELECT snapshot->>'$.squash',snapshot->>'$.merged_sha' FROM development_requests
             WHERE account_id=? AND task_id=? AND snapshot->>'$.attempt_id'=? AND NOT current
             AND snapshot->>'$.squash' IS NOT NULL",
                params![owner, task.task_id, task.attempt_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .optional()?;
        entry
            .map(|(text, sha)| {
                let command: Value =
                    serde_json::from_str(&text).map_err(|_| StoreError::InvalidSchema)?;
                Ok(serde_json::json!({"command":command,"sha":sha}))
            })
            .transpose()
    }

    pub(crate) fn reserve_review_write(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        target: &ReviewTarget,
        command: &Value,
    ) -> Result<(), StoreError> {
        use sha2::{Digest, Sha256};
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        authorize(&tx, owner, login, task, target)?;
        let path = write_path(&tx, owner, task, target, command)?;
        if matches!(path, "$.acceptance" | "$.squash" | "$.spec") {
            let prior_path = if path == "$.spec" {
                path
            } else {
                "$.acceptance"
            };
            let previous = tx
                .prepare(
                    "SELECT request_id FROM development_requests WHERE account_id=? AND task_id=?
                 AND snapshot->>'$.attempt_id'=? AND snapshot->>? IS NOT NULL ORDER BY rowid",
                )?
                .query_map(
                    params![owner, task.task_id, task.attempt_id, prior_path],
                    |row| row.get::<_, String>(0),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            if command["previous"] != serde_json::json!(previous) {
                return Err(StoreError::RequestConflict);
            }
        }
        let mut record = task.clone();
        record.phase = Phase::Unknown;
        let request = command["operation"]
            .as_str()
            .ok_or(StoreError::RequestConflict)?;
        record.request_id = request.into();
        let body = encode(command)?;
        let hash = Sha256::digest(&body);
        if proof::pending(&tx,owner,task)? || tx.execute(
            "INSERT INTO development_requests(account_id,request_id,fingerprint,current,snapshot)
             SELECT ?,?,?,0,json_set(?,?,json(?),'$.login',?,'$.started',?)
             WHERE NOT EXISTS (SELECT 1 FROM development_requests WHERE account_id=? AND task_id=?
               AND snapshot->>? IS NOT NULL AND snapshot->>'$.attempt_id'=?
               AND (? IN ('$.ready','$.squash') OR snapshot->>'$.verdict.review'=? OR snapshot->>'$.delivery.message.review'=? OR snapshot->>'$.acceptance.action'=? OR snapshot->>'$.spec.action'=?))
             ON CONFLICT DO NOTHING",
            params![owner,request,&hash[..],encode(record)?,path,body,login,crate::auth::now_unix_secs(),
                owner,task.task_id,path,task.attempt_id,path,command["review"].as_str(),command["message"]["review"].as_str(),command["action"].as_str(),command["action"].as_str()]
        )? != 1 {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn confirm_review_write(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        target: &ReviewTarget,
        command: &Value,
    ) -> Result<(), StoreError> {
        self.confirm_review_effect(owner, login, task, target, command, None)
    }

    pub(crate) fn confirm_review_effect(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        target: &ReviewTarget,
        command: &Value,
        effect: Option<&Value>,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        authorize(&tx, owner, login, task, target)?;
        let path = write_path(&tx, owner, task, target, command)?;
        let sha = effect.and_then(Value::as_str);
        let comment_id = effect
            .and_then(Value::as_u64)
            .map(i64::try_from)
            .transpose()
            .map_err(|_| StoreError::InvalidSchema)?;
        if matches!(path, "$.acceptance" | "$.spec") != comment_id.is_some()
            || (path == "$.squash") != sha.is_some()
        {
            return Err(StoreError::RequestConflict);
        }
        let id = command["operation"]
            .as_str()
            .ok_or(StoreError::RequestConflict)?;
        let body = encode(command)?;
        if tx.prepare(
            "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=? AND request_id=?
             AND NOT current AND phase='Confirmed' AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.revision'=?
             AND snapshot->>?=json(?) AND snapshot->>'$.accepted_comment' IS ? AND snapshot->>'$.merged_sha' IS ?"
        )?.exists(params![owner,task.task_id,id,task.attempt_id,task.revision as i64,path,body,comment_id,sha])? {
            return Ok(());
        }
        if tx.execute(
            "UPDATE development_requests SET snapshot=json_set(snapshot,'$.phase','Confirmed',
               '$.ended',?, '$.accepted_comment',?, '$.merged_sha',?)
             WHERE account_id=? AND task_id=? AND request_id=? AND NOT current
             AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.revision'=? AND snapshot->>?=json(?)
             AND phase='Unknown'",
            params![
                crate::auth::now_unix_secs(),
                comment_id,
                sha,
                owner,
                task.task_id,
                id,
                task.attempt_id,
                task.revision as i64,
                path,
                body
            ],
        )? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }
}
