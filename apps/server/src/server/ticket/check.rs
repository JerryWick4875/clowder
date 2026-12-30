//! One short-lived Web confirmation per inspected candidate. HTTP disconnects
//! cannot cancel the observer or reissue an ambiguous operation.
use super::*;
mod commit;
mod draft;
mod publication;
mod push;
mod review;
mod verdict;
use crate::db::development::DevelopmentTask;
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
    publication: Option<publication::Input>,
    review: Option<review::Input>,
}

pub(super) struct Pending {
    login: i64,
    request_id: String,
    task: DevelopmentTask,
    version: WorktreeVersion,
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
    let registration = &trial.registration;
    let Some(p) = registration.binding.as_ref() else {
        return denied();
    };
    if !matches!(browser.transport, Transport::Https)
        || context.account_id != registration.account_id
        || context.username != registration.username
        || if uri.path() == "/api/github/review" {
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
    let Ok(StrictJson(input)) = invalid_json(payload) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    };
    if input.revision != trial.revision
        || input.repo != registration.repo
        || (uri.path() == "/api/github/commit") != input.commit.is_some()
        || (uri.path() == "/api/github/push") != input.push.is_some()
        || (uri.path() == "/api/github/draft") != input.draft.is_some()
        || (uri.path() == "/api/github/publication") != input.publication.is_some()
        || (uri.path() == "/api/github/review") != input.review.is_some()
        || ((input.review.is_some()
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
        Ok(Some(data)) => ([(header::CACHE_CONTROL, "no-store")], Json(data)).into_response(),
        _ => error_response(StatusCode::CONFLICT, "unverified"),
    }
}

impl Trial {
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

    async fn check(
        &self,
        state: &AppState,
        login: i64,
        input: &Input,
        task: &DevelopmentTask,
        p: &WorktreePermit,
    ) -> Option<Value> {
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
        if input.action != Action::History {
            if !can_run || tasks.by_request(owner, &input.request_id).ok()?.is_some() {
                return None;
            }
            if task.claim.is_some() {
                self.readback(task).await?;
            } else {
                let preview = self
                    .registration
                    .preview(input.number as u64, |path| self.get(path))
                    .await?;
                if preview.ticket["issue_id"].as_str()?.parse::<i64>().ok()?
                    != task.target.ticket.ticket_id
                {
                    return None;
                }
            }
            if let Some(key) = &input.confirmation {
                let pending = self.checks.lock().ok()?.remove(key)?;
                if pending.login != login
                    || pending.task != *task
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
                tokio::spawn(async move {
                    let report = state.targets.project_check(check).await.ok();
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
                        expires: Instant::now() + Duration::from_secs(120),
                    },
                );
            }
        }
        if !state
            .store
            .is_login_session_valid(login, auth::now_unix_secs())
            .ok()?
        {
            return None;
        }
        let history = tasks.checks(owner, task).ok()?;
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
                    response["review_available"] = json!(
                        can_run
                            && history.last().is_some_and(|entry| entry.head == b.head
                                && entry.tree == b.tree
                                && entry.manifest == b.manifest)
                            && matches!(tasks.review(owner, login, task, target, None), Ok(None))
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
