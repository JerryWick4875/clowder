//! Historical readback can never grant authority to a new login or connection.
use super::*;
use clowder_protocol::{DevelopmentProbe, DevelopmentScope, WorktreeVersion};

impl Trial {
    pub(super) async fn inspect_scope(
        &self,
        state: &AppState,
        probe: WorktreeProbe,
        scope: &DevelopmentScope,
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
        state
            .targets
            .inspect_development(DevelopmentProbe {
                probe,
                authority: self.authority,
                scope: scope.clone(),
            })
            .await
            .ok()
    }

    pub(super) async fn lookup_development(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
        task: &DevelopmentTask,
    ) -> Option<Response> {
        let p = self.registration.binding.as_ref()?;
        let stored = task.authorization.as_ref()?;
        let b = &task.target.binding;
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        if task.target.ticket.number != input.number
            || task.target.ticket.repository_id != p.repo_id
            || b.environment_id != p.environment_id
            || b.system_account != p.system_account
            || b.instance_id != p.instance_id
            || b.directory != p.directory
            || b.branch != p.branch
            || (input.action == Action::AuthorizeDevelopment
                && (stored.login != login
                    || input.ticket_digest.as_ref()? != &stored.digest
                    || input.development_v1.as_ref()? != &stored.scope
                    || digest(&json!(input.confirmation.as_ref()?)) != stored.confirmation_hash))
        {
            return None;
        }
        let mut permit = p.clone();
        permit.session_id.clone_from(&b.session_id);
        let original_grant =
            stored.login == login && task.phase == Phase::Waiting && task.revision == 1;
        let current = original_grant
            && stored.scope == *self.registration.development_v1.as_ref()?
            && b.authority_revision == self.authority
            && tasks.check_root(owner, &permit).is_ok()
            && self
                .inspect_scope(
                    state,
                    WorktreeProbe {
                        request_id: auth::generate_token(),
                        generation: b.generation,
                        permit,
                    },
                    &stored.scope,
                )
                .await
                .is_some_and(|v| v.head == b.head && v.tree == b.tree && v.manifest == b.manifest)
            && state
                .targets
                .is_generation_current(&b.environment_id, b.generation)
            && tasks.current(owner, &task.task_id).ok()?.as_ref() == Some(task);
        if !state
            .store
            .is_login_session_valid(login, auth::now_unix_secs())
            .ok()?
        {
            return None;
        }
        if original_grant && !current {
            tasks
                .require_authorization_review(owner, login, task)
                .ok()?;
        }
        Some(input.authorized(task, &stored.scope, !current))
    }
}

impl Input {
    pub(super) fn authorized(
        &self,
        task: &DevelopmentTask,
        scope: &DevelopmentScope,
        review: bool,
    ) -> Response {
        let mut value = self.view(&task.target.binding);
        value["task_id"] = json!(task.task_id);
        value["attempt_id"] = json!(task.attempt_id);
        value["bound_request"] = json!(task.request_id);
        value["development_v1"] = json!(scope);
        value["needs_review"] = json!(review);
        ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
    }
}
