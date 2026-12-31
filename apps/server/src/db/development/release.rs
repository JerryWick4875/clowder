//! A release reserves the same task even after a crash. The creation request
//! remains addressable and can never become a cleanup request by replay.
use super::*;
use serde_json::Value;
use sha2::{Digest, Sha256};

impl DevelopmentTasks<'_> {
    pub(crate) fn release(
        &self,
        owner: i64,
        task: &DevelopmentTask,
    ) -> Result<Option<Value>, StoreError> {
        self.connection().query_row(
            "SELECT snapshot->>'$.release' FROM development_requests WHERE account_id=? AND task_id=?
            AND snapshot->>'$.attempt_id'=? AND NOT current AND snapshot->>'$.release' IS NOT NULL",
            params![owner,task.task_id,task.attempt_id],|row|row.get::<_,String>(0),
        ).optional()?.map(|text|serde_json::from_str(&text).map_err(|_|StoreError::InvalidSchema)).transpose()
    }

    pub(crate) fn begin_release(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        command: &Value,
    ) -> Result<DevelopmentTask, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        reports::authorize(&tx, owner, login, task)?;
        let request = command["operation"]
            .as_str()
            .ok_or(StoreError::RequestConflict)?;
        let b = &task.target.binding;
        let created = clowder_protocol::WorktreeResult::Created {
            worktree: b.worktree,
            git_dir: b.git_dir,
        };
        if task.phase != Phase::Waiting
            || task.step != Step::Implement
            || task
                .creation
                .as_ref()
                .is_none_or(|c| c.batch.is_some() || c.result != Some(created))
            || current(&tx, owner, &task.task_id)?.as_ref() != Some(task)
            || tx
                .prepare("SELECT 1 FROM development_requests WHERE task_id=? AND NOT current")?
                .exists([&task.task_id])?
        {
            return Err(StoreError::RequestConflict);
        }
        let mut pending = task.clone();
        pending.phase = Phase::Unknown;
        pending.revision += 1;
        let mut record = pending.clone();
        record.request_id = request.to_owned();
        record.creation = None;
        let body = encode(command)?;
        let hash = Sha256::digest(&body);
        if tx.execute(
            "INSERT INTO development_requests(account_id,request_id,fingerprint,current,snapshot)
             VALUES(?,?,?,0,json_set(?,'$.release',json(?),'$.login',?,'$.started',?)) ON CONFLICT DO NOTHING",
            params![owner,request,&hash[..],encode(record)?,body,login,crate::auth::now_unix_secs()]
        )? != 1 || tx.execute("UPDATE development_requests SET snapshot=? WHERE account_id=? AND request_id=? AND current",
            params![encode(&pending)?,owner,task.request_id])? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(pending)
    }

    pub(crate) fn finish_release(
        &self,
        owner: i64,
        login: i64,
        pending: &DevelopmentTask,
        command: &Value,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        reports::authorize(&tx, owner, login, pending)?;
        if pending.phase != Phase::Unknown || current(&tx,owner,&pending.task_id)?.as_ref()!=Some(pending)
            || tx.execute("UPDATE development_requests SET snapshot=json_set(snapshot,'$.phase','Confirmed','$.ended',?)
              WHERE account_id=? AND task_id=? AND request_id=? AND NOT current AND phase='Unknown'
              AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.revision'=? AND snapshot->>'$.release'=json(?)",
              params![crate::auth::now_unix_secs(),owner,pending.task_id,command["operation"].as_str(),pending.attempt_id,pending.revision as i64,encode(command)?])? != 1
            || tx.execute("UPDATE development_requests SET snapshot=json_set(snapshot,'$.phase','Terminated','$.revision',?)
              WHERE account_id=? AND request_id=? AND current",
               params![pending.revision as i64+1,owner,pending.request_id])? != 1
        {
            return Err(StoreError::RequestConflict)
        }
        tx.commit()?;
        Ok(())
    }
}
