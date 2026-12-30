//! A browser can identify a binding, never choose the endpoints of a comparison.
use super::*;
use crate::db::development::{Binding, DevelopmentTask};
use clowder_protocol::{CandidateRequest, WorktreePermit, WorktreeProbe, WorktreeVersion};

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::server) struct Input {
    pub(super) request_id: String,
    pub(super) revision: String,
    pub(super) repo: String,
    pub(super) number: i64,
    pub(super) task_id: String,
    pub(super) bound_request: String,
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
    {
        return denied();
    }
    if let Err(error) = require_browser_mutation(&headers, &uri, &context) {
        return error;
    }
    if input.revision != trial.revision || input.repo != registration.repo {
        return denied();
    }
    if uri.query().is_some()
        || !clowder_protocol::is_valid_chat_request_id(&input.request_id)
        || clowder_github::contains_secret(&input.request_id)
        || !clowder_protocol::is_valid_chat_request_id(&input.bound_request)
        || !(1..=9_007_199_254_740_991).contains(&input.number)
    {
        return error_response(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let Ok(_slot) = trial.permits.try_acquire() else {
        return rate_limited(1);
    };
    let compare = trial.compare_candidate(&state, p, browser.session_id, &input);
    match tokio::time::timeout(Duration::from_secs(21), compare).await {
        Ok(Some(response)) => response,
        _ => error_response(StatusCode::CONFLICT, "unverified"),
    }
}

impl Trial {
    pub(super) fn candidate_binding(
        &self,
        state: &AppState,
        p: &WorktreePermit,
        login: i64,
        input: &Input,
    ) -> Option<(DevelopmentTask, Binding)> {
        let owner = self.registration.account_id;
        let tasks = state.store.development_tasks();
        let task = tasks.for_ticket(owner, p.repo_id, input.number).ok()??;
        // The current record can advance to a newer candidate. Only the original
        // reservation owns the baseline and must belong to this same attempt.
        if !task.check_ready() || tasks.bound_request(owner, &task).ok()? != input.bound_request {
            return None;
        }
        let origin = tasks.by_request(owner, &input.bound_request).ok()??;
        let b = &task.target.binding;
        let base = origin.target.binding;
        if input.task_id != task.task_id
            || origin.task_id != task.task_id
            || origin.attempt_id != task.attempt_id
            || origin.revision != 1
            || origin.target.ticket != task.target.ticket
            || origin.request_id != input.bound_request
            || base.base != base.head
            || b.base != base.base
            || b.generation != base.generation
            || [b, &base].iter().any(|target| {
                target.authority_revision != self.authority
                    || target.session_id != p.session_id
                    || target.environment_id != p.environment_id
                    || target.system_account != p.system_account
                    || target.instance_id != p.instance_id
                    || target.directory != p.directory
                    || target.branch != p.branch
                    || [target.worktree, target.git_dir, target.common_dir] != p.directories[1..]
            })
            || !state
                .store
                .is_login_session_valid(login, auth::now_unix_secs())
                .ok()?
        {
            return None;
        }
        tasks.check_root(owner, p).ok()?;
        Some((task, base))
    }

    async fn recheck_candidate_ticket(&self, task: &DevelopmentTask) -> Option<()> {
        self.registration
            .check_identity(&|path| self.get(path))
            .await?;
        if task.claim.is_some() {
            self.readback(task).await?;
        }

        // An installation check cannot detect a transferred or replaced ticket.
        // Read just the target after the last identity and claim checks.
        let repo = &self.registration.repo;
        let target = &task.target.ticket;
        let issue = self
            .get(format!("repos/{repo}/issues/{}", target.number))
            .await?;
        clowder_github::project(&issue, repo, target.number as u64).ok()?;
        if issue["id"] != target.ticket_id {
            return None;
        }
        if let Some(plan) = &task.claim {
            let [owner] = issue["assignees"].as_array()?.as_slice() else {
                return None;
            };
            if owner["id"] != plan.actor_id || owner["login"] != plan.actor {
                return None;
            }
        }
        Some(())
    }

    async fn compare_candidate(
        &self,
        state: &AppState,
        p: &WorktreePermit,
        login: i64,
        input: &Input,
    ) -> Option<Response> {
        let current = || self.candidate_binding(state, p, login, input);
        let expected = current()?;
        let (task, b) = &expected;
        let probe = || WorktreeProbe {
            request_id: auth::generate_token(),
            generation: b.generation,
            permit: p.clone(),
        };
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
        if current()? != expected {
            return None;
        }
        let diff = state
            .targets
            .candidate_diff(CandidateRequest {
                probe: probe(),
                base: WorktreeVersion {
                    head: b.base.clone(),
                    tree: b.tree.clone(),
                    manifest: b.manifest.clone(),
                },
            })
            .await
            .ok()?;
        self.recheck_candidate_ticket(task).await?;
        // A fresh inspection sees live refs, index and objects after the remote read.
        if state.targets.inspect_worktree(probe()).await.ok()? != diff.version {
            return Some(error_response(StatusCode::CONFLICT, "candidate_changed"));
        }
        state
            .targets
            .with_generation_current(&p.environment_id, b.generation, || {
                (current()? == expected).then_some(())
            })??;
        let data = json!({
            "request_id": input.request_id, "revision": input.revision,
            "repo": p.repo, "number": input.number, "task_id": task.task_id,
            "bound_request": input.bound_request, "base": b.base, "branch": b.branch,
            "session_id": b.session_id, "environment_id": b.environment_id,
            "instance_id": b.instance_id, "system_account": b.system_account,
            "directory": b.directory, "generation": b.generation, "diff": diff,
        });
        Some(([(header::CACHE_CONTROL, "no-store")], Json(data)).into_response())
    }
}
