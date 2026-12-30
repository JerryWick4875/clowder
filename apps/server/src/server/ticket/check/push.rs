//! A push uses the same reservation as the local commit but its own one-use
//! approval. A lookup may read the original execution after reconnecting.
use super::*;
use clowder_protocol::{PushAction, PushIntent, PushRequest};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    bound_request: String,
    original: Option<String>,
}

pub(in crate::server::ticket) struct PushPending {
    login: i64,
    task: DevelopmentTask,
    ticket: String,
    intent: PushIntent,
    expires: Instant,
}

impl Trial {
    pub(super) async fn push(
        &self,
        state: &AppState,
        login: i64,
        input: &super::Input,
        task: &DevelopmentTask,
        p: &WorktreePermit,
        push: &Input,
    ) -> Option<Value> {
        let owner = self.registration.account_id;
        let permit = self.registration.candidate_push_v1.as_ref()?;
        let mock = self.registration.claim_sandbox.as_ref()?;
        let tasks = state.store.development_tasks();
        let b = &task.target.binding;
        let generation = b.generation;
        if mock.number != input.number
            || mock.issue_id != task.target.ticket.ticket_id
            || tasks.bound_request(owner, task).ok()? != push.bound_request
        {
            return None;
        }
        let mut response = json!({"request_id":input.request_id,"repo":p.repo,"number":input.number,"task_id":task.task_id,
            "revision":input.revision,"bound_request":push.bound_request,"branch":p.branch,"directory":p.directory,"base":b.base});
        let ready = task.check_ready()
            && self.authority == b.authority_revision
            && state
                .targets
                .daemon_capabilities(&p.environment_id, generation)
                .is_ok_and(|c| c.worktree_inspection && c.candidate_push);
        response["can_run"] = json!(ready);
        let probe = |generation| WorktreeProbe {
            request_id: input.request_id.clone(),
            permit: p.clone(),
            generation,
        };
        if input.action == Action::History {
            let mut history = tasks.pushes(owner, task).ok()?;
            let entry = match &push.original {
                Some(id) => history.iter_mut().find(|e| e.request_id == *id),
                None => history.last_mut(),
            };
            if let Some(entry) = entry
                && entry.intent.permit == *permit
                && let Some(current) = state.presence.current_generation(&p.environment_id)
                && let Ok(reply) = state
                    .targets
                    .candidate_push(PushRequest {
                        probe: probe(current),
                        intent: entry.intent.clone(),
                        action: PushAction::Lookup,
                    })
                    .await
            {
                response["observed"] = json!(reply.observed);
                // Show a recovered receipt without accepting a late frame,
                // settling the unknown operation or granting new authority.
                if entry.phase == "Unknown" && entry.report.is_none() {
                    entry.report = reply.report;
                }
            }
            response["history"] = json!(history);
        } else {
            if !ready
                || push.original.is_some()
                || tasks.by_request(owner, &input.request_id).ok()?.is_some()
            {
                return None;
            }
            let intent = tasks
                .push_intent(owner, task, &input.request_id, permit)
                .ok()?;
            if let Some(key) = &input.confirmation {
                let pending = self.pushes.lock().ok()?.remove(key)?;
                if pending.login != login
                    || pending.task != *task
                    || pending.intent != intent
                    || pending.ticket != self.ticket_digest(task, input.number).await?
                {
                    return None;
                }
                let sent = state.targets.with_generation_current(
                    &p.environment_id,
                    generation,
                    || {
                        if pending.expires <= Instant::now() {
                            return None;
                        }
                        tasks.begin_push(owner, login, task, &intent).ok()
                    },
                )??;
                let request = PushRequest {
                    probe: probe(generation),
                    intent,
                    action: PushAction::Publish,
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let report = state
                        .targets
                        .candidate_push(request)
                        .await
                        .ok()
                        .and_then(|r| r.report);
                    let tasks = state.store.development_tasks();
                    let current = state.targets.with_generation_current(
                        &sent.target.binding.environment_id,
                        generation,
                        || tasks.finish_push(owner, &sent, report.as_ref()),
                    );
                    if !matches!(current, Some(Ok(())))
                        && tasks.finish_push(owner, &sent, None).is_err()
                    {
                        tracing::error!("candidate push needs verification");
                    }
                });
                response["can_run"] = json!(false);
            } else {
                let ticket = self.ticket_digest(task, input.number).await?;
                let reply = state
                    .targets
                    .candidate_push(PushRequest {
                        probe: probe(generation),
                        intent: intent.clone(),
                        action: PushAction::Inspect,
                    })
                    .await
                    .ok()?;
                if reply.observed?.head != intent.expected
                    || reply.report.is_some()
                    || tasks.current(owner, &task.task_id).ok()?? != *task
                {
                    return None;
                }
                let mut pending = self.pushes.lock().ok()?;
                pending.retain(|_, p| p.expires > Instant::now());
                if pending.len() >= 32
                    || pending
                        .values()
                        .any(|p| p.intent.operation_id == input.request_id)
                {
                    return None;
                }
                let key = auth::generate_token();
                response["confirmation"] = json!(key);
                response["intent"] = json!(intent);
                pending.insert(
                    key,
                    PushPending {
                        login,
                        task: task.clone(),
                        ticket,
                        intent,
                        expires: Instant::now() + Duration::from_secs(120),
                    },
                );
            }
            response["history"] = json!(tasks.pushes(owner, task).ok()?);
        }
        state
            .store
            .is_login_session_valid(login, auth::now_unix_secs())
            .ok()?
            .then_some(response)
    }
}
