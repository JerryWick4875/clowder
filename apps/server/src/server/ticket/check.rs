//! One short-lived Web confirmation per inspected candidate. HTTP disconnects
//! cannot cancel the observer or reissue an ambiguous operation.
use super::*;
mod acceptance;
mod commit;
mod draft;
mod handoff;
mod publication;
mod push;
mod ready;
mod review;
pub(super) mod spec;
mod squash;
mod verdict;
use crate::db::development::{CancelTarget, DevelopmentTask, ResourceReceipt};
use clowder_protocol::{
    PROJECT_CHECK, ProjectCheck, WorktreePermit, WorktreeProbe, WorktreeVersion,
};
pub(super) use commit::CommitPending;
pub(super) use draft::DraftPending;
pub(super) use push::PushPending;
use std::time::Instant;

#[derive(serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Action {
    Inspect,
    Confirm,
    History,
    Cancel,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::server) struct Input {
    action: Action,
    request_id: String,
    repo: String,
    number: i64,
    revision: String,
    task_id: String,
    confirmation: Option<String>,
    commit: Option<commit::Input>,
    push: Option<push::Input>,
    draft: Option<draft::Input>,
    handoff: Option<handoff::Input>,
    publication: Option<publication::Input>,
    review: Option<review::Input>,
}

pub(super) struct Pending {
    login: i64,
    request_id: String,
    task: DevelopmentTask,
    version: WorktreeVersion,
    ticket: String,
    expires: Instant,
}

pub(in crate::server) async fn handle(
    State(state): State<AppState>,
    Extension(context): Extension<AuthContext>,
    trial: Option<Extension<Arc<Trial>>>,
    headers: HeaderMap,
    uri: Uri,
    payload: Result<Json<StrictJson<Input>>, JsonRejection>,
) -> Response {
    let denied = || error_response(StatusCode::FORBIDDEN, "forbidden");
    let (Some(Extension(trial)), Some(browser)) = (trial, context.browser()) else {
        return denied();
    };
    let Ok(StrictJson(input)) = invalid_json(payload) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    let Some(trial) = trial.select(input.number) else {
        return denied();
    };
    let registration = &trial.registration;
    let Some(p) = registration.binding.as_ref() else {
        return denied();
    };
    if !matches!(browser.transport, Transport::Https)
        || context.account_id != registration.account_id
        || context.username != registration.username
        || if uri.path() == "/api/github/handoff" {
            !registration
                .claim_sandbox
                .as_ref()
                .is_some_and(|s| s.handoff)
        } else if uri.path() == "/api/github/review" {
            registration.review_v1.is_none()
        } else if uri.path() == "/api/github/publication" {
            !registration
                .claim_sandbox
                .as_ref()
                .is_some_and(|s| s.proof_publication)
        } else if uri.path() == "/api/github/draft" {
            !registration
                .claim_sandbox
                .as_ref()
                .is_some_and(|s| s.draft_pr)
        } else if uri.path() == "/api/github/push" {
            registration.candidate_push_v1.is_none()
        } else if uri.path() == "/api/github/commit" {
            registration.candidate_commit_v1.is_none()
        } else {
            registration.check_recipe.as_deref() != Some(PROJECT_CHECK)
        }
    {
        return denied();
    }
    if let Err(error) = require_browser_mutation(&headers, &uri, &context) {
        return error;
    }
    if input.revision != trial.revision
        || input.repo != registration.repo
        || (input.action == Action::Cancel
            && (uri.query().is_some()
                || !matches!(
                    uri.path(),
                    "/api/github/check" | "/api/github/push" | "/api/github/review"
                )))
        || (uri.path() == "/api/github/commit") != input.commit.is_some()
        || (uri.path() == "/api/github/push") != input.push.is_some()
        || (uri.path() == "/api/github/handoff") != input.handoff.is_some()
        || (uri.path() == "/api/github/draft") != input.draft.is_some()
        || (uri.path() == "/api/github/publication") != input.publication.is_some()
        || (uri.path() == "/api/github/review") != input.review.is_some()
        || ((input.handoff.is_some()
            || input.review.is_some()
            || input.publication.is_some()
            || input.commit.is_some()
            || input.push.is_some()
            || input.draft.is_some())
            && uri.query().is_some())
    {
        return denied();
    }
    if !clowder_protocol::is_valid_chat_request_id(&input.request_id)
        || clowder_github::contains_secret(&input.request_id)
        || (input.action == Action::Confirm) != input.confirmation.is_some()
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let Ok(_slot) = trial.permits.try_acquire() else {
        return rate_limited(1);
    };
    let tasks = state.store.development_tasks();
    let owner = registration.account_id;
    let missing = || error_response(StatusCode::NOT_FOUND, "not_found");
    let Ok(Some(task)) = tasks.for_ticket(owner, p.repo_id, input.number) else {
        return missing();
    };
    let b = &task.target.binding;
    if task.task_id != input.task_id
        || b.session_id != p.session_id
        || b.environment_id != p.environment_id
        || b.system_account != p.system_account
        || b.instance_id != p.instance_id
        || b.directory != p.directory
        || b.branch != p.branch
        || [b.worktree, b.git_dir, b.common_dir] != p.directories[1..]
        || tasks.check_root(owner, p).is_err()
    {
        return missing();
    }
    let response = trial.check(&state, browser.session_id, &input, &task, p);
    let seconds = if input.review.is_some() { 40 } else { 15 };
    match tokio::time::timeout(Duration::from_secs(seconds), response).await {
        Ok(Some(mut data)) => {
            if input.action == Action::History && data["resource"].is_object() {
                // Sampling must never block access to a receipt or grant action rights.
                data["resource"]["sample"] =
                    json!(trial.sample(&state, browser.session_id, &task, p).await);
            }
            if !matches!(
                state
                    .store
                    .is_login_session_valid(browser.session_id, auth::now_unix_secs()),
                Ok(true)
            ) {
                return denied();
            }
            ([(header::CACHE_CONTROL, "no-store")], Json(data)).into_response()
        }
        _ => error_response(StatusCode::CONFLICT, "unverified"),
    }
}

impl Trial {
    async fn sample(
        &self,
        state: &AppState,
        login: i64,
        task: &DevelopmentTask,
        permit: &WorktreePermit,
    ) -> Option<clowder_protocol::ResourceSample> {
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let binding = &task.target.binding;
        let authorized = || {
            let current = tasks.for_worktree(owner, binding.worktree).ok()??;
            tasks.check_root(owner, permit).ok()?;
            (current.task_id == task.task_id
                && current.attempt_id == task.attempt_id
                && current.target == task.target
                && state
                    .store
                    .is_login_session_valid(login, auth::now_unix_secs())
                    .ok()?)
            .then_some(())
        };
        if !self.registration.resource_sample_v1 || binding.authority_revision != self.authority {
            return None;
        }
        authorized()?;
        let sample = state
            .targets
            .sample_resources(WorktreeProbe {
                request_id: auth::generate_token(),
                generation: binding.generation,
                permit: permit.clone(),
            })
            .await?;
        state.targets.with_generation_current(
            &permit.environment_id,
            binding.generation,
            authorized,
        )??;
        Some(sample)
    }

    async fn ticket_digest(&self, task: &DevelopmentTask, number: i64) -> Option<String> {
        let mock = self.registration.claim_sandbox.as_ref()?;
        let preview = if task.claim.is_some() {
            self.claim_readback(task).await?.1
        } else {
            let preview = self
                .registration
                .preview(number as u64, |path| self.get(path))
                .await?;
            if preview.ticket["issue_id"].as_str()?.parse::<i64>().ok()? != mock.issue_id
                || preview.ticket["candidate"] != true
                || preview.ticket["parent"]["state"] != "open"
            {
                return None;
            }
            preview
        };
        Some(preview.proof_digest())
    }

    // A lost HTTP response cannot stop the observer. Only a queued request
    // may be skipped. Once acquired, an ambiguous dispatch owns the slot.
    async fn acquire(
        &self,
        state: &AppState,
        login: i64,
        task: &DevelopmentTask,
        request: &str,
        review: Option<&clowder_protocol::ReviewProbe>,
        verify: impl Future<Output = Option<()>>,
    ) -> bool {
        let owner = self.registration.account_id;
        let db = state.store.development_tasks();
        let b = &task.target.binding;
        let current = || {
            state
                .targets
                .is_generation_current_locked(&b.environment_id, b.generation)
                && review.is_none_or(|p| {
                    state
                        .targets
                        .is_generation_current_locked(&p.target.environment_id, p.generation)
                })
        };
        let admitted = async {
            while !db.at_front(owner, request).ok()? {
                if !db.resource_waiting(owner, request).ok()?
                    || !state.targets.with_generation_gate(current)
                    || !state
                        .store
                        .is_login_session_valid(login, auth::now_unix_secs())
                        .ok()?
                {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            tokio::time::timeout(Duration::from_secs(40), verify)
                .await
                .ok()??;
            state.targets.with_generation_gate(|| {
                if !current() || self.authority != b.authority_revision {
                    return None;
                }
                db.acquire_resource(owner, login, task, request, review.map(|p| &p.target))
                    .ok()
            })
        }
        .await;
        if admitted.is_none()
            && !matches!(db.resource_waiting(owner, request), Ok(false))
            && db.skip_resource(owner, request).is_err()
        {
            tracing::warn!("resource queue request needs verification");
        }
        admitted.is_some()
    }

    async fn check_ticket(&self, task: &DevelopmentTask) -> Option<String> {
        let ticket = &task.target.ticket;
        let preview = if task.claim.is_some() {
            self.claim_readback(task).await?.1
        } else {
            self.registration
                .preview(ticket.number as u64, |path| self.get(path))
                .await?
        };
        (preview.ticket["issue_id"].as_str()?.parse::<i64>().ok()? == ticket.ticket_id)
            .then(|| preview.proof_digest())
    }

    async fn check(
        self: &Arc<Self>,
        state: &AppState,
        login: i64,
        input: &Input,
        task: &DevelopmentTask,
        p: &WorktreePermit,
    ) -> Option<Value> {
        if input.action == Action::Cancel
            && self.authority != task.target.binding.authority_revision
        {
            return None;
        }
        if let Some(handoff) = &input.handoff {
            return self.handoff(state, login, input, task, p, handoff).await;
        }
        if let Some(review) = &input.review {
            return self
                .request_review(state, login, input, task, p, review)
                .await;
        }
        if let Some(evidence) = &input.publication {
            return self
                .publish_proof(state, login, input, task, p, evidence)
                .await;
        }
        if let Some(draft) = &input.draft {
            return self.draft(state, login, input, task, p, draft).await;
        }
        if let Some(push) = &input.push {
            return self.push(state, login, input, task, p, push).await;
        }
        if let Some(commit) = &input.commit {
            return self.commit(state, login, input, task, p, commit).await;
        }
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let b = &task.target.binding;
        let generation = b.generation;
        let can_run = task.check_ready()
            && self.authority == b.authority_revision
            && state
                .targets
                .daemon_capabilities(&p.environment_id, generation)
                .is_ok_and(|caps| caps.worktree_inspection && caps.project_check);
        let probe = |request_id| WorktreeProbe {
            request_id,
            permit: p.clone(),
            generation,
        };
        let mut response = json!({"repo":input.repo,"number":input.number,"task_id":task.task_id,
            "revision":input.revision,"request_id":input.request_id,"recipe":PROJECT_CHECK,"can_run":can_run});
        if input.action == Action::Cancel {
            response["cancellation"] = json!(
                tasks
                    .cancel_resource(owner, login, task, &input.request_id, CancelTarget::Check)
                    .ok()?
            );
        } else if input.action != Action::History {
            if !can_run || tasks.by_request(owner, &input.request_id).ok()?.is_some() {
                return None;
            }
            let ticket = self.check_ticket(task).await?;
            if let Some(key) = &input.confirmation {
                let pending = self.checks.lock().ok()?.remove(key)?;
                if pending.login != login
                    || pending.task != *task
                    || pending.ticket != ticket
                    || pending.request_id != input.request_id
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
                            .begin_check(owner, login, &input.request_id, task, &pending.version)
                            .ok()
                    },
                )??;
                let check = ProjectCheck {
                    probe: probe(input.request_id.clone()),
                    version: pending.version,
                    recipe: PROJECT_CHECK.into(),
                    task_id: sent.task_id.clone(),
                    attempt_id: sent.attempt_id.clone(),
                    revision: sent.revision,
                    authority: self.authority,
                };
                let state = state.clone();
                let trial = self.clone();
                tokio::spawn(async move {
                    let verify = async {
                        if trial.check_ticket(&sent).await? != ticket {
                            return None;
                        }
                        let mut probe = check.probe.clone();
                        probe.request_id = auth::generate_token();
                        (state.targets.inspect_worktree(probe).await.ok()? == check.version)
                            .then_some(())
                    };
                    if !trial
                        .acquire(&state, login, &sent, &sent.request_id, None, verify)
                        .await
                    {
                        return;
                    }
                    let report = state.targets.project_check(check, None).await.ok();
                    let tasks = state.store.development_tasks();
                    let current = state.targets.with_generation_current(
                        &sent.target.binding.environment_id,
                        generation,
                        || tasks.finish_check(owner, &sent, report.as_ref()),
                    );
                    if !matches!(current, Some(Ok(())))
                        && tasks.finish_check(owner, &sent, None).is_err()
                    {
                        tracing::error!("project check receipt needs verification");
                    }
                });
                response["can_run"] = json!(false);
            } else {
                let version = state
                    .targets
                    .inspect_worktree(probe(auth::generate_token()))
                    .await
                    .ok()?;
                let mut pending = self.checks.lock().ok()?;
                pending.retain(|_, c| c.expires > Instant::now());
                if pending.len() >= 32 || pending.values().any(|c| c.request_id == input.request_id)
                {
                    return None;
                }
                let key = auth::generate_token();
                response["confirmation"] = json!(key);
                response["version"] = json!(version);
                pending.insert(
                    key,
                    Pending {
                        login,
                        request_id: input.request_id.clone(),
                        task: task.clone(),
                        version,
                        ticket,
                        expires: Instant::now() + Duration::from_secs(120),
                    },
                );
            }
        }

        if input.action == Action::History
            && task.phase == crate::db::development::Phase::Unknown
            && let Some(entry) = tasks.checks(owner, task).ok()?.pop()
            && entry.request_id == task.request_id
            && entry.report.as_ref().is_none_or(|r| {
                r.result == clowder_protocol::CheckResult::Unknown
                    || r.result == clowder_protocol::CheckResult::Incomplete
            })
            && let Some(current) = state.presence.current_generation(&p.environment_id)
        {
            let original = ProjectCheck {
                probe: probe(task.request_id.clone()),
                version: WorktreeVersion {
                    head: b.head.clone(),
                    tree: b.tree.clone(),
                    manifest: b.manifest.clone(),
                },
                recipe: PROJECT_CHECK.into(),
                task_id: task.task_id.clone(),
                attempt_id: task.attempt_id.clone(),
                revision: task.revision.checked_sub(1)?,
                authority: b.authority_revision,
            };
            if let Ok(report) = state
                .targets
                .project_check(original.clone(), Some(current))
                .await
                && (report.result != clowder_protocol::CheckResult::Unknown
                    || report.exit_code.is_some()
                        && same_version(state, p, current, &original.version).await)
            {
                let _ = state
                    .targets
                    .with_generation_current(&p.environment_id, current, || {
                        tasks.confirm_resource_end(
                            owner,
                            login,
                            task,
                            ResourceReceipt::Check(&report),
                        )
                    });
            }
        }
        let (history, resource) = tasks.check_snapshot(owner, task).ok()?;
        response["resource"] = resource;
        if self.registration.proof_drafts {
            response["proof_drafts"] = json!(true);
            if self
                .registration
                .claim_sandbox
                .as_ref()
                .is_some_and(|s| s.proof_publication)
                && task.claim.is_some()
            {
                response["proof_publication"] = json!(true);
                if let Some(target) = &self.registration.review_v1 {
                    response["review_v1"] = json!(true);
                    let review = tasks.review(owner, login, task, target, None);
                    if input.action == Action::History
                        && review.is_ok()
                        && self.registration.claim_sandbox.as_ref()?.review_verdict
                    {
                        // Include only locators. Reading a round still requires
                        // the authorized review endpoint and original check.
                        let saved = tasks.verdict_history(owner, task).ok()?;
                        let reviewer = json!(target);
                        let previous = saved
                            .iter()
                            .filter(|v| {
                                v["source"]["target"] == reviewer && v["target"]["head"] != b.head
                            })
                            .map(|v| {
                                json!({
                                    "operation": v["review"],
                                    "round": v["round"],
                                    "check": v["check_request"]
                                })
                            })
                            .collect::<Vec<_>>();
                        response["review_history"] = json!(previous);
                    }
                    response["review_available"] = json!(
                        can_run
                            && history.last().is_some_and(|entry| entry.head == b.head
                                && entry.tree == b.tree
                                && entry.manifest == b.manifest)
                            && matches!(review, Ok(None))
                    );
                }
            }
            // A local commit can supersede the last check without creating another check.
            if can_run
                && history
                    .last()
                    .is_some_and(|entry| entry.request_id == task.request_id)
            {
                response["proof_check"] = json!(task.request_id);
            }
        }
        response["history"] = json!(history);
        Some(response)
    }
}

async fn same_version(
    state: &AppState,
    p: &WorktreePermit,
    generation: u64,
    version: &WorktreeVersion,
) -> bool {
    let probe = WorktreeProbe {
        request_id: auth::generate_token(),
        permit: p.clone(),
        generation,
    };
    state
        .targets
        .inspect_worktree(probe)
        .await
        .is_ok_and(|v| &v == version)
}
