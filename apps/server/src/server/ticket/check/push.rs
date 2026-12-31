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
        self: &Arc<Self>,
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
        let mut recovered = None;
        if input.action == Action::Cancel {
            if push.original.is_some() {
                return None;
            }
            response["cancellation"] = json!(
                tasks
                    .cancel_resource(owner, login, task, &input.request_id, CancelTarget::Push)
                    .ok()?
            );
        } else if input.action == Action::History {
            let history = tasks.pushes(owner, task).ok()?;
            let entry = match &push.original {
                Some(id) => history.iter().find(|e| e.request_id == *id),
                None => history.last(),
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
                if entry.phase == "Unknown"
                    && entry.request_id == task.request_id
                    && let Some(report) = reply.report
                {
                    if let Some(observed) = reply.observed.as_ref()
                        && (report.result != clowder_protocol::PushResult::Unknown
                            || same_version(state, p, current, &entry.intent.version).await)
                    {
                        let _ = state.targets.with_generation_current(
                            &p.environment_id,
                            current,
                            || {
                                tasks.confirm_resource_end(
                                    owner,
                                    login,
                                    task,
                                    ResourceReceipt::Push(&report, observed),
                                )
                            },
                        );
                    }
                    recovered = Some(report);
                }
            }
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
                let trial = self.clone();
                tokio::spawn(async move {
                    let verify = async {
                        if trial
                            .ticket_digest(&sent, sent.target.ticket.number)
                            .await?
                            != pending.ticket
                        {
                            return None;
                        }
                        let mut inspect = request.clone();
                        inspect.action = PushAction::Inspect;
                        let reply = state.targets.candidate_push(inspect).await.ok()?;
                        (reply.observed?.head == request.intent.expected && reply.report.is_none())
                            .then_some(())
                    };
                    if !trial
                        .acquire(&state, login, &sent, &sent.request_id, None, verify)
                        .await
                    {
                        return;
                    }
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
        }
        let (mut history, resource) = tasks.push_snapshot(owner, task).ok()?;
        if let Some(report) = recovered
            && let Some(entry) = history.iter_mut().find(|e| e.request_id == task.request_id)
            && entry.report.is_none()
        {
            entry.report = Some(report);
        }
        response["history"] = json!(history);
        response["resource"] = resource;
        state
            .store
            .is_login_session_valid(login, auth::now_unix_secs())
            .ok()?
            .then_some(response)
    }
}
