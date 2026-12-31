//! Only an explicit confirmation can reserve and dispatch. A later browser
//! request may inspect the original journal and target, never repeat the write.
use super::*;
use crate::db::development::Creation;
use clowder_protocol::{
    WorktreeAction, WorktreeIntent, WorktreeRequest, WorktreeResult, WorktreeVersion,
};

impl Trial {
    pub(super) fn creation_registration(&self) -> Option<String> {
        let m = self.registration.claim_sandbox.as_ref()?;
        Some(digest(&json!([
            self.registration.binding.as_ref()?,
            self.registration.task_worktree_v1.as_ref()?,
            m.actor,
            m.actor_id,
            self.registration.installation_id
        ])))
    }

    pub(super) async fn inspect_creation(
        &self,
        state: &AppState,
        probe: WorktreeProbe,
        number: i64,
    ) -> Option<WorktreeVersion> {
        let p = &probe.permit;
        let paired = state
            .store
            .find_directory_for_account(&p.environment_id, self.registration.account_id)
            .ok()??;
        if paired.identity_status.as_deref() != Some("active")
            || paired.system_account != p.system_account
        {
            return None;
        }
        let grant = self.registration.task_worktree_v1.as_ref()?;
        let reply = state
            .targets
            .task_worktree(WorktreeRequest {
                probe,
                grant: grant.clone(),
                number,
                action: WorktreeAction::Inspect,
                intent: None,
            })
            .await?;
        reply
            .preview
            .filter(|v| v.valid() && v.head == grant.base && reply.result.is_none())
    }

    pub(super) async fn create_worktree(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
        prior: &Confirmation,
    ) -> Option<Response> {
        let owner = self.registration.account_id;
        let approval = Creation {
            batch: None,
            login,
            registration: self.creation_registration()?,
            digest: prior.digest.clone(),
            confirmation_hash: digest(&json!(input.confirmation.as_ref()?)),
            result: None,
        };
        let b = &prior.target.binding;
        let saved =
            state
                .targets
                .with_generation_current(&b.environment_id, b.generation, || {
                    if prior.expires <= Instant::now() {
                        return None;
                    }
                    state
                        .store
                        .development_tasks()
                        .begin_creation(owner, &input.request_id, &prior.target, &approval)
                        .ok()
                })??;
        let action = if saved.replayed {
            WorktreeAction::Lookup
        } else {
            WorktreeAction::Create
        };
        self.creation_result(state, login, input, saved.task, action)
            .await
    }

    pub(super) async fn lookup_creation(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
        task: DevelopmentTask,
    ) -> Option<Response> {
        let c = task.creation.as_ref()?;
        if c.batch.is_some()
            || task.target.ticket.number != input.number
            || c.registration != self.creation_registration()?
            || input.action == Action::CreateWorktree
                && (login != c.login
                    || input.ticket_digest.as_ref()? != &c.digest
                    || digest(&json!(input.confirmation.as_ref()?)) != c.confirmation_hash)
        {
            return None;
        }
        self.creation_result(state, login, input, task, WorktreeAction::Lookup)
            .await
    }

    async fn creation_result(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
        task: DevelopmentTask,
        action: WorktreeAction,
    ) -> Option<Response> {
        let (task, verified, observed) = self.worktree_result(state, login, task, action).await?;
        let p = self.registration.binding.as_ref()?;
        let mut response = input.view(&task.target.binding);
        response["source"] = json!({"directory":p.directory,"branch":p.branch});
        response["task_id"] = json!(task.task_id);
        response["attempt_id"] = json!(task.attempt_id);
        response["bound_request"] = json!(task.request_id);
        response["needs_review"] = json!(!verified);
        if let Some(observed) = observed {
            response["observed"] = json!(observed);
        }
        response["creation"] = json!(match task.creation.as_ref()?.result {
            Some(WorktreeResult::Created { .. }) if verified => "created",
            Some(WorktreeResult::Conflict) => "conflict",
            Some(WorktreeResult::Partial) => "partial",
            _ => "unknown",
        });
        Some(Json(response).into_response())
    }

    pub(super) fn creation_request(
        &self,
        task: &DevelopmentTask,
        generation: u64,
        action: WorktreeAction,
    ) -> Option<WorktreeRequest> {
        let b = &task.target.binding;
        let mut permit = self.registration.binding.clone()?;
        permit.session_id.clone_from(&b.session_id);
        let probe = WorktreeProbe {
            request_id: auth::generate_token(),
            generation,
            permit,
        };
        let intent = WorktreeIntent {
            operation_id: task.request_id.clone(),
            task_id: task.task_id.clone(),
            attempt_id: task.attempt_id.clone(),
            generation: b.generation,
            authority: b.authority_revision,
            base: WorktreeVersion {
                head: b.base.clone(),
                tree: b.tree.clone(),
                manifest: b.manifest.clone(),
            },
        };
        Some(WorktreeRequest {
            probe,
            grant: self.registration.task_worktree_v1.clone()?,
            number: task.target.ticket.number,
            action,
            intent: Some(intent),
        })
    }

    pub(super) async fn worktree_result(
        &self,
        state: &AppState,
        login: i64,
        mut task: DevelopmentTask,
        action: WorktreeAction,
    ) -> Option<(
        DevelopmentTask,
        bool,
        Option<clowder_protocol::WorktreeObservation>,
    )> {
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let p = self.registration.binding.as_ref()?;
        let b = &task.target.binding;
        let mut bound = p.clone();
        bound.session_id.clone_from(&b.session_id);
        bound.directory.clone_from(&b.directory);
        let current = state.presence.current_generation(&b.environment_id);
        let mut verified = false;
        let mut observed = None;
        if let Some(generation) = current
            && tasks.check_root(owner, &bound).is_ok()
            && (action == WorktreeAction::Lookup
                || generation == b.generation && b.authority_revision == self.authority)
        {
            let result = state
                .targets
                .task_worktree(self.creation_request(&task, generation, action)?)
                .await
                .filter(|r| r.preview.is_none())
                .and_then(|r| {
                    if r.result == Some(WorktreeResult::Partial) {
                        observed = r.observed
                    }
                    r.result
                });
            if let Some(Some(checked)) =
                state
                    .targets
                    .with_generation_current(&b.environment_id, generation, || {
                        if matches!(task.phase, Phase::Sent | Phase::Unknown) {
                            tasks.finish_creation(owner, login, &task, result).ok()
                        } else {
                            (task.creation.as_ref()?.result == result
                                && tasks.check_root(owner, &bound).is_ok())
                            .then(|| task.clone())
                        }
                    })
            {
                verified = matches!(result, Some(WorktreeResult::Created { .. }))
                    && checked.phase == Phase::Waiting;
                task = checked;
            }
        }
        if !state
            .store
            .is_login_session_valid(login, auth::now_unix_secs())
            .ok()?
        {
            return None;
        }
        Some((task, verified, observed))
    }
}
