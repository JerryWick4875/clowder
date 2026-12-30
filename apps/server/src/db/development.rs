//! Internal arbitration on an isolated Server snapshot. No product entry point.
use std::{fs::File, path::Path};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::{Store, StoreError, migration::verify_copy};

#[cfg(test)]
mod tests;

// A rehearsal copy must never pass the ordinary Server's version check.
const COPY_VERSION: i64 = -548;

const SCHEMA: &str = "
CREATE TABLE development_requests (
    account_id INTEGER NOT NULL REFERENCES accounts(id),
    request_id TEXT NOT NULL,
    fingerprint BLOB NOT NULL,
    current INTEGER NOT NULL CHECK(current IN (0,1)),
    snapshot TEXT NOT NULL CHECK(json_valid(snapshot)),
    task_id TEXT AS (snapshot ->> '$.task_id') NOT NULL,
    phase TEXT AS (snapshot ->> '$.phase') NOT NULL,
    PRIMARY KEY (account_id, request_id)
) STRICT;
CREATE UNIQUE INDEX current_task ON development_requests(task_id) WHERE current;
CREATE UNIQUE INDEX current_ticket ON development_requests(
    account_id, snapshot ->> '$.target.ticket.host', snapshot ->> '$.target.ticket.repository_id',
    snapshot ->> '$.target.ticket.number'
) WHERE current;
CREATE UNIQUE INDEX active_worktree ON development_requests(snapshot ->> '$.target.binding.worktree')
    WHERE current AND phase != 'Terminated';
CREATE UNIQUE INDEX active_branch ON development_requests(
    snapshot ->> '$.target.binding.common_dir', snapshot ->> '$.target.binding.branch'
) WHERE current AND phase != 'Terminated';";

/// Build a new private candidate directory from a stopped, read-only v11 backup.
pub fn prepare_copy(snapshot: &Path, output: &Path) -> Result<(), &'static str> {
    publish(
        clowder_offline::snapshot_file(snapshot, "clowder.db")?,
        output,
    )
}

fn publish(source: File, output: &Path) -> Result<(), &'static str> {
    clowder_offline::publish_snapshot(source, output, "clowder.db", |path| {
        upgrade(path).map_err(|_| clowder_offline::STRUCTURE)
    })
}

fn reference() -> Result<Connection, StoreError> {
    let db = Connection::open_in_memory()?;
    Store::create_v8_tables(&db)?;
    db.execute_batch(super::SESSION_ORGANIZATION_SQL)?;
    db.execute_batch(super::BOT_REMINDERS_SQL)?;
    db.execute_batch(super::BOT_MEMORY_SQL)?;
    Ok(db)
}

fn upgrade(path: &Path) -> Result<(), StoreError> {
    let mut db = Store::connect(path, false)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    Store::check_serve_connection(&tx)?;
    let expected = reference()?;
    verify_copy(&tx, &expected)?;
    tx.execute_batch(SCHEMA)?;
    tx.pragma_update(None, "user_version", COPY_VERSION)?;
    expected.execute_batch(SCHEMA)?;
    verify_copy(&tx, &expected)?;
    tx.commit()?;
    Ok(())
}

/// A single arbitration connection to a validated, private candidate copy.
pub struct DevelopmentTasks(Connection);

impl DevelopmentTasks {
    /// Run once at service startup, before accepting any new intents.
    pub fn restart(path: &Path) -> Result<Self, StoreError> {
        Store::check_regular_file(path, true)?;
        Store::reject_wal_mode(path)?;
        if Store::schema_version(&Store::connect_immutable(path)?)? != COPY_VERSION {
            return Err(StoreError::InvalidSchema);
        }
        let mut db = Store::connect(path, false)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let expected = reference()?;
        expected.execute_batch(SCHEMA)?;
        if Store::schema_version(&tx)? != COPY_VERSION {
            return Err(StoreError::InvalidSchema);
        }
        verify_copy(&tx, &expected)?;
        // An in-flight operation may already have taken effect. Keep the
        // reservation and fence every receipt from the previous process.
        tx.execute(
            "UPDATE development_requests SET snapshot = json_set(snapshot,
            '$.phase', 'Unknown', '$.revision', (snapshot ->> '$.revision') + 1)
            WHERE current AND phase='Sent'",
            [],
        )?;
        tx.commit()?;
        Ok(Self(db))
    }

    pub fn by_request(
        &self,
        owner: i64,
        request: &str,
    ) -> Result<Option<DevelopmentTask>, StoreError> {
        Ok(by_request(&self.0, owner, request)?.map(|(_, task)| task))
    }

    pub fn current(&self, owner: i64, task: &str) -> Result<Option<DevelopmentTask>, StoreError> {
        current(&self.0, owner, task)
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
    Implement,
    Check,
    Deliver,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    User,
    Executor,
    Server,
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
}

impl DevelopmentTask {
    pub fn next(&self) -> Option<Next> {
        match self.phase {
            Phase::Waiting | Phase::Unknown => Some(Next::User),
            Phase::Sent => Some(Next::Executor),
            Phase::Confirmed => Some(Next::Server),
            Phase::Terminated => None,
        }
    }
}

pub enum Outcome {
    Succeeded,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Serialize)]
pub enum Change<'a> {
    Start,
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

    let mut root = db.prepare(
        "SELECT 1 FROM chat_sessions s
           JOIN environment_identities e ON s.environment_id=e.environment_id
           JOIN pairing_invitations p ON p.environment_id=e.environment_id
           WHERE s.id=? AND s.account_id=? AND s.environment_id=? AND s.instance_id=? AND s.canonical_directory=?
             AND e.system_account=? AND e.status='active'
             AND p.created_by_account_id=s.account_id AND p.status='consumed'
             AND NOT EXISTS(SELECT 1 FROM delegations WHERE reserved_child_session_id=s.id)",
    )?;
    if !root.exists(params![
        b.session_id,
        owner,
        b.environment_id,
        b.instance_id,
        b.directory,
        b.system_account
    ])? {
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

impl DevelopmentTasks {
    /// The caller supplies the current verified target, never client-provided
    /// authority. A successful replay conveys no new right to execute.
    pub fn record(
        &mut self,
        owner: i64,
        request: &str,
        target: &Target,
        change: Change<'_>,
    ) -> Result<Recorded, StoreError> {
        use sha2::{Digest, Sha256};
        if request.trim().is_empty() || request.contains('\0') {
            return Err(StoreError::RequestConflict);
        }
        let fingerprint = Sha256::digest(encode((target, &change))?);
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some((stored, task)) = by_request(&tx, owner, request)? {
            if stored != fingerprint[..] {
                return Err(StoreError::IdempotencyConflict);
            }
            return Ok(Recorded {
                task,
                replayed: true,
            });
        }
        verify_target(&tx, owner, target)?;
        let task = match change {
            Change::Start => DevelopmentTask {
                task_id: format!("{:032x}", rand::random::<u128>()),
                attempt_id: format!("{:032x}", rand::random::<u128>()),
                request_id: request.to_owned(),
                target: target.clone(),
                revision: 1,
                phase: Phase::Waiting,
                step: Step::Implement,
            },
            Change::Intent(old) | Change::Terminate(old) | Change::Retry(old) => {
                if current(&tx, owner, &old.task_id)?.as_ref() != Some(old) {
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
        tx.commit()?;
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
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if operation.phase != Phase::Sent
            || current(&tx, owner, &operation.task_id)?.as_ref() != Some(operation)
        {
            return Err(StoreError::RequestConflict);
        }
        if !matches!(outcome, Outcome::Unknown) {
            verify_target(&tx, owner, &operation.target)?;
        }
        let mut task = operation.clone();
        task.phase = match outcome {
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
        if self.target.ticket != target.ticket
            || (!matches!(change, Change::Retry(_)) && self.target != *target)
        {
            return Err(StoreError::RequestConflict);
        }
        let mut task = self.clone();
        task.revision += 1;
        match (change, self.phase) {
            (Change::Intent(_), Phase::Waiting) => task.phase = Phase::Sent,
            (Change::Intent(_), Phase::Confirmed) => {
                task.step = match self.step {
                    Step::Implement => Step::Check,
                    Step::Check => Step::Deliver,
                    Step::Deliver => return Err(StoreError::RequestConflict),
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
