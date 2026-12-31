//! Proof revisions are independent records. A new check starts with no draft.
use super::*;
use clowder_protocol::PROJECT_CHECK;
use serde_json::Value;
use sha2::{Digest, Sha256};

pub(super) fn latest(
    db: &Connection,
    owner: i64,
    check: &DevelopmentTask,
) -> Result<Option<(String, Value)>, StoreError> {
    db.query_row(
        "SELECT request_id, snapshot->>'$.proof' FROM development_requests
         WHERE account_id=? AND task_id=? AND snapshot->>'$.attempt_id'=?
         AND snapshot->>'$.check_request'=? ORDER BY rowid DESC LIMIT 1",
        params![owner, check.task_id, check.attempt_id, check.request_id],
        |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
    )
    .optional()?
    .map(|(id, text)| {
        Ok((
            id,
            serde_json::from_str(&text).map_err(|_| StoreError::InvalidSchema)?,
        ))
    })
    .transpose()
}

impl DevelopmentTasks<'_> {
    pub(crate) fn proof(
        &self,
        owner: i64,
        check: &DevelopmentTask,
    ) -> Result<Option<(String, Value)>, StoreError> {
        latest(&self.connection(), owner, check)
    }

    pub(crate) fn save_proof(
        &self,
        owner: i64,
        login: i64,
        check: &DevelopmentTask,
        request: &str,
        previous: Option<&str>,
        proof: &Value,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !check.check_ready()
            || pending(&tx, owner, check)?
            || current(&tx, owner, &check.task_id)?.as_ref() != Some(check)
            || !tx.prepare(
                "SELECT 1 FROM development_requests d JOIN login_sessions s USING(account_id)
                 WHERE d.account_id=? AND d.request_id=? AND d.current
                 AND d.snapshot->>'$.check.recipe'=? AND d.snapshot->>'$.check.report.result'='finished'
                 AND s.id=? AND s.expires_at>?",
            )?.exists(params![owner, check.request_id, PROJECT_CHECK, login, crate::auth::now_unix_secs()])?
            || latest(&tx, owner, check)?.as_ref().map(|(id, _)| id.as_str()) != previous
        {
            return Err(StoreError::RequestConflict);
        }
        verify_target(&tx, owner, &check.target)?;
        let digest = Sha256::digest(encode((check, login, previous, proof))?);
        let mut record = check.clone();
        record.request_id = request.into();
        if tx.execute(
            "INSERT INTO development_requests(account_id,request_id,fingerprint,current,snapshot)
             VALUES(?,?,?,0,json_set(?,'$.check_request',?,'$.previous',?,'$.proof',json(?),'$.login',?,'$.saved',?))
             ON CONFLICT DO NOTHING",
            params![owner, request, &digest[..], encode(record)?, check.request_id, previous,
                encode(proof)?, login, crate::auth::now_unix_secs()],
        )? != 1 {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Publication {
    #[serde(flatten)]
    pub(super) task: DevelopmentTask,
    pub publication: Value,
    pub receipt: Option<Value>,
    login: i64,
    started: i64,
    ended: Option<i64>,
}

// A verified comment URL includes the repository, pull number and comment ID.
// Older databases may already contain duplicates. Only the first publication
// can use that receipt, subject to the usual live comment verification.
fn verify_comment_owner(
    db: &Connection,
    owner: i64,
    request: &str,
    receipt: &Value,
) -> Result<(), StoreError> {
    let url = receipt["url"].as_str().ok_or(StoreError::RequestConflict)?;
    let first = db
        .query_row(
            "SELECT request_id FROM development_requests WHERE account_id=?
         AND NOT current AND phase='Confirmed' AND snapshot->>'$.publication' IS NOT NULL
         AND snapshot->>'$.receipt.url'=? ORDER BY rowid LIMIT 1",
            params![owner, url],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    if first.is_some_and(|operation| operation != request) {
        return Err(StoreError::RequestConflict);
    }
    Ok(())
}

pub(super) fn pending(
    db: &Connection,
    owner: i64,
    task: &DevelopmentTask,
) -> Result<bool, StoreError> {
    Ok(db
        .prepare(
            "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=?
        AND (snapshot->>'$.publication' IS NOT NULL OR snapshot->>'$.review' IS NOT NULL
             OR snapshot->>'$.delivery' IS NOT NULL OR snapshot->>'$.verdict' IS NOT NULL OR snapshot->>'$.ready' IS NOT NULL
             OR snapshot->>'$.acceptance' IS NOT NULL OR snapshot->>'$.squash' IS NOT NULL
             OR snapshot->>'$.spec' IS NOT NULL) AND phase='Unknown'",
        )?
        .exists(params![owner, task.task_id])?)
}

pub(super) fn read_publication(
    db: &Connection,
    owner: i64,
    task: &DevelopmentTask,
    request: Option<&str>,
) -> Result<Option<Publication>, StoreError> {
    let record: Option<Publication> = db
        .query_row(
            "SELECT snapshot FROM development_requests WHERE account_id=?1 AND task_id=?2
            AND snapshot->>'$.attempt_id'=?3 AND snapshot->>'$.publication' IS NOT NULL
            AND (?4 IS NULL OR request_id=?4) ORDER BY rowid DESC LIMIT 1",
            params![owner, task.task_id, task.attempt_id, request],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|s| serde_json::from_str(&s).map_err(|_| StoreError::InvalidSchema))
        .transpose()?;
    if let Some(record) = &record
        && let Some(receipt) = &record.receipt
    {
        verify_comment_owner(db, owner, &record.task.request_id, receipt)?;
    }
    Ok(record)
}

impl DevelopmentTasks<'_> {
    pub(crate) fn publication(
        &self,
        owner: i64,
        task: &DevelopmentTask,
        request: Option<&str>,
    ) -> Result<Option<Publication>, StoreError> {
        read_publication(&self.connection(), owner, task, request)
    }

    pub(crate) fn begin_publication(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        command: &Value,
    ) -> Result<Publication, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        reports::authorize(&tx, owner, login, task)?;
        let field = |k: &str| command[k].as_str().ok_or(StoreError::RequestConflict);
        let request = field("operation")?;
        let mut check = task.clone();
        check.request_id = field("check_request")?.into();
        let (saved, proof) = latest(&tx, owner, &check)?.ok_or(StoreError::RequestConflict)?;
        // Re-saving identical evidence does not create another publication right.
        let digest = Sha256::digest(encode((&check.request_id, &proof))?);
        let draft_confirmed = tx.prepare(
            "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=? AND request_id=?
             AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.check.recipe'='draft_pr' AND phase='Confirmed'",
        )?.exists(params![owner, task.task_id, field("draft_request")?, task.attempt_id])?;
        let duplicate = tx
            .prepare(
                "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=?
             AND snapshot->>'$.publication' IS NOT NULL AND fingerprint=?",
            )?
            .exists(params![owner, task.task_id, &digest[..]])?;
        if !task.check_ready()
            || task.claim.is_none()
            || current(&tx, owner, &task.task_id)?.as_ref() != Some(task)
            || saved != field("proof_request")?
            || proof["complete"] != true
            || pending(&tx, owner, task)?
            || !draft_confirmed
            || duplicate
        {
            return Err(StoreError::RequestConflict);
        }
        let mut record = task.clone();
        record.request_id = request.into();
        record.phase = Phase::Unknown;
        let prior = Publication {
            task: record,
            publication: command.clone(),
            receipt: None,
            login,
            started: crate::auth::now_unix_secs(),
            ended: None,
        };
        if tx.execute(
            "INSERT INTO development_requests(account_id,request_id,fingerprint,current,snapshot)
            VALUES(?,?,?,0,?) ON CONFLICT DO NOTHING",
            params![owner, request, &digest[..], encode(&prior)?],
        )? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(prior)
    }

    pub(crate) fn confirm_publication(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        prior: &Publication,
        receipt: &Value,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        reports::authorize(&tx, owner, login, task)?;
        let mut check = task.clone();
        check.request_id = prior.publication["check_request"]
            .as_str()
            .ok_or(StoreError::RequestConflict)?
            .into();
        let (saved, _) = latest(&tx, owner, &check)?.ok_or(StoreError::RequestConflict)?;
        if current(&tx, owner, &task.task_id)?.as_ref() != Some(task)
            || prior.publication["proof_request"] != saved
        {
            return Err(StoreError::RequestConflict);
        }
        verify_comment_owner(&tx, owner, &prior.task.request_id, receipt)?;
        let updated = tx.execute(
            "UPDATE development_requests SET snapshot=json_set(snapshot,'$.phase','Confirmed',
             '$.receipt',json(?),'$.ended',?) WHERE account_id=? AND task_id=? AND request_id=?
             AND NOT current AND phase='Unknown' AND snapshot=?",
            params![
                encode(receipt)?,
                crate::auth::now_unix_secs(),
                owner,
                task.task_id,
                prior.task.request_id,
                encode(prior)?
            ],
        )?;
        // Another reader may already have settled the same operation. Never
        // overwrite that observation or accept a different receipt.
        if updated == 0 && !tx.prepare(
            "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=? AND request_id=?
             AND NOT current AND phase='Confirmed' AND snapshot->>'$.publication'=json(?)
             AND snapshot->>'$.receipt'=json(?)",
        )?.exists(params![owner, task.task_id, prior.task.request_id,
            encode(&prior.publication)?, encode(receipt)?])? {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }
}
