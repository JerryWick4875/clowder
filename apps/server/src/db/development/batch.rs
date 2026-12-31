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
    #[serde(default)]
    pub control: Control,
    pub id: String,
    pub slots: usize,
    pub files: Vec<String>,
    pub dependencies: Vec<i64>,
    pub claim: Claim,
    pub status: Status,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Control {
    pub paused: bool,
    pub revision: u32,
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

    pub(crate) fn queued(&self) -> Option<&Entry> {
        self.entry().filter(|entry| entry.status == Queued)
    }

    pub(crate) fn can_dispatch(&self, rows: &[Self]) -> bool {
        self.queued().is_some_and(|entry| !entry.control.paused) && self.wait_reason(rows).is_none()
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
    let rows = statement
        .query_map(params![owner, repo], |row| row.get::<_, String>(0))?
        .map(|s| decode(&s?))
        .collect::<Result<Vec<_>, StoreError>>()?;
    let mut queue = rows.iter().filter_map(DevelopmentTask::queued);
    if let Some(first) = queue.next()
        && queue.any(|entry| entry.control != first.control || entry.id != first.id)
    {
        return Err(StoreError::InvalidSchema);
    }
    Ok(rows)
}

fn save(db: &Connection, owner: i64, task: &DevelopmentTask) -> Result<(), StoreError> {
    if db.execute(
        "UPDATE development_requests SET snapshot=? WHERE current AND account_id=? AND task_id=?",
        params![encode(task)?, owner, task.task_id],
    )? != 1
    {
        return Err(StoreError::InvalidSchema);
    }
    Ok(())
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
                || e.control != Control::default()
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

    // Only queued snapshots share the switch. Mutating an occupied row would
    // invalidate the in-flight dispatch's exact snapshot and lose its receipt.
    pub(crate) fn set_batch_paused(
        &self,
        owner: i64,
        login: i64,
        expected: &DevelopmentTask,
        paused: bool,
    ) -> Result<(), StoreError> {
        let prior = expected.queued().ok_or(RequestConflict)?;
        let approval = expected.creation.as_ref().ok_or(RequestConflict)?;
        let binding = &expected.target.binding;
        if prior.control.paused == paused || approval.login != login {
            return Err(RequestConflict);
        }
        let control = Control {
            paused,
            revision: prior
                .control
                .revision
                .checked_add(1)
                .ok_or(RequestConflict)?,
        };
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = read(&tx, owner, expected.target.ticket.repository_id)?;
        let mut changed = false;
        for mut task in rows.into_iter().filter(|task| task.queued().is_some()) {
            reports::authorize(&tx, owner, login, &task)?;
            let creation = task.creation.as_mut().ok_or(RequestConflict)?;
            let entry = creation.batch.as_mut().ok_or(RequestConflict)?;
            if entry.id != prior.id
                || entry.control != prior.control
                || creation.login != login
                || creation.registration != approval.registration
                || task.target.binding.generation != binding.generation
                || task.target.binding.authority_revision != binding.authority_revision
            {
                return Err(RequestConflict);
            }
            entry.control = control;
            save(&tx, owner, &task)?;
            changed = true;
        }
        if !changed {
            return Err(RequestConflict);
        }
        tx.commit()?;
        Ok(())
    }

    // Readback can settle the original effect, but cannot grant the next
    // write. Only the dispatch path may put a task into Active.
    pub(crate) fn reconcile_batch_claim(
        &self,
        owner: i64,
        login: i64,
        prior: &DevelopmentTask,
        comment: Option<u64>,
        status: Status,
    ) -> Result<DevelopmentTask, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        reports::authorize(&tx, owner, login, prior)?;
        let Step::Claim(effect) = prior.step else {
            return Err(RequestConflict);
        };
        let mut task = prior.clone();
        let creation = task.creation.as_mut().ok_or(RequestConflict)?;
        let entry = creation.batch.as_mut().ok_or(RequestConflict)?;
        let receipt = task.claim_receipt.as_mut().ok_or(RequestConflict)?;
        if creation.login != login
            || !entry.status.occupies()
            || prior.claim.as_ref() != Some(&entry.claim)
            || prior.request_id != entry.claim.operation(effect)
            || !matches!(prior.phase, Phase::Sent | Phase::Unknown | Phase::Confirmed)
            || comment == Some(0)
            || receipt.comment_id.is_some() && receipt.comment_id != comment
            || (effect == ClaimEffect::Comment) != comment.is_some()
            || !(status == Unverified
                || comment.is_some()
                    && matches!(status, Review | Rework | Released | Merged { .. }))
            || current(&tx, owner, &prior.task_id)?.as_ref() != Some(prior)
        {
            return Err(RequestConflict);
        }
        entry.status = status;
        receipt.comment_id = comment;
        receipt.ended.get_or_insert_with(crate::auth::now_unix_secs);
        task.phase = Phase::Confirmed;
        if task != *prior {
            task.revision += 1;
            save(&tx, owner, &task)?;
        }
        tx.commit()?;
        Ok(task)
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
                if rows.iter().find(|t| t.can_dispatch(&rows)) == Some(prior) =>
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
        save(&tx, owner, &task)?;
        tx.commit()?;
        Ok(task)
    }
}
