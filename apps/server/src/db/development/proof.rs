//! Proof revisions are independent records. A new check starts with no draft.
use super::*;
use clowder_protocol::PROJECT_CHECK;
use serde_json::Value;
use sha2::{Digest, Sha256};

fn latest(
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
