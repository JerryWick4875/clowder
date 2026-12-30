//! One task revision and one original permission per action. No chat API can
//! supply these decisions. Only the transaction winning the CAS may dispatch.
use super::*;
use crate::auth::now_unix_secs;
use crate::db::ClaimInteractionResult;
use clowder_protocol::{
    FilePatch, InteractionDecision, PatchAnswer, PatchProgress, PatchReceipt, is_valid_sha256_hex,
};
use rusqlite::Transaction;

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Patches {
    pub pending: Option<FilePatch>,
    pub answer: Option<PatchAnswer>,
    pub receipts: Vec<PatchReceipt>,
    pub test_exit: Option<i32>,
}

fn permission(task: &DevelopmentTask, patch: &FilePatch) -> Result<String, StoreError> {
    let directory = &task.target.binding.directory;
    encode(clowder_protocol::ChatEventData::Permission {
        permission_id: patch.item.clone(),
        action: "file_change".into(),
        resources: vec![clowder_protocol::PermissionResource {
            raw: patch.path.clone(),
            resolved: Some(format!("{directory}/{}", patch.path)),
            outside_workspace: Some(false),
        }],
        message: None,
        source_tool: None,
        working_directory: directory.clone(),
        options: vec!["once".into(), "reject".into()],
    })
}

fn conflict<T>() -> Result<T, StoreError> {
    Err(StoreError::RequestConflict)
}

fn verify(
    tx: &Transaction<'_>,
    owner: i64,
    login: i64,
    task: &DevelopmentTask,
) -> Result<(), StoreError> {
    if task.authorization.as_ref().is_none_or(|a| a.login != login)
        || !tx
            .prepare("SELECT 1 FROM login_sessions WHERE id=? AND account_id=? AND expires_at>?")?
            .exists(params![login, owner, now_unix_secs()])?
        || current(tx, owner, &task.task_id)?.as_ref() != Some(task)
    {
        return conflict();
    }
    verify_target(tx, owner, &task.target)
}

fn save(
    tx: Transaction<'_>,
    owner: i64,
    mut task: DevelopmentTask,
) -> Result<DevelopmentTask, StoreError> {
    task.revision += 1;
    if tx.execute("UPDATE development_requests SET snapshot=? WHERE account_id=? AND request_id=? AND current",
        params![encode(&task)?,owner,task.request_id])?!=1 { return conflict(); }
    tx.commit()?;
    Ok(task)
}

impl DevelopmentTasks<'_> {
    pub(crate) fn begin_patch(
        &self,
        owner: i64,
        login: i64,
        old: &DevelopmentTask,
        answer: Option<&PatchAnswer>,
    ) -> Result<DevelopmentTask, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        verify(&tx, owner, login, old)?;
        if old.phase != Phase::Waiting {
            return conflict();
        }
        let mut task = old.clone();
        let session = &old.target.binding.session_id;
        if let Some(answer) = answer {
            let Some(run) = task.patches.as_mut() else {
                return conflict();
            };
            if !matches!(
                answer.decision,
                InteractionDecision::Once | InteractionDecision::Reject
            ) || run.pending.as_ref() != Some(&answer.patch)
                || run.answer.is_some()
            {
                return conflict();
            }
            let id = format!("permission:{}", answer.patch.item);
            let row = Store::read_interaction_for_account(&tx, session, &id, owner)?
                .ok_or(StoreError::RequestConflict)?;
            if row.request_id != *session
                || row.connection_generation != old.target.binding.generation
                || row.item_id != answer.patch.item
                || row.kind != "permission"
                || row.spec_json != permission(old, &answer.patch)?
                || !matches!(
                    Store::claim_chat_interaction_tx(
                        &tx,
                        &row,
                        owner,
                        answer.decision.as_str(),
                        None,
                        None,
                        now_unix_secs()
                    )?,
                    ClaimInteractionResult::Claimed(..)
                )
            {
                return conflict();
            }
            run.answer = Some(answer.clone());
        } else if old.revision == 1 && old.patches.is_none() {
            // The reserved session ID is also this isolated turn's request ID.
            tx.execute("INSERT INTO chat_requests
              (request_id,session_id,account_id,environment_id,instance_id,directory,canonical_directory,
               provider_id,model_id,variant,text,references_json,state,attempt_id,created_at,updated_at)
              SELECT id,id,account_id,environment_id,instance_id,directory,canonical_directory,provider_id,model_id,
                variant,'','[]','accepted',?1,?2,?2 FROM chat_sessions WHERE id=?3 AND account_id=?4",
                params![task.attempt_id,now_unix_secs(),session,owner])?;
            task.patches = Some(Patches::default());
        } else {
            return conflict();
        }
        task.phase = Phase::Sent;
        save(tx, owner, task)
    }

    pub(crate) fn finish_patch(
        &self,
        owner: i64,
        old: &DevelopmentTask,
        progress: Option<PatchProgress>,
    ) -> Result<DevelopmentTask, StoreError> {
        let mut db = self.connection();
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut task = old.clone();
        let b = &old.target.binding;
        let session = &b.session_id;
        let Some(run) = task.patches.as_mut() else {
            return conflict();
        };
        let Some(auth) = &old.authorization else {
            return conflict();
        };
        if old.phase != Phase::Sent || current(&tx, owner, &task.task_id)?.as_ref() != Some(old) {
            return conflict();
        }
        let now = now_unix_secs();
        if let Some(progress) = progress {
            verify(&tx, owner, auth.login, old)?;
            if progress.receipt.as_ref().map(|r| &r.answer) != run.answer.as_ref() {
                return conflict();
            }
            if let Some(receipt) = progress.receipt {
                let answer = &receipt.answer;
                let (expected, status) = if answer.decision == InteractionDecision::Once {
                    (&answer.patch.after, "completed")
                } else {
                    (&answer.patch.before, "declined")
                };
                if receipt.native_status != status
                    || receipt.started == 0
                    || receipt.ended < receipt.started
                    || &receipt.readback != expected
                {
                    return conflict();
                }
                run.receipts.push(receipt);
            }
            task.phase = Phase::Confirmed;
            if let Some(patch) = &progress.pending {
                if run.receipts.len() >= 16
                    || patch.item.len() != 32
                    || !patch.item.bytes().all(|c| c.is_ascii_hexdigit())
                    || !auth.scope.files.contains(&patch.path)
                    || patch.diff.len() > clowder_protocol::MAX_PATCH_DIFF_BYTES
                    || !patch.diff.starts_with("@@ -")
                    || !patch.diff.ends_with('\n')
                    || patch
                        .diff
                        .chars()
                        .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
                    || clowder_github::contains_secret(&patch.diff)
                    || !is_valid_sha256_hex(&patch.before)
                    || !is_valid_sha256_hex(&patch.after)
                    || patch.before == patch.after
                    || run
                        .receipts
                        .iter()
                        .rev()
                        .find(|r| r.answer.patch.path == patch.path)
                        .is_some_and(|r| r.readback != patch.before)
                {
                    return conflict();
                }
                let id = format!("permission:{}", patch.item);
                let spec = permission(old, patch)?;
                tx.execute("INSERT INTO chat_interactions
                (session_id,interaction_id,request_id,environment_id,connection_generation,kind,item_id,state,spec_json,created_at,updated_at)
                VALUES (?1,?2,?1,?3,?4,'permission',?5,'pending',?6,?7,?7)",
                    params![session,id,b.environment_id,b.generation as i64,patch.item,spec,now])?;
                Store::append_event_tx(&tx, session, session, "permission", &spec, now)?;
                task.phase = Phase::Waiting;
            }
            run.pending = progress.pending;
            run.test_exit = progress.test_exit;
        } else {
            task.phase = Phase::Unknown;
        }
        if let Some(answer) = run.answer.take() {
            let id = format!("permission:{}", answer.patch.item);
            let row = Store::read_interaction_for_account(&tx, session, &id, owner)?
                .ok_or(StoreError::RequestConflict)?;
            let state = if task.phase == Phase::Unknown {
                "uncertain"
            } else {
                "applied"
            };
            if row.decision.as_deref() != Some(answer.decision.as_str())
                || row.connection_generation != b.generation
                || Store::settle_chat_interaction_tx(&tx, &row, owner, state, state, now)?.is_none()
            {
                return conflict();
            }
        }
        if task.phase == Phase::Confirmed {
            let terminal = clowder_protocol::ChatEventData::Terminal {
                status: "succeeded".into(),
                error: None,
            };
            Store::append_event_tx(&tx, session, session, "terminal", &encode(terminal)?, now)?;
        }
        save(tx, owner, task)
    }
}

impl DevelopmentTasks<'_> {
    pub(crate) fn pending_patch(
        &self,
        owner: i64,
        login: i64,
        permit: &clowder_protocol::WorktreePermit,
    ) -> Result<Option<DevelopmentTask>, StoreError> {
        let db = self.connection();
        db.query_row("SELECT d.snapshot FROM development_requests d
            JOIN chat_interactions i ON i.session_id=d.snapshot->>'$.target.binding.session_id'
              AND i.item_id=d.snapshot->>'$.patches.pending.item' AND i.state='pending'
            JOIN login_sessions l ON l.id=d.snapshot->>'$.authorization.login' AND l.account_id=d.account_id
            WHERE d.current AND d.phase='Waiting' AND d.account_id=? AND l.id=? AND l.expires_at>?
                AND d.snapshot->>'$.target.binding.directory'=? AND d.snapshot->>'$.target.ticket.repository_id'=?",
            params![owner,login,now_unix_secs(),permit.directory,permit.repo_id],|r|r.get::<_,String>(0)
        ).optional()?.as_deref().map(decode).transpose()
    }
}
