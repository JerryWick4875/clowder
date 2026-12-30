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
        if let Some(command) = &input.patch {
            let result = self.dispatch(state, login, task, command).await?;
            if !state
                .store
                .is_login_session_valid(login, auth::now_unix_secs())
                .ok()?
            {
                return None;
            }
            return Some(input.authorized(
                &result,
                &stored.scope,
                matches!(result.phase, Phase::Unknown | Phase::Sent),
                true,
            ));
        }
        let mut permit = p.clone();
        permit.session_id.clone_from(&b.session_id);
        let original_grant = stored.login == login
            && task.phase == Phase::Waiting
            && (task.revision == 1 || task.patches.is_some());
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
        let active = self.supports_patch(state, &task.target) && stored.login == login;
        Some(input.authorized(
            task,
            &stored.scope,
            !(current || active && task.phase == Phase::Confirmed),
            active
                || (stored.login == login
                    && self.registration.development_patch_v1
                    && task.patches.is_some()),
        ))
    }
}

impl Input {
    pub(super) fn authorized(
        &self,
        task: &DevelopmentTask,
        scope: &DevelopmentScope,
        review: bool,
        active: bool,
    ) -> Response {
        let mut value = self.view(&task.target.binding);
        value["task_id"] = json!(task.task_id);
        value["attempt_id"] = json!(task.attempt_id);
        value["bound_request"] = json!(task.request_id);
        value["development_v1"] = json!(scope);
        value["needs_review"] = json!(review);
        if active {
            let run = task.patches.as_ref();
            value["patches"] = json!({"revision":task.revision,"phase":task.phase,
                "pending":run.and_then(|p|p.pending.as_ref()).filter(|_|!review),
                "receipts":run.map_or(&[][..],|p|p.receipts.as_slice()),
                "test_exit":run.and_then(|p|p.test_exit)});
        }
        ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response()
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Command {
    task_id: String,
    attempt_id: String,
    revision: u64,
    pub(super) answer: Option<clowder_protocol::PatchAnswer>,
}

impl Trial {
    pub(super) fn supports_patch(&self, state: &AppState, target: &Target) -> bool {
        let b = &target.binding;
        self.registration.development_patch_v1
            && self.registration.claim_sandbox.as_ref().is_some_and(|m| {
                m.number == target.ticket.number && m.issue_id == target.ticket.ticket_id
            })
            && b.authority_revision == self.authority
            && state
                .targets
                .daemon_capabilities(&b.environment_id, b.generation)
                .is_ok_and(|caps| caps.development && caps.patch)
    }

    pub(super) fn patch_inbox(&self, state: &AppState, login: i64) -> Option<Response> {
        let task = state
            .store
            .development_tasks()
            .pending_patch(
                self.registration.account_id,
                login,
                self.registration.binding.as_ref()?,
            )
            .ok()?;
        let pending = task
            .filter(|t| self.supports_patch(state, &t.target))
            .map(|t| json!({"number":t.target.ticket.number,"original":t.request_id}));
        Some(
            (
                [(header::CACHE_CONTROL, "no-store")],
                Json(json!({"pending":pending})),
            )
                .into_response(),
        )
    }

    async fn dispatch(
        &self,
        state: &AppState,
        login: i64,
        task: &DevelopmentTask,
        command: &Command,
    ) -> Option<DevelopmentTask> {
        let owner = self.registration.account_id;
        let stored = task.authorization.as_ref()?;
        let b = &task.target.binding;
        if stored.login != login
            || !self.supports_patch(state, &task.target)
            || command.task_id != task.task_id
            || command.attempt_id != task.attempt_id
            || stored.scope != *self.registration.development_v1.as_ref()?
        {
            return None;
        }
        // The operation key is (grant, revision). A matching replay can
        // inspect history only, even while a later prompt is pending.
        if command.revision != task.revision {
            let history = task.patches.as_ref()?;
            let matches = match &command.answer {
                None => command.revision == 1,
                Some(a) => {
                    history
                        .receipts
                        .iter()
                        .enumerate()
                        .any(|(i, r)| r.answer == *a && command.revision == 3 + 2 * i as u64)
                        || history.answer.as_ref() == Some(a)
                            && command.revision == task.revision - 1
                }
            };
            return matches.then(|| task.clone());
        }
        let mut permit = self.registration.binding.clone()?;
        permit.session_id.clone_from(&b.session_id);
        let probe = WorktreeProbe {
            permit,
            generation: b.generation,
            request_id: auth::generate_token(),
        };
        let request = clowder_protocol::PatchRequest {
            target: DevelopmentProbe {
                probe,
                scope: stored.scope.clone(),
                authority: self.authority,
            },
            base: WorktreeVersion {
                head: b.head.clone(),
                tree: b.tree.clone(),
                manifest: b.manifest.clone(),
            },
            task_id: task.task_id.clone(),
            attempt_id: task.attempt_id.clone(),
            revision: task.revision + 1,
            answer: command.answer.clone(),
        };
        let sent =
            state
                .targets
                .with_generation_current(&b.environment_id, b.generation, || {
                    state
                        .store
                        .development_tasks()
                        .begin_patch(owner, login, task, command.answer.as_ref())
                        .ok()
                })??;
        // Keep observing after a browser disconnect. No dropped HTTP future
        // may silently cancel settlement while Codex still holds the item.
        let state = state.clone();
        tokio::spawn(async move {
            let progress = state.targets.run_patch(request).await;
            let tasks = state.store.development_tasks();
            let b = &sent.target.binding;
            if let Some(result) = progress
                && let Some(Ok(updated)) =
                    state
                        .targets
                        .with_generation_current(&b.environment_id, b.generation, || {
                            tasks.finish_patch(owner, &sent, Some(result))
                        })
            {
                return Some(updated);
            }
            tasks.finish_patch(owner, &sent, None).ok()
        })
        .await
        .ok()?
    }
}
