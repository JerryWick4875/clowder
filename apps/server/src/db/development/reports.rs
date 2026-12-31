//! A follow-up is an independent effect on the same attempt. Never replace
//! the current row, its claim, its check history or its worktree reservation.
use super::*;
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Report {
    #[serde(flatten)]
    pub task: DevelopmentTask,
    pub report: Value,
    pub created: Option<(u64, u64)>,
    login: i64,
    started: i64,
    ended: Option<i64>,
}

pub(super) fn authorize(
    db: &Connection,
    owner: i64,
    login: i64,
    task: &DevelopmentTask,
) -> Result<(), StoreError> {
    if !db
        .prepare("SELECT 1 FROM login_sessions WHERE id=? AND account_id=? AND expires_at>?")?
        .exists(params![login, owner, crate::auth::now_unix_secs()])?
    {
        return Err(StoreError::RequestConflict);
    }
    verify_target(db, owner, &task.target)
}

pub(super) fn pending(
    db: &Connection,
    owner: i64,
    task: &DevelopmentTask,
) -> Result<bool, StoreError> {
    Ok(db
        .prepare(
            "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=?
            AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.report' IS NOT NULL
            AND phase!='Confirmed'",
        )?
        .exists(params![owner, task.task_id, task.attempt_id])?)
}

impl DevelopmentTasks<'_> {
    pub(crate) fn report(
        &self,
        owner: i64,
        task: &DevelopmentTask,
        request: Option<&str>,
    ) -> Result<Option<Report>, StoreError> {
        self.connection()
            .query_row(
                "SELECT snapshot FROM development_requests WHERE account_id=?1 AND task_id=?2
            AND snapshot->>'$.attempt_id'=?3 AND snapshot->>'$.report' IS NOT NULL
            AND (?4 IS NULL OR request_id=?4) ORDER BY rowid DESC LIMIT 1",
                params![owner, task.task_id, task.attempt_id, request],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .map(|text| serde_json::from_str(&text).map_err(|_| StoreError::InvalidSchema))
            .transpose()
    }

    pub(crate) fn begin_report(
        &self,
        owner: i64,
        login: i64,
        source: &DevelopmentTask,
        request: &str,
        issue: &Value,
    ) -> Result<Report, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        authorize(&tx, owner, login, source)?;
        let digest = Sha256::digest(encode(issue)?);
        if source.phase != Phase::Confirmed
            || source.step != Step::Claim(ClaimEffect::Comment)
            || source
                .claim_receipt
                .as_ref()
                .and_then(|c| c.comment_id)
                .is_none()
            || current(&tx, owner, &source.task_id)?.as_ref() != Some(source)
            || tx
                .prepare(
                    "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=?
                AND snapshot->>'$.report' IS NOT NULL AND (fingerprint=? OR phase!='Confirmed')",
                )?
                .exists(params![owner, source.task_id, &digest[..]])?
        {
            return Err(StoreError::RequestConflict);
        }
        // Even cancellation between commit and send must leave a queryable,
        // non-retryable request. Only a verified readback can clear Unknown.
        let mut task = source.clone();
        task.phase = Phase::Unknown;
        task.revision += 1;
        task.request_id = request.into();
        let record = Report {
            task,
            report: issue.clone(),
            created: None,
            login,
            started: crate::auth::now_unix_secs(),
            ended: None,
        };
        if tx.execute(
            "INSERT INTO development_requests(account_id,request_id,fingerprint,current,snapshot)
            VALUES(?,?,?,0,?) ON CONFLICT DO NOTHING",
            params![owner, request, &digest[..], encode(&record)?],
        )? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(record)
    }

    pub(crate) fn confirm_report(
        &self,
        owner: i64,
        login: i64,
        prior: &Report,
        number: u64,
        id: u64,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let task = &prior.task;
        authorize(&tx, owner, login, task)?;
        if prior.created.is_some() || number == 0 || id == 0 {
            return Err(StoreError::RequestConflict);
        }
        if tx.execute(
            "UPDATE development_requests SET snapshot=json_set(snapshot,'$.phase','Confirmed',
             '$.revision', (snapshot->>'$.revision')+1,'$.created',json(?),'$.ended',?)
             WHERE account_id=? AND request_id=? AND NOT current AND phase='Unknown' AND snapshot=?",
            params![encode((number, id))?, crate::auth::now_unix_secs(), owner, task.request_id, encode(prior)?]
        )? != 1 {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }
}
