//! One isolated database manages a single explicitly shared Linux device.
//! The immutable request order arbitrates the slot even across connections.
use super::*;
use clowder_protocol::{
    CANDIDATE_PUSH, CheckReport, CheckResult, PROJECT_CHECK, PushRemote, PushReport, PushResult,
};
use serde_json::{Value, json};

pub(crate) enum ResourceReceipt<'a> {
    Check(&'a CheckReport),
    Push(&'a PushReport, &'a PushRemote),
}

pub(crate) enum CancelTarget<'a> {
    Check,
    Push,
    Review(&'a clowder_protocol::ReviewTarget, &'a str),
}

fn now() -> i64 {
    std::time::SystemTime::UNIX_EPOCH
        .elapsed()
        .unwrap_or_default()
        .as_millis() as i64
}

pub(super) fn enqueue(
    db: &Connection,
    owner: i64,
    login: i64,
    request: &str,
    kind: &str,
) -> Result<(), StoreError> {
    if db.execute(
        "UPDATE development_requests SET snapshot=json_set(snapshot,'$.resource',
        json_object('kind',?,'queued',?,'login',?)) WHERE account_id=? AND request_id=?",
        params![kind, now(), login, owner, request],
    )? != 1
    {
        return Err(StoreError::RequestConflict);
    }
    Ok(())
}

fn first(db: &Connection, owner: i64, request: &str) -> Result<bool, StoreError> {
    Ok(db.prepare("SELECT 1 FROM development_requests WHERE account_id=? AND request_id=?
        AND rowid=(SELECT rowid FROM development_requests WHERE snapshot->>'$.resource.queued' IS NOT NULL
        AND snapshot->>'$.resource.ended' IS NULL ORDER BY rowid LIMIT 1)
        AND snapshot->>'$.resource.started' IS NULL")?.exists(params![owner,request])?)
}

pub(super) fn finish(
    db: &Connection,
    owner: i64,
    request: &str,
    known: bool,
) -> Result<(), StoreError> {
    if db.execute(
        "UPDATE development_requests SET snapshot=json_set(snapshot,
        '$.resource.ended',?,'$.resource.uncertain',?)
        WHERE account_id=? AND request_id=? AND snapshot->>'$.resource.started' IS NOT NULL
        AND snapshot->>'$.resource.ended' IS NULL",
        params![known.then(now), !known, owner, request],
    )? != 1
    {
        return Err(StoreError::RequestConflict);
    }
    Ok(())
}

// The original request owns its occupation interval. Another login may
// already have proved its end, without authority to recover the answer.
pub(super) fn finish_review_slot(
    tx: &rusqlite::Transaction<'_>,
    owner: i64,
    operation: &str,
) -> Result<(), StoreError> {
    let ended = tx
        .query_row(
            "SELECT snapshot->>'$.resource.ended' IS NOT NULL FROM development_requests
         WHERE account_id=? AND request_id=? AND NOT current
         AND snapshot->>'$.resource.kind'=? AND snapshot->>'$.resource.started' IS NOT NULL",
            params![owner, operation, clowder_protocol::REVIEW_CAPABILITY],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .ok_or(StoreError::RequestConflict)?;
    if !ended {
        finish(tx, owner, operation, true)?;
    }
    Ok(())
}

impl DevelopmentTasks<'_> {
    pub(crate) fn resource_waiting(&self, owner: i64, request: &str) -> Result<bool, StoreError> {
        Ok(self.connection().prepare(
            "SELECT 1 FROM development_requests WHERE account_id=? AND request_id=?
            AND snapshot->>'$.resource.queued' IS NOT NULL AND snapshot->>'$.resource.started' IS NULL
            AND snapshot->>'$.resource.ended' IS NULL"
        )?.exists(params![owner,request])?)
    }

    pub(crate) fn at_front(&self, owner: i64, request: &str) -> Result<bool, StoreError> {
        first(&self.connection(), owner, request)
    }

    pub(crate) fn acquire_resource(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        request: &str,
        review: Option<&clowder_protocol::ReviewTarget>,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(target) = review {
            reviews::authorize(&tx, owner, login, task, target)?;
        } else {
            reports::authorize(&tx, owner, login, task)?;
            if task.request_id != request
                || current(&tx, owner, &task.task_id)?.as_ref() != Some(task)
            {
                return Err(StoreError::RequestConflict);
            }
        }
        if !first(&tx, owner, request)?
            || tx.execute(
                "UPDATE development_requests SET snapshot=json_set(snapshot,
            '$.resource.started',?) WHERE account_id=? AND task_id=? AND request_id=?
            AND snapshot->>'$.resource.login'=? AND current=?",
                params![now(), owner, task.task_id, request, login, review.is_none()],
            )? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn skip_resource(&self, owner: i64, request: &str) -> Result<(), StoreError> {
        skip(&self.connection(), owner, request, false)
    }

    // Serialize with acquire_resource. The original request is the only
    // cancellation key. Never apply a stale click to the new queue head.
    pub(crate) fn cancel_resource(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        request: &str,
        target: CancelTarget<'_>,
    ) -> Result<&'static str, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let kind = match target {
            CancelTarget::Review(reviewer, check) => {
                reviews::authorize(&tx, owner, login, task, reviewer)?;
                let record = reviews::find(&tx, owner, task, Some(request))?
                    .ok_or(StoreError::RequestConflict)?;
                if record["check"] != check
                    || record["request"]["probe"]["target"] != json!(reviewer)
                {
                    return Err(StoreError::RequestConflict);
                }
                clowder_protocol::REVIEW_CAPABILITY
            }
            CancelTarget::Check | CancelTarget::Push => {
                reports::authorize(&tx, owner, login, task)?;
                if current(&tx, owner, &task.task_id)?.as_ref() != Some(task) {
                    return Err(StoreError::RequestConflict);
                }
                if matches!(target, CancelTarget::Check) {
                    PROJECT_CHECK
                } else {
                    CANDIDATE_PUSH
                }
            }
        };
        let (started, ended, uncertain, cancelled) = tx.query_row(
            "SELECT snapshot->>'$.resource.started' IS NOT NULL, snapshot->>'$.resource.ended' IS NOT NULL,
             snapshot->>'$.resource.uncertain' IS 1, snapshot->>'$.resource.cancelled' IS 1
             FROM development_requests WHERE account_id=? AND task_id=? AND request_id=?
             AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.resource.kind'=?
             AND snapshot->>'$.resource.queued' IS NOT NULL",
            params![owner, task.task_id, request, task.attempt_id, kind],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, bool>(1)?, r.get::<_, bool>(2)?, r.get::<_, bool>(3)?)),
        ).optional()?.ok_or(StoreError::RequestConflict)?;
        let result = match (started, ended) {
            (true, true) => "ended",
            (true, false) if uncertain => "uncertain",
            (true, false) => "acquired",
            (false, true) if cancelled => "cancelled",
            (false, true) => "not_dispatched",
            (false, false) => {
                if kind != clowder_protocol::REVIEW_CAPABILITY && task.request_id != request {
                    return Err(StoreError::RequestConflict);
                }
                skip(&tx, owner, request, true)?;
                "cancelled"
            }
        };
        tx.commit()?;
        Ok(result)
    }

    pub(super) fn resource_status(
        tx: &Connection,
        owner: i64,
        task: &DevelopmentTask,
        kind: &str,
    ) -> Result<Value, StoreError> {
        let time = now();
        let repo = task.target.ticket.repository_id;
        let active: i64 = tx.query_row(
            "SELECT COUNT(*) FROM development_requests WHERE current AND account_id=?
                AND phase!='Terminated' AND snapshot->>'$.target.ticket.repository_id'=?",
            params![owner, repo],
            |r| r.get(0),
        )?;
        let holder = tx.query_row(
            "SELECT snapshot->>'$.target.ticket.number', snapshot->>'$.resource.kind',
                snapshot->>'$.resource.started', snapshot->>'$.resource.uncertain'
            FROM development_requests WHERE account_id=? AND snapshot->>'$.target.ticket.repository_id'=?
                AND snapshot->>'$.resource.started' IS NOT NULL AND snapshot->>'$.resource.ended' IS NULL",
            params![owner,repo],
            |r| Ok(json!({
                "number": r.get::<_,i64>(0)?,
                "kind": r.get::<_,String>(1)?,
                "elapsed_ms": (time-r.get::<_,i64>(2)?).max(0),
                "uncertain": r.get::<_,Option<bool>>(3)?.unwrap_or(false)
            })),
        ).optional()?;
        let latest = tx.query_row(
            "SELECT request_id, snapshot->>'$.resource.queued', snapshot->>'$.resource.started',
                snapshot->>'$.resource.ended', snapshot->>'$.resource.cancelled' IS 1
            FROM development_requests WHERE account_id=? AND task_id=?
                AND snapshot->>'$.attempt_id'=? AND snapshot->>'$.resource.kind'=?
            ORDER BY rowid DESC LIMIT 1",
            params![owner,task.task_id,task.attempt_id,kind],
            |r|{
                let queued:i64=r.get(1)?;
                let started:Option<i64>=r.get(2)?;
                let ended:Option<i64>=r.get(3)?;
                Ok(json!({
                    "request_id": r.get::<_,String>(0)?,
                    "wait_ms": (started.or(ended).unwrap_or(time)-queued).max(0),
                    "elapsed_ms": started.map(|start|(ended.unwrap_or(time)-start).max(0)),
                    "ended": ended.is_some(),
                    "cancelled": r.get::<_,bool>(4)?
                }))
            },
        ).optional()?;
        Ok(json!({"active":active,"holder":holder,"latest":latest}))
    }
}

// Waiting requests never crossed the dispatch boundary. Keep their history
// without treating a restart or failed preflight as a possible external write.
fn skip(db: &Connection, owner: i64, request: &str, cancelled: bool) -> Result<(), StoreError> {
    let mut report = clowder_protocol::CheckReport::unknown();
    report.result = clowder_protocol::CheckResult::NotRun;
    if db.execute(
        "UPDATE development_requests SET snapshot=json_set(snapshot,
        '$.resource.ended',?,'$.resource.cancelled',?,'$.phase',coalesce(snapshot->>'$.check.prior','Terminated'),
        '$.revision',(snapshot->>'$.revision')+1,
        '$.check.report',json(CASE WHEN snapshot->>'$.check.recipe'=? THEN ? END))
        WHERE account_id=? AND request_id=? AND snapshot->>'$.resource.queued' IS NOT NULL
        AND snapshot->>'$.resource.started' IS NULL AND snapshot->>'$.resource.ended' IS NULL",
        params![
            now(),
            cancelled,
            clowder_protocol::PROJECT_CHECK,
            encode(report)?,
            owner,
            request
        ],
    )? != 1
    {
        return Err(StoreError::RequestConflict);
    }
    Ok(())
}

pub(super) fn recover(db: &Connection) -> Result<(), StoreError> {
    let mut stmt = db.prepare(
        "SELECT account_id,request_id FROM development_requests
            WHERE snapshot->>'$.resource.queued' IS NOT NULL AND snapshot->>'$.resource.started' IS NULL
            AND snapshot->>'$.resource.ended' IS NULL",
    )?;
    let queued = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    for (owner, request) in queued {
        skip(db, owner, &request, false)?;
    }
    // Fence work dispatched by an older Server too. For legacy operations
    // the only known occupation interval starts when we observe the holder.
    db.execute(
        "UPDATE development_requests SET snapshot=json_set(snapshot,'$.resource',
            json_object('kind',coalesce(snapshot->>'$.check.recipe',?1),'queued',?2,'started',?2))
         WHERE snapshot->>'$.resource' IS NULL AND phase IN ('Sent','Unknown')
         AND ((current AND snapshot->>'$.check.recipe' IN (?3,?4))
            OR (NOT current AND snapshot->>'$.review' IS NOT NULL))",
        params![
            clowder_protocol::REVIEW_CAPABILITY,
            now(),
            PROJECT_CHECK,
            CANDIDATE_PUSH
        ],
    )?;
    db.execute("UPDATE development_requests SET snapshot=json_set(snapshot,'$.resource.uncertain',1)
        WHERE snapshot->>'$.resource.started' IS NOT NULL AND snapshot->>'$.resource.ended' IS NULL",[])?;
    Ok(())
}

impl DevelopmentTasks<'_> {
    pub(crate) fn confirm_review_end(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        operation: &str,
        request: &clowder_protocol::ReviewRequest,
        interrupted: bool,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        reviews::authorize(&tx, owner, login, task, &request.probe.target)?;
        let fingerprint = request
            .job
            .as_ref()
            .and_then(|j| j.fingerprint())
            .ok_or(StoreError::RequestConflict)?;
        if !tx.prepare(
            "SELECT 1 FROM development_requests WHERE account_id=? AND task_id=? AND request_id=?
            AND NOT current AND phase='Unknown' AND snapshot->>'$.attempt_id'=? AND fingerprint=?
            AND (snapshot->>'$.resource.uncertain'=1 OR snapshot->>'$.resource.ended' IS NOT NULL)
            AND snapshot->>'$.review.request'=json(?)"
        )?.exists(params![owner,task.task_id,operation,task.attempt_id,fingerprint.as_bytes(),encode(json!(request))?])? {
            return Err(StoreError::RequestConflict);
        }
        if interrupted
            && tx.execute(
                "UPDATE development_requests SET snapshot=json_set(snapshot,
            '$.review.outcome','interrupted','$.review.ended',?,'$.phase','Confirmed')
            WHERE account_id=? AND request_id=? AND snapshot->>'$.review.login'=?
            AND snapshot->>'$.revision'=?",
                params![
                    crate::auth::now_unix_secs(),
                    owner,
                    operation,
                    login,
                    task.revision as i64
                ],
            )? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        finish_review_slot(&tx, owner, operation)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn review_stopped(
        &self,
        owner: i64,
        request: &str,
        completed: bool,
    ) -> Result<(), StoreError> {
        finish(&self.connection(), owner, request, completed)
    }

    // Exact original readback can release this device, never the task's
    // reservation or a previous authority revision.
    pub(crate) fn confirm_resource_end(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        receipt: ResourceReceipt<'_>,
    ) -> Result<(), StoreError> {
        let (kind, receipt) = match receipt {
            ResourceReceipt::Check(report)
                if report.valid()
                    && (report.exit_code.is_some() || report.result == CheckResult::NotRun) =>
            {
                (PROJECT_CHECK, encode(report)?)
            }
            ResourceReceipt::Push(report, observed)
                if report.valid_for(&task.target.binding.head)
                    && (report.result != PushResult::Unknown
                        || matches!(
                            (report.hook_exit, report.git_exit),
                            (Some(0..=125), Some(0..=125))
                        ))
                    && report.remote.as_ref() == Some(observed) =>
            {
                (CANDIDATE_PUSH, encode(report)?)
            }
            _ => return Err(StoreError::RequestConflict),
        };
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        reports::authorize(&tx, owner, login, task)?;
        if task.phase != Phase::Unknown
            || current(&tx, owner, &task.task_id)?.as_ref() != Some(task)
            || tx.execute(
                "UPDATE development_requests SET snapshot=json_set(snapshot,
                '$.check.report',json(?)) WHERE current AND account_id=? AND request_id=?
                AND snapshot->>'$.resource.kind'=? AND snapshot->>'$.resource.uncertain'=1",
                params![receipt, owner, task.request_id, kind],
            )? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        finish(&tx, owner, &task.request_id, true)?;
        tx.commit()?;
        Ok(())
    }
}
