//! The original binding fixes the parent. Only a verified local receipt can
//! replace the expected tip, even when another project check inspected a commit.
use super::*;
use clowder_protocol::{CommitIntent, CommitRequest, CommitResult, CommitTarget};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    bound_request: String,
    message: Option<String>,
}

pub(in crate::server::ticket) struct CommitPending {
    login: i64,
    task: DevelopmentTask,
    request: CommitRequest,
    ticket: String,
    expires: Instant,
}

impl Trial {
    pub(super) async fn commit(
        &self,
        state: &AppState,
        login: i64,
        input: &super::Input,
        task: &DevelopmentTask,
        p: &WorktreePermit,
        commit: &Input,
    ) -> Option<Value> {
        let owner = self.registration.account_id;
        let permit = self.registration.candidate_commit_v1.as_ref()?;
        let mock = self.registration.claim_sandbox.as_ref()?;
        let tasks = state.store.development_tasks();
        let b = &task.target.binding;
        let generation = b.generation;
        if mock.number != input.number
            || mock.issue_id != task.target.ticket.ticket_id
            || tasks.bound_request(owner, task).ok()? != commit.bound_request
        {
            return None;
        }
        let origin = tasks.by_request(owner, &commit.bound_request).ok()??;
        let base = &origin.target.binding;
        if origin.task_id != task.task_id
            || origin.attempt_id != task.attempt_id
            || origin.revision != 1
            || origin.target.ticket != task.target.ticket
            || base.base != base.head
            || b.base != base.head
            || b.generation != base.generation
        {
            return None;
        }
        let mut response = json!({"request_id":input.request_id,"repo":p.repo,"number":input.number,"task_id":task.task_id,
            "revision":input.revision,"bound_request":commit.bound_request,"branch":p.branch,"directory":p.directory,"base":base.head,"head":b.head});
        let ready = task.check_ready()
            && self.authority == b.authority_revision
            && self.authority == base.authority_revision
            && state
                .targets
                .daemon_capabilities(&p.environment_id, generation)
                .is_ok_and(|c| c.worktree_inspection && c.candidate_commit);
        response["can_run"] = json!(ready);
        if input.action != Action::History {
            let message = commit.message.as_ref()?;
            if !ready
                || !clowder_protocol::valid_commit_subject(message)
                || clowder_github::contains_secret(message)
                || tasks.by_request(owner, &input.request_id).ok()?.is_some()
            {
                return None;
            }
            let history = tasks.commits(owner, task).ok()?;
            let expected = history
                .iter()
                .rev()
                .filter_map(|c| c.report.as_ref())
                .find(|r| r.result == CommitResult::Committed)
                .and_then(|r| r.head.as_ref())
                .unwrap_or(&base.head);
            if &b.head != expected {
                return None;
            }
            let ticket = if task.claim.is_some() {
                self.readback(task).await?;
                task.claim.as_ref()?.digest.clone()
            } else {
                let preview = self
                    .registration
                    .preview(input.number as u64, |path| self.get(path))
                    .await?;
                if preview.ticket["issue_id"].as_str()?.parse::<i64>().ok()? != mock.issue_id
                    || preview.ticket["candidate"] != true
                    || preview.ticket["parent"]["state"] != "open"
                {
                    return None;
                }
                binding::digest(&preview.ticket)
            };
            let target = CommitTarget {
                probe: WorktreeProbe {
                    request_id: input.request_id.clone(),
                    permit: p.clone(),
                    generation,
                },
                permit: permit.clone(),
                head: b.head.clone(),
                base: WorktreeVersion {
                    head: base.head.clone(),
                    tree: base.tree.clone(),
                    manifest: base.manifest.clone(),
                },
            };
            if let Some(key) = &input.confirmation {
                let pending = self.commits.lock().ok()?.remove(key)?;
                let request = pending.request;
                let intent = request.intent.as_ref()?;
                if pending.login != login
                    || pending.task != *task
                    || pending.ticket != ticket
                    || request.target != target
                    || &intent.message != message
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
                        tasks
                            .begin_commit(owner, login, &input.request_id, task, intent)
                            .ok()
                    },
                )??;
                let state = state.clone();
                tokio::spawn(async move {
                    let report = state
                        .targets
                        .candidate_commit(request)
                        .await
                        .ok()
                        .and_then(|r| r.report);
                    let tasks = state.store.development_tasks();
                    let current = state.targets.with_generation_current(
                        &sent.target.binding.environment_id,
                        generation,
                        || tasks.finish_commit(owner, &sent, report.as_ref()),
                    );
                    if !matches!(current, Some(Ok(())))
                        && tasks.finish_commit(owner, &sent, None).is_err()
                    {
                        tracing::error!("candidate commit needs verification");
                    }
                });
                response["can_run"] = json!(false);
            } else {
                let reply = state
                    .targets
                    .candidate_commit(CommitRequest {
                        target: target.clone(),
                        intent: None,
                    })
                    .await
                    .ok()?;
                let intent = CommitIntent {
                    task_id: task.task_id.clone(),
                    attempt_id: task.attempt_id.clone(),
                    revision: task.revision + 1,
                    authority: self.authority,
                    head: b.head.clone(),
                    permit: permit.clone(),
                    plan: reply.preview?,
                    message: message.clone(),
                };
                if tasks.current(owner, &task.task_id).ok()?? != *task
                    || !state
                        .targets
                        .is_generation_current(&p.environment_id, generation)
                {
                    return None;
                }
                let mut previews = self.commits.lock().ok()?;
                previews.retain(|_, v| v.expires > Instant::now());
                if previews.len() >= 32
                    || previews
                        .values()
                        .any(|v| v.request.target.probe.request_id == input.request_id)
                {
                    return None;
                }
                let key = auth::generate_token();
                response["confirmation"] = json!(key);
                response["intent"] = json!(intent);
                previews.insert(
                    key,
                    CommitPending {
                        login,
                        task: task.clone(),
                        ticket,
                        request: CommitRequest {
                            target,
                            intent: Some(intent),
                        },
                        expires: Instant::now() + Duration::from_secs(120),
                    },
                );
            }
        } else if commit.message.is_some() {
            return None;
        }
        if !state
            .store
            .is_login_session_valid(login, auth::now_unix_secs())
            .ok()?
        {
            return None;
        }
        response["history"] = json!(tasks.commits(owner, task).ok()?);
        Some(response)
    }
}
