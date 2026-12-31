//! Task arbitration in the Server database.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::{Store, StoreError};

pub(crate) mod batch;
mod checks;
pub(crate) use checks::PushEntry;
mod patches;
mod proof;
mod release;
pub(crate) mod reports;
mod resources;
pub(crate) use resources::{CancelTarget, ResourceReceipt};
mod reviews;
#[cfg(test)]
mod tests;

pub(super) const SCHEMA: &[(&str, &str)] = &[
    ("development_requests", "CREATE TABLE development_requests (
    account_id INTEGER NOT NULL REFERENCES accounts(id),
    request_id TEXT NOT NULL,
    fingerprint BLOB NOT NULL,
    current INTEGER NOT NULL CHECK(current IN (0,1)),
    snapshot TEXT NOT NULL CHECK(json_valid(snapshot)),
    task_id TEXT AS (snapshot ->> '$.task_id') NOT NULL,
    phase TEXT AS (snapshot ->> '$.phase') NOT NULL,
    PRIMARY KEY (account_id, request_id)
) STRICT"),
    ("current_task", "CREATE UNIQUE INDEX current_task ON development_requests(task_id) WHERE current"),
    ("current_ticket", "CREATE UNIQUE INDEX current_ticket ON development_requests(
    account_id, snapshot ->> '$.target.ticket.host', snapshot ->> '$.target.ticket.repository_id',
    snapshot ->> '$.target.ticket.number'
) WHERE current"),
    ("active_worktree", "CREATE UNIQUE INDEX active_worktree ON development_requests(snapshot ->> '$.target.binding.worktree')
    WHERE current AND phase != 'Terminated'"),
    ("active_branch", "CREATE UNIQUE INDEX active_branch ON development_requests(
    snapshot ->> '$.target.binding.common_dir', snapshot ->> '$.target.binding.branch'
) WHERE current AND phase != 'Terminated'"),
];

pub(super) fn validate(conn: &Connection) -> Result<(), StoreError> {
    let mut statement = conn.prepare(
        "SELECT 1 FROM sqlite_schema
         WHERE tbl_name='development_requests' AND name=? AND sql=?",
    )?;
    for &(name, sql) in SCHEMA {
        if !statement.exists([name, sql])? {
            return Err(StoreError::InvalidSchema);
        }
    }
    Ok(())
}

pub(super) fn recover(tx: &rusqlite::Transaction<'_>, now: i64) -> Result<(), StoreError> {
    resources::recover(tx)?;
    // No native turn survives a Server restart. Expire only unanswered
    // permissions. A claimed answer may have taken effect and stays uncertain.
    let mut waiting = tx.prepare(
        "SELECT snapshot->>'$.target.binding.session_id' FROM development_requests
        WHERE current AND phase='Waiting' AND snapshot->>'$.patches' IS NOT NULL",
    )?;
    for id in waiting.query_map([], |row| row.get::<_, String>(0))? {
        let id = id?;
        Store::expire_open_interactions_tx(tx, &id, &id, now)?;
    }
    // An in-flight operation may already have taken effect. Keep its reservation
    // and fence every receipt from the previous process.
    tx.execute(
        "UPDATE development_requests SET snapshot = json_set(snapshot,
            '$.phase', 'Unknown', '$.revision', (snapshot ->> '$.revision') + 1)
         WHERE current AND (phase='Sent' OR (phase='Waiting' AND snapshot->>'$.patches' IS NOT NULL))",
        [],
    )?;
    Ok(())
}

/// Borrows the same connection as accounts, sessions and pairing.
pub struct DevelopmentTasks<'a>(&'a Store);

impl Store {
    pub fn development_tasks(&self) -> DevelopmentTasks<'_> {
        DevelopmentTasks(self)
    }
}

impl DevelopmentTasks<'_> {
    fn connection(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.0.conn.lock().expect("database mutex poisoned")
    }

    pub(crate) fn for_ticket(
        &self,
        owner: i64,
        repo: i64,
        number: i64,
    ) -> Result<Option<DevelopmentTask>, StoreError> {
        self.connection().query_row(
            "SELECT snapshot FROM development_requests WHERE current AND account_id=?
               AND snapshot->>'$.target.ticket.host'='github.com'
               AND snapshot->>'$.target.ticket.repository_id'=? AND snapshot->>'$.target.ticket.number'=?",
            params![owner, repo, number],
            |r| r.get::<_, String>(0),
        ).optional()?.as_deref().map(decode).transpose()
    }

    pub(crate) fn for_worktree(
        &self,
        owner: i64,
        worktree: (u64, u64),
    ) -> Result<Option<DevelopmentTask>, StoreError> {
        self.connection()
            .query_row(
                "SELECT snapshot FROM development_requests
                 WHERE current AND phase != 'Terminated' AND account_id=?
                   AND snapshot->>'$.target.binding.worktree'=?",
                params![owner, encode(worktree)?],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .as_deref()
            .map(decode)
            .transpose()
    }

    pub(crate) fn check_root(
        &self,
        owner: i64,
        p: &clowder_protocol::WorktreePermit,
    ) -> Result<(), StoreError> {
        verify_root(
            &self.connection(),
            params![
                p.session_id,
                owner,
                p.environment_id,
                p.instance_id,
                p.directory,
                p.system_account
            ],
        )
    }

    pub(crate) fn begin_creation(
        &mut self,
        owner: i64,
        request: &str,
        target: &Target,
        approval: &Creation,
    ) -> Result<Recorded, StoreError> {
        self.record_checked(
            owner,
            request,
            target,
            Change::Create(approval),
            Some(approval.login),
            None,
        )
    }

    pub(crate) fn finish_creation(
        &self,
        owner: i64,
        login: i64,
        operation: &DevelopmentTask,
        result: Option<clowder_protocol::WorktreeResult>,
    ) -> Result<DevelopmentTask, StoreError> {
        use clowder_protocol::WorktreeResult;
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if operation.step != Step::Implement
            || !matches!(operation.phase, Phase::Sent | Phase::Unknown)
            || current(&tx, owner, &operation.task_id)?.as_ref() != Some(operation)
            || !tx
                .prepare(
                    "SELECT 1 FROM login_sessions WHERE id=? AND account_id=? AND expires_at>?",
                )?
                .exists(params![login, owner, crate::auth::now_unix_secs()])?
        {
            return Err(StoreError::RequestConflict);
        }
        let mut task = operation.clone();
        let creation = task.creation.as_mut().ok_or(StoreError::RequestConflict)?;
        if creation.batch.is_some() && creation.login != login || creation.result.is_some() {
            return Err(StoreError::RequestConflict);
        }
        creation.result = result;
        let b = &mut task.target.binding;
        task.phase = Phase::Unknown;
        if let Some(WorktreeResult::Created { worktree, git_dir }) = result {
            if worktree.0 != b.common_dir.0
                || git_dir.0 != b.common_dir.0
                || worktree == git_dir
                || worktree == b.common_dir
                || git_dir == b.common_dir
            {
                return Err(StoreError::RequestConflict);
            }
            b.worktree = worktree;
            b.git_dir = git_dir;
            task.phase = Phase::Waiting;
        }
        verify_target(&tx, owner, &task.target)?;
        if task != *operation {
            task.revision += 1;
            tx.execute("UPDATE development_requests SET snapshot=? WHERE account_id=? AND request_id=? AND current",
                params![encode(&task)?,owner,task.request_id])?;
        }
        tx.commit()?;
        Ok(task)
    }

    pub(crate) fn bind(
        &mut self,
        owner: i64,
        login: i64,
        request: &str,
        target: &Target,
    ) -> Result<Recorded, StoreError> {
        self.record_checked(owner, request, target, Change::Start, Some(login), None)
    }

    pub(crate) fn authorize(
        &mut self,
        owner: i64,
        request: &str,
        target: &Target,
        approval: &DevelopmentAuthorization,
    ) -> Result<Recorded, StoreError> {
        self.record_checked(
            owner,
            request,
            target,
            Change::Start,
            Some(approval.login),
            Some(approval),
        )
    }

    /// A failed probe fences the grant and preserves its reservation. A late
    /// failure must never overwrite a newer revision or another login's grant.
    pub(crate) fn require_authorization_review(
        &self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
    ) -> Result<(), StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE development_requests SET snapshot=json_set(snapshot,
                 '$.phase','Unknown','$.revision',(snapshot->>'$.revision') + 1)
             WHERE current AND account_id=? AND request_id=? AND task_id=?
               AND phase='Waiting' AND snapshot->>'$.revision'=?
               AND snapshot->>'$.authorization.login'=?",
            params![
                owner,
                task.request_id,
                task.task_id,
                task.revision as i64,
                login
            ],
        )?;
        if changed == 1 && task.patches.is_some() {
            let id = &task.target.binding.session_id;
            Store::expire_open_interactions_tx(&tx, id, id, crate::auth::now_unix_secs())?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn claim(
        &mut self,
        owner: i64,
        login: i64,
        task: &DevelopmentTask,
        plan: &Claim,
        effect: ClaimEffect,
    ) -> Result<Recorded, StoreError> {
        self.record_checked(
            owner,
            &plan.operation(effect),
            &task.target,
            Change::Claim(task, plan, effect),
            Some(login),
            None,
        )
    }

    pub fn by_request(
        &self,
        owner: i64,
        request: &str,
    ) -> Result<Option<DevelopmentTask>, StoreError> {
        Ok(by_request(&self.connection(), owner, request)?.map(|(_, task)| task))
    }

    pub fn current(&self, owner: i64, task: &str) -> Result<Option<DevelopmentTask>, StoreError> {
        current(&self.connection(), owner, task)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    pub host: String,
    pub repository_id: i64,
    pub number: i64,
    pub ticket_id: i64,
}

/// Verified by the caller before entering storage. Directory identities are
/// (device, inode) on the single local Linux host, independent of path aliases.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub session_id: String,
    pub environment_id: String,
    pub system_account: String,
    pub instance_id: String,
    pub directory: String,
    pub worktree: (u64, u64),
    pub git_dir: (u64, u64),
    pub common_dir: (u64, u64),
    pub branch: String,
    pub base: String,
    pub head: String,
    pub tree: String,
    pub manifest: String,
    pub generation: u64,
    pub authority_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub ticket: Ticket,
    pub binding: Binding,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Waiting,
    Sent,
    Confirmed,
    Unknown,
    Terminated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Step {
    Claim(ClaimEffect),
    Implement,
    Check,
    Commit,
    Push,
    Deliver,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    User,
    Executor,
    Server,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClaimEffect {
    Assign,
    AddProgress,
    RemoveReady,
    Comment,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub bound_request: String,
    pub request_id: String,
    pub repo: String,
    pub actor: String,
    pub actor_id: u64,
    pub digest: String,
    pub comment: String,
}

impl Claim {
    pub fn operation(&self, effect: ClaimEffect) -> String {
        if effect == ClaimEffect::Assign {
            self.request_id.clone()
        } else {
            // Browser request IDs cannot contain a colon.
            format!("{}:{effect:?}", self.request_id)
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevelopmentTask {
    pub task_id: String,
    pub attempt_id: String,
    pub request_id: String,
    pub revision: u64,
    pub target: Target,
    pub phase: Phase,
    pub step: Step,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim: Option<Claim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_receipt: Option<ClaimReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) authorization: Option<DevelopmentAuthorization>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) creation: Option<Creation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) patches: Option<patches::Patches>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Creation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) batch: Option<batch::Entry>,
    pub login: i64,
    pub registration: String,
    pub digest: String,
    pub confirmation_hash: String,
    pub result: Option<clowder_protocol::WorktreeResult>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DevelopmentAuthorization {
    pub login: i64,
    pub scope: clowder_protocol::DevelopmentScope,
    pub digest: String,
    pub confirmation_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimReceipt {
    pub started: i64,
    pub ended: Option<i64>,
    pub comment_id: Option<u64>,
}

impl DevelopmentTask {
    pub fn next(&self) -> Option<Next> {
        use batch::Status::*;
        match self.entry().map(|e| &e.status) {
            Some(Queued) => return Some(Next::Server),
            Some(Released | Merged { .. }) => return None,
            Some(Unverified) => return Some(Next::User),
            _ => {}
        }
        match self.phase {
            Phase::Waiting | Phase::Unknown => Some(Next::User),
            Phase::Sent => Some(Next::Executor),
            Phase::Confirmed if self.claim.is_some() => Some(Next::User),
            Phase::Confirmed => Some(Next::Server),
            Phase::Terminated => None,
        }
    }
}

pub enum Outcome {
    Commented(u64),
    Succeeded,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Serialize)]
pub enum Change<'a> {
    Start,
    Create(&'a Creation),
    Claim(&'a DevelopmentTask, &'a Claim, ClaimEffect),
    Intent(&'a DevelopmentTask),
    Terminate(&'a DevelopmentTask),
    Retry(&'a DevelopmentTask),
}

#[derive(Debug)]
pub struct Recorded {
    pub task: DevelopmentTask,
    pub replayed: bool,
}

fn verify_target(db: &Connection, owner: i64, target: &Target) -> Result<(), StoreError> {
    let t = &target.ticket;
    let b = &target.binding;
    let host_ok = !t.host.is_empty()
        && !t.host.ends_with('.')
        && t.host
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'-'));
    let missing = [
        &b.session_id,
        &b.environment_id,
        &b.system_account,
        &b.instance_id,
        &b.directory,
        &b.branch,
        &b.base,
        &b.head,
        &b.tree,
        &b.manifest,
    ]
    .into_iter()
    .any(|s| s.trim().is_empty() || s.contains('\0'));
    if t.repository_id <= 0
        || t.number <= 0
        || t.ticket_id <= 0
        || !host_ok
        || missing
        || b.generation == 0
        || b.authority_revision == 0
        || b.worktree.1 == 0
        || b.git_dir.1 == 0
        || b.common_dir.1 == 0
    {
        return Err(StoreError::RequestConflict);
    }

    verify_root(
        db,
        params![
            b.session_id,
            owner,
            b.environment_id,
            b.instance_id,
            b.directory,
            b.system_account
        ],
    )
}

fn verify_root(db: &Connection, values: impl rusqlite::Params) -> Result<(), StoreError> {
    let mut root = db.prepare(
        "SELECT 1 FROM chat_sessions s
           JOIN environment_identities e ON s.environment_id=e.environment_id
           JOIN pairing_invitations p ON p.environment_id=e.environment_id
           WHERE s.id=? AND s.bot_id IS NULL AND s.account_id=? AND s.environment_id=? AND s.instance_id=? AND s.canonical_directory=?
             AND e.system_account=? AND e.status='active'
             AND p.created_by_account_id=s.account_id AND p.status='consumed'
             AND NOT EXISTS(SELECT 1 FROM delegations WHERE reserved_child_session_id=s.id)",
    )?;
    if !root.exists(values)? {
        return Err(StoreError::RequestConflict);
    }
    Ok(())
}

fn by_request(
    db: &Connection,
    owner: i64,
    request: &str,
) -> Result<Option<(Vec<u8>, DevelopmentTask)>, StoreError> {
    db.query_row(
        "SELECT fingerprint,snapshot FROM development_requests WHERE account_id=? AND request_id=?",
        params![owner, request],
        |r| Ok((r.get::<_, Vec<u8>>(0)?, r.get::<_, String>(1)?)),
    )
    .optional()?
    .map(|(key, text)| Ok((key, decode(&text)?)))
    .transpose()
}

fn current(db: &Connection, owner: i64, task: &str) -> Result<Option<DevelopmentTask>, StoreError> {
    db.query_row(
        "SELECT snapshot FROM development_requests WHERE account_id=? AND task_id=? AND current",
        params![owner, task],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .as_deref()
    .map(decode)
    .transpose()
}

fn decode(text: &str) -> Result<DevelopmentTask, StoreError> {
    serde_json::from_str(text).map_err(|_| StoreError::InvalidSchema)
}

fn encode(value: impl Serialize) -> Result<String, StoreError> {
    serde_json::to_string(&value).map_err(|_| StoreError::InvalidSchema)
}

impl DevelopmentTasks<'_> {
    /// The caller supplies the current verified target, never client-provided
    /// authority. A successful replay conveys no new right to execute.
    pub fn record(
        &mut self,
        owner: i64,
        request: &str,
        target: &Target,
        change: Change<'_>,
    ) -> Result<Recorded, StoreError> {
        self.record_checked(owner, request, target, change, None, None)
    }

    fn record_checked(
        &mut self,
        owner: i64,
        request: &str,
        target: &Target,
        change: Change<'_>,
        login: Option<i64>,
        authorization: Option<&DevelopmentAuthorization>,
    ) -> Result<Recorded, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let recorded = Self::record_in(&tx, owner, request, target, change, login, authorization)?;
        tx.commit()?;
        Ok(recorded)
    }

    fn record_in(
        tx: &Connection,
        owner: i64,
        request: &str,
        target: &Target,
        change: Change<'_>,
        login: Option<i64>,
        authorization: Option<&DevelopmentAuthorization>,
    ) -> Result<Recorded, StoreError> {
        use sha2::{Digest, Sha256};
        if request.trim().is_empty() || request.contains('\0') {
            return Err(StoreError::RequestConflict);
        }
        if let Change::Claim(task, plan, ..) = change
            && (login.is_none()
                || task.creation.as_ref().is_some_and(|c| {
                    Some(c.login) != login
                        || c.batch
                            .as_ref()
                            .is_none_or(|e| e.status != batch::Status::Active || &e.claim != plan)
                }))
        {
            return Err(StoreError::RequestConflict);
        }
        let fingerprint = Sha256::digest(match authorization {
            Some(approval) => encode((target, &change, approval))?,
            None => encode((target, &change))?,
        });
        if let Some(login) = login
            && !tx
                .prepare(
                    "SELECT 1 FROM login_sessions WHERE id=? AND account_id=? AND expires_at>?",
                )?
                .exists(params![login, owner, crate::auth::now_unix_secs()])?
        {
            return Err(StoreError::RequestConflict);
        }
        if let Some((stored, task)) = by_request(tx, owner, request)? {
            if stored != fingerprint[..] {
                return Err(StoreError::IdempotencyConflict);
            }
            return Ok(Recorded {
                task,
                replayed: true,
            });
        }
        let creation = match change {
            Change::Create(c) if login == Some(c.login) && c.result.is_none() => Some(c),
            Change::Create(_) => return Err(StoreError::RequestConflict),
            _ => None,
        };
        if authorization.is_some() || creation.is_some() {
            let b = &target.binding;
            let now = crate::auth::now_unix_secs();
            if authorization.is_some_and(|approval| !approval.scope.valid())
                || !clowder_protocol::development_root(&b.session_id)
                || tx
                    .prepare(
                        "SELECT 1 FROM chat_sessions s WHERE environment_id=? AND instance_id=?
                     AND NOT (? AND EXISTS(SELECT 1 FROM development_requests d
                         WHERE d.account_id=? AND d.snapshot->>'$.creation.registration'=?
                         AND d.snapshot->>'$.target.binding.session_id'=s.id))",
                    )?
                    .exists(params![
                        b.environment_id,
                        b.instance_id,
                        creation.is_some(),
                        owner,
                        creation.map(|c| &c.registration)
                    ])?
                || tx.execute(
                    "INSERT INTO chat_sessions
                    (id,account_id,environment_id,instance_id,directory,canonical_directory,
                     provider_id,model_id,variant,created_at,updated_at)
                     VALUES(?1,?2,?3,?4,?5,?5,'codex','','',?6,?6) ON CONFLICT DO NOTHING",
                    params![
                        b.session_id,
                        owner,
                        b.environment_id,
                        b.instance_id,
                        b.directory,
                        now
                    ],
                )? != 1
            {
                return Err(StoreError::RequestConflict);
            }
        }
        verify_target(tx, owner, target)?;
        // Replacing a reserved directory must not silently free its path
        // or allow its root session to take on a second ticket.
        if login.is_some() && matches!(change,Change::Start|Change::Create(_)) && tx.prepare(
            "SELECT 1 FROM development_requests WHERE current AND phase != 'Terminated'
               AND (snapshot->>'$.target.binding.directory'=? OR snapshot->>'$.target.binding.session_id'=?)"
        )?.exists(params![target.binding.directory, target.binding.session_id])? {
            return Err(StoreError::RequestConflict);
        }
        let task = match change {
            Change::Start | Change::Create(_) => DevelopmentTask {
                task_id: format!("{:032x}", rand::random::<u128>()),
                attempt_id: format!("{:032x}", rand::random::<u128>()),
                request_id: request.to_owned(),
                target: target.clone(),
                revision: 1,
                phase: if creation.is_some_and(|c| c.batch.is_none()) {
                    Phase::Sent
                } else {
                    Phase::Waiting
                },
                creation: creation.cloned(),
                step: Step::Implement,
                claim: None,
                claim_receipt: None,
                authorization: authorization.cloned(),
                patches: None,
            },
            Change::Claim(old, _, _)
            | Change::Intent(old)
            | Change::Terminate(old)
            | Change::Retry(old) => {
                if current(tx, owner, &old.task_id)?.as_ref() != Some(old) {
                    return Err(StoreError::RequestConflict);
                }
                let mut task = old.advance(target, change)?;
                task.request_id = request.to_owned();
                tx.execute(
                    "UPDATE development_requests SET current=0
                     WHERE account_id=? AND task_id=? AND current",
                    params![owner, old.task_id],
                )?;
                task
            }
        };
        if tx.execute(
            "INSERT INTO development_requests(account_id,request_id,fingerprint,current,snapshot)
             VALUES(?,?,?,1,?) ON CONFLICT DO NOTHING",
            params![owner, request, &fingerprint[..], encode(&task)?],
        )? != 1
        {
            return Err(StoreError::RequestConflict);
        }
        Ok(Recorded {
            task,
            replayed: false,
        })
    }

    /// Only settle the exact operation. The caller must authenticate the
    /// receipt and verify the live authority and generation before success.
    pub fn settle(
        &mut self,
        owner: i64,
        operation: &DevelopmentTask,
        outcome: Outcome,
    ) -> Result<DevelopmentTask, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if operation.creation.is_some() && operation.claim.is_none()
            || operation.phase != Phase::Sent
            || current(&tx, owner, &operation.task_id)?.as_ref() != Some(operation)
        {
            return Err(StoreError::RequestConflict);
        }
        if !matches!(outcome, Outcome::Unknown) {
            verify_target(&tx, owner, &operation.target)?;
        }
        let mut task = operation.clone();
        if let Some(receipt) = task.claim_receipt.as_mut() {
            receipt.ended = Some(crate::auth::now_unix_secs());
        }
        task.phase = match outcome {
            Outcome::Commented(id) => {
                if id == 0 || task.step != Step::Claim(ClaimEffect::Comment) {
                    return Err(StoreError::RequestConflict);
                }
                task.claim_receipt
                    .as_mut()
                    .ok_or(StoreError::RequestConflict)?
                    .comment_id = Some(id);
                Phase::Confirmed
            }
            Outcome::Succeeded if task.step == Step::Claim(ClaimEffect::Comment) => {
                return Err(StoreError::RequestConflict);
            }
            Outcome::Succeeded => Phase::Confirmed,
            Outcome::Failed => Phase::Waiting,
            Outcome::Unknown => Phase::Unknown,
        };
        task.revision += 1;
        tx.execute(
            "UPDATE development_requests SET snapshot=?
             WHERE account_id=? AND request_id=? AND current",
            params![encode(&task)?, owner, task.request_id],
        )?;
        tx.commit()?;
        Ok(task)
    }
}

impl DevelopmentTask {
    fn advance(&self, target: &Target, change: Change<'_>) -> Result<Self, StoreError> {
        if self.creation.is_some() && !matches!(change, Change::Claim(..))
            || self.authorization.is_some()
            || self.target.ticket != target.ticket
            || (!matches!(change, Change::Retry(_)) && self.target != *target)
        {
            return Err(StoreError::RequestConflict);
        }
        let mut task = self.clone();
        task.revision += 1;
        use ClaimEffect::*;
        match (change, self.phase) {
            (Change::Claim(_, plan, effect), phase) => {
                let allowed = match (self.step, phase, effect) {
                    (Step::Implement, Phase::Waiting, Assign) => {
                        self.request_id == plan.bound_request
                            && match &self.creation {
                                None => self.revision == 1,
                                Some(c) => {
                                    matches!(
                                        c.result,
                                        Some(clowder_protocol::WorktreeResult::Created { .. })
                                    ) && c.batch.as_ref().is_some_and(|e| {
                                        e.status == batch::Status::Active && &e.claim == plan
                                    })
                                }
                            }
                    }
                    (Step::Claim(Assign), Phase::Confirmed, AddProgress)
                    | (Step::Claim(AddProgress), Phase::Confirmed, RemoveReady)
                    | (Step::Claim(RemoveReady), Phase::Confirmed, Comment) => {
                        self.claim.as_ref() == Some(plan)
                    }
                    _ => false,
                };
                if !allowed {
                    return Err(StoreError::RequestConflict);
                }
                task.claim = Some(plan.clone());
                task.claim_receipt = Some(ClaimReceipt {
                    started: crate::auth::now_unix_secs(),
                    ended: None,
                    comment_id: None,
                });
                task.step = Step::Claim(effect);
                task.phase = Phase::Sent;
            }
            // No general execution, termination or retry of a sandbox claim.
            _ if self.claim.is_some() => return Err(StoreError::RequestConflict),
            (Change::Intent(_), Phase::Waiting) => task.phase = Phase::Sent,
            (Change::Intent(_), Phase::Confirmed) => {
                task.step = match self.step {
                    Step::Implement => Step::Check,
                    Step::Check => Step::Deliver,
                    Step::Deliver | Step::Commit | Step::Push | Step::Claim(_) => {
                        return Err(StoreError::RequestConflict);
                    }
                };
                task.phase = Phase::Sent;
            }
            (Change::Terminate(_), Phase::Waiting | Phase::Confirmed) => {
                task.phase = Phase::Terminated
            }
            (Change::Retry(_), Phase::Terminated) => {
                task.attempt_id = format!("{:032x}", rand::random::<u128>());
                task.target = target.clone();
                task.step = Step::Implement;
                task.phase = Phase::Waiting;
            }
            _ => return Err(StoreError::RequestConflict),
        }
        Ok(task)
    }
}
