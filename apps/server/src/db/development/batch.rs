//! A dedicated trial holds one fixed selection. Queueing reserves ownership,
//! but only winning the transaction below allows a worktree dispatch.
use super::*;
use Status::*;
use StoreError::RequestConflict;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Status {
    Queued,
    Active,
    Review,
    Rework,
    Unverified,
    Released,
    Merged { commit: String, tree: String },
    BaseChanged,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Entry {
    pub id: String,
    pub slots: usize,
    pub files: Vec<String>,
    pub dependencies: Vec<i64>,
    pub claim: Claim,
    pub status: Status,
}

impl Status {
    pub(crate) fn occupies(&self) -> bool {
        matches!(self, Active | Review | Rework | Unverified)
    }
}

impl DevelopmentTask {
    pub(crate) fn entry(&self) -> Option<&Entry> {
        self.creation.as_ref()?.batch.as_ref()
    }

    pub(crate) fn wait_reason(&self, rows: &[Self]) -> Option<String> {
        let entry = self.entry()?;
        for dep in &entry.dependencies {
            if !rows.iter().any(|t| {
                t.target.ticket.number == *dep
                    && t.entry().is_some_and(|e| matches!(e.status, Merged { .. }))
            }) {
                return Some(format!("等待 #{dep} 验收并合入基线"));
            }
        }
        let mut used = 0;
        for t in rows {
            let Some(other) = t.entry().filter(|e| e.status.occupies()) else {
                continue;
            };
            used += 1;
            if let Some(path) = other.files.iter().find(|path| entry.files.contains(path)) {
                return Some(format!("与 #{} 共用 {path}", t.target.ticket.number));
            }
        }
        (used >= entry.slots).then(|| "等待开发名额".into())
    }
}

fn read(db: &Connection, owner: i64, repo: i64) -> Result<Vec<DevelopmentTask>, StoreError> {
    let mut statement=db.prepare("SELECT snapshot FROM development_requests WHERE current AND account_id=?
        AND snapshot->>'$.target.ticket.repository_id'=? AND snapshot->>'$.creation.batch' IS NOT NULL
        ORDER BY snapshot->>'$.target.ticket.number'")?;
    statement
        .query_map(params![owner, repo], |row| row.get::<_, String>(0))?
        .map(|s| decode(&s?))
        .collect()
}

impl DevelopmentTasks<'_> {
    pub(crate) fn batch(&self, owner: i64, repo: i64) -> Result<Vec<DevelopmentTask>, StoreError> {
        read(&self.connection(), owner, repo)
    }

    pub(crate) fn start_batch(
        &self,
        owner: i64,
        queue: &[(Target, Creation)],
    ) -> Result<(), StoreError> {
        let (first, approval) = queue.first().ok_or(RequestConflict)?;
        let batch = approval.batch.as_ref().ok_or(RequestConflict)?;
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !(1..=queue.len()).contains(&batch.slots)
            || !read(&tx, owner, first.ticket.repository_id)?.is_empty()
        {
            return Err(RequestConflict);
        }
        for (target, creation) in queue {
            let e = creation.batch.as_ref().ok_or(RequestConflict)?;
            if e.status != Queued
                || e.id != batch.id
                || e.slots != batch.slots
                || creation.login != approval.login
                || creation.registration != approval.registration
                || target.ticket.repository_id != first.ticket.repository_id
                || Self::record_in(
                    &tx,
                    owner,
                    &e.claim.bound_request,
                    target,
                    Change::Create(creation),
                    Some(creation.login),
                    None,
                )?
                .replayed
            {
                return Err(RequestConflict);
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn batch_transition(
        &self,
        owner: i64,
        prior: &DevelopmentTask,
        next: Status,
    ) -> Result<DevelopmentTask, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = read(&tx, owner, prior.target.ticket.repository_id)?;
        if !rows.contains(prior) {
            return Err(RequestConflict);
        }
        let mut task = prior.clone();
        let creation = task.creation.as_mut().ok_or(RequestConflict)?;
        reports::authorize(&tx, owner, creation.login, prior)?;
        let e = creation.batch.as_mut().ok_or(RequestConflict)?;
        match (&e.status, &next) {
            (Queued, Active | Blocked | BaseChanged)
                if rows.iter().find(|t| {
                    t.entry().is_some_and(|e| e.status == Queued) && t.wait_reason(&rows).is_none()
                }) == Some(prior) =>
            {
                if next == Active {
                    task.phase = Phase::Sent
                }
            }
            (prior, Unverified) if prior.occupies() => {}
            (prior, Review | Rework | Released | Merged { .. })
                if prior.occupies()
                    && task.phase == Phase::Confirmed
                    && task.step == Step::Claim(ClaimEffect::Comment) => {}
            _ => return Err(RequestConflict),
        }
        e.status = next;
        task.revision += 1;
        tx.execute("UPDATE development_requests SET snapshot=? WHERE current AND account_id=? AND task_id=?",
            params![encode(&task)?,owner,task.task_id])?;
        tx.commit()?;
        Ok(task)
    }
}
